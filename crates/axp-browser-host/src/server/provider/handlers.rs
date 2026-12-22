//! Core `M1` capability handlers (`open`, `observe`, `find`, `act`, `wait`, `close`).

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axp_browser_ipc::{MAX_NODES_PER_PATCH, WireNodeEntry, WireObservation, WireProjectionPatch};
use axp_browser_proto::{
    ActionReceipt, ActionStatus, BROWSER_ACT, BROWSER_CLOSE, BROWSER_FIND, BROWSER_OBSERVE,
    BROWSER_OPEN, BROWSER_WAIT, ModalityKind,
};
use axp_core::{Error as AxpError, InProcessOutput, InvocationContext};
use serde_json::{Value, json};

use crate::adapter::{ActRequest, EngineAdapter};
use crate::cache::{
    DEFAULT_SETTLE_MAX_WAIT_MS, DEFAULT_SETTLE_QUIET_WINDOW_MS, MAX_SETTLE_MAX_WAIT_MS,
    MAX_SETTLE_QUIET_WINDOW_MS, ObserveConsistency,
};
use crate::control::{ControlArbiter, InFlightGuard, InFlightOp, TabInFlightTracker};
use crate::error::HostError;
use crate::profile_registry::validate_profile_id_or_ephemeral;
use crate::receipts::{DispatchDecision, OutcomeWrite};
use crate::server::provider::fill_secret::{
    REDACTED_SECRET_DETAIL, REDACTED_SECRET_FAILED_DETAIL, resolve_act_op,
};
use crate::server::provider::observe_cache::{
    apply_head_tail_budget, cache_if_patch, fetch_cached_observation, fetch_child_observations,
    fetch_consistent_observation, fetch_subtree_find_refs, format_observed_node_json,
    invalidate_frame_cache, seal_child_patch_nodes,
};
use crate::server::provider::schemas::{
    invalid_params, map_host_err, optional_str, optional_u32, optional_u64, require_str,
    require_u64,
};
use crate::server::state::{BrowserServerState, TabRecord, decode_hex_opaque_ref};

const DEFAULT_MAX_NODES: u32 = 256;
const DEFAULT_FIND_LIMIT: u32 = 32;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 5_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 30_000;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SETTLE_POLL_BACKOFF: Duration = Duration::from_millis(15);

pub(crate) async fn handle_open<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    params: &Value,
) -> Result<InProcessOutput, AxpError> {
    let url = require_str(params, "url")?;
    let requested_profile = optional_str(params, "profile_id")?;
    let plan = state
        .subsystems()
        .prepare_navigation(url, requested_profile)
        .map_err(map_host_err)?;
    validate_profile_id_or_ephemeral(&plan.target_profile_id).map_err(map_host_err)?;
    check_cap(state, &plan.target_profile_id, BROWSER_OPEN)?;
    state
        .subsystems()
        .record_navigation(plan.backend)
        .map_err(map_host_err)?;
    let profile_id = plan.target_profile_id.as_str();
    let tab_id = state.alloc_tab_id();
    let nav = state
        .adapter()
        .open_url_in_profile(tab_id, profile_id, &plan.sanitized_url)
        .await
        .map_err(map_host_err)?;
    if nav.tab_id != tab_id {
        let _ = state.adapter().close(tab_id).await;
        return Err(map_host_err(HostError::Protocol(format!(
            "renderer returned mismatched tab_id {} for requested tab_id {tab_id}",
            nav.tab_id
        ))));
    }
    let swap = match state.bind_tab_site_isolation(
        nav.tab_id,
        profile_id,
        nav.frame_id,
        nav.origin_id,
        nav.document_epoch,
        &nav.url,
    ) {
        Ok(swap) => swap,
        Err(err) => {
            let _ = state.adapter().close(tab_id).await;
            return Err(map_host_err(err));
        }
    };
    let arbiter = ControlArbiter::default();
    let control_generation = arbiter.control_generation();
    let record = TabRecord {
        tab_id: nav.tab_id,
        profile_id: profile_id.to_owned(),
        root_frame_id: nav.frame_id,
        origin_id: nav.origin_id,
        document_epoch: nav.document_epoch,
        url: nav.url.clone(),
        mutation_seq: 1,
        cursor: 0,
        viewport_rev: 0,
        arbiter,
        in_flight: Arc::new(StdMutex::new(TabInFlightTracker::new())),
        surface_token: None,
        lifecycle_state: axp_browser_proto::TabLifecycleState::Active,
        discard_blockers: axp_browser_proto::DiscardBlockers::empty(),
    };
    state.upsert_tab(record).await;
    if let Ok(mut history) = state.tab_history.lock() {
        history.init_tab(nav.tab_id, nav.url.clone());
    }
    InProcessOutput::json(&json!({
        "tab_id": nav.tab_id,
        "profile_id": profile_id,
        "frame_id": nav.frame_id,
        "origin_id": nav.origin_id,
        "document_epoch": nav.document_epoch,
        "url": nav.url,
        "control_generation": control_generation,
        "process_slot": swap.active_slot.as_u64(),
        "backend": plan.backend,
    }))
}

pub(crate) async fn handle_observe<A: EngineAdapter + 'static>(
    state: &Arc<BrowserServerState<A>>,
    params: &Value,
    ctx: InvocationContext,
) -> Result<InProcessOutput, AxpError> {
    let tab_id = require_u64(params, "tab_id")?;
    let consistency = parse_consistency(params)?;
    let since_cursor = optional_u64(params, "since_cursor")?;
    let max_nodes = optional_u32(params, "max_nodes")?
        .unwrap_or(DEFAULT_MAX_NODES)
        .min(MAX_NODES_PER_PATCH as u32);
    let quiet_window_ms = optional_u64(params, "quiet_window_ms")?
        .unwrap_or(DEFAULT_SETTLE_QUIET_WINDOW_MS)
        .min(MAX_SETTLE_QUIET_WINDOW_MS);
    let max_wait_ms = optional_u64(params, "max_wait_ms")?
        .unwrap_or(DEFAULT_SETTLE_MAX_WAIT_MS)
        .min(MAX_SETTLE_MAX_WAIT_MS);
    let tab = state.get_tab(tab_id).await.map_err(map_host_err)?;
    check_semantic_access(state, &tab, BROWSER_OBSERVE)?;

    let settled_flag = if consistency == ObserveConsistency::Settled {
        Some(
            wait_until_settled(state, tab.root_frame_id, quiet_window_ms, max_wait_ms, &ctx)
                .await?,
        )
    } else {
        None
    };

    let observation = if since_cursor.is_some() {
        let obs = state
            .adapter()
            .observe(tab.root_frame_id, since_cursor, max_nodes)
            .await
            .map_err(map_host_err)?;
        cache_if_patch(state, tab_id, max_nodes, &obs);
        obs
    } else {
        match consistency {
            ObserveConsistency::Cached => {
                fetch_cached_observation(state, tab_id, tab.root_frame_id, max_nodes).await?
            }
            ObserveConsistency::Consistent | ObserveConsistency::Settled => {
                fetch_consistent_observation(state, tab_id, tab.root_frame_id, max_nodes).await?
            }
        }
    };

    let mut child_patches: Vec<WireProjectionPatch> = Vec::new();
    if since_cursor.is_none()
        && let WireObservation::Patch(_) = &observation
    {
        let child_ids: Vec<u64> = state
            .tab_subtree_frames(tab.root_frame_id)
            .into_iter()
            .skip(1)
            .collect();
        for child_obs in
            fetch_child_observations(state, tab_id, child_ids, max_nodes, consistency).await
        {
            if let WireObservation::Patch(patch) = child_obs {
                child_patches.push(patch);
            }
        }
    }

    format_observe_output(
        state,
        &tab,
        observation,
        child_patches,
        max_nodes as usize,
        settled_flag,
    )
    .await
}

async fn wait_until_settled<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    frame_id: u64,
    quiet_window_ms: u64,
    max_wait_ms: u64,
    ctx: &InvocationContext,
) -> Result<bool, AxpError> {
    let quiet_window = Duration::from_millis(quiet_window_ms);
    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
    let mut last_sig: Option<(u64, u64, u64)> = None;
    let mut quiet_since: Option<Instant> = None;

    loop {
        if ctx.cancel_token.is_cancelled() {
            return Err(AxpError::JobCancelled);
        }
        let remaining_ms = u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let settled = tokio::select! {
            biased;
            () = ctx.cancel_token.cancelled() => return Err(AxpError::JobCancelled),
            res = state.adapter().wait_settled(frame_id, quiet_window_ms, remaining_ms) => {
                res.map_err(map_host_err)?
            }
        };

        let sleep_cap = if settled.settled {
            if quiet_window.is_zero() {
                return Ok(true);
            }
            let sig = (settled.document_epoch, settled.mutation_seq, settled.cursor);
            let since = match (last_sig == Some(sig), quiet_since) {
                (true, Some(s)) => s,
                _ => {
                    last_sig = Some(sig);
                    Instant::now()
                }
            };
            quiet_since = Some(since);
            let elapsed = since.elapsed();
            if elapsed >= quiet_window {
                return Ok(true);
            }
            quiet_window
                .saturating_sub(elapsed)
                .min(SETTLE_POLL_BACKOFF)
        } else {
            last_sig = None;
            quiet_since = None;
            SETTLE_POLL_BACKOFF
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        tokio::select! {
            biased;
            () = ctx.cancel_token.cancelled() => return Err(AxpError::JobCancelled),
            () = tokio::time::sleep(remaining.min(sleep_cap)) => {}
        }
    }
}

/// Nodes the renderer left out of the page and its embedded frames.
fn omitted_nodes(page: &WireProjectionPatch, frames: &[WireProjectionPatch]) -> u64 {
    std::iter::once(page)
        .chain(frames)
        .map(|patch| u64::from(patch.omitted_nodes))
        .sum()
}

async fn format_observe_output<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    tab: &TabRecord,
    observation: WireObservation,
    child_patches: Vec<WireProjectionPatch>,
    max_nodes: usize,
    settled_flag: Option<bool>,
) -> Result<InProcessOutput, AxpError> {
    let tab_id = tab.tab_id;
    let mut payload = match observation {
        WireObservation::ResetRequired {
            frame_id,
            document_epoch,
        } => json!({
            "tab_id": tab_id,
            "frame_id": frame_id,
            "document_epoch": document_epoch,
            "reset_required": true,
            "unchanged": false,
            "truncated_count": 0,
            "content_trust": "untrusted_web",
            "challenge_detected": false,
            "nodes": [],
        }),
        WireObservation::Unchanged {
            frame_id,
            cursor,
            mutation_seq,
        } => {
            state
                .update_tab_watermark(tab_id, tab.document_epoch, mutation_seq, Some(cursor))
                .await;
            json!({
                "tab_id": tab_id,
                "frame_id": frame_id,
                "document_epoch": tab.document_epoch,
                "mutation_seq": mutation_seq,
                "cursor": cursor,
                "unchanged": true,
                "truncated_count": 0,
                "content_trust": "untrusted_web",
                "challenge_detected": false,
                "nodes": [],
            })
        }
        WireObservation::Patch(patch) => {
            state
                .update_tab_watermark(
                    tab_id,
                    patch.document_epoch,
                    patch.mutation_seq,
                    Some(patch.cursor),
                )
                .await;
            let mut slices: Vec<&[WireNodeEntry]> = Vec::with_capacity(1 + child_patches.len());
            slices.push(&patch.nodes);
            slices.extend(child_patches.iter().map(|p| p.nodes.as_slice()));
            let challenge_kind =
                crate::server::provider::challenge::detect_challenge_interstitial_multi(
                    &tab.url, &slices,
                );
            let extra_nodes = seal_child_patch_nodes(state, tab_id, &child_patches);
            let mut nodes = Vec::with_capacity(patch.nodes.len() + extra_nodes.len());
            for node in &patch.nodes {
                let opaque_ref = state
                    .seal_ref(
                        tab_id,
                        patch.frame_id,
                        patch.origin_id,
                        patch.document_epoch,
                        node.slot_index,
                        node.slot_generation,
                    )
                    .map_err(map_host_err)?;
                nodes.push(format_observed_node_json(
                    opaque_ref,
                    patch.frame_id,
                    patch.origin_id,
                    node,
                ));
            }
            nodes.extend(extra_nodes);
            let (nodes, over_budget) = apply_head_tail_budget(nodes, max_nodes);
            let truncated_count = over_budget as u64 + omitted_nodes(&patch, &child_patches);
            let mut out = json!({
                "tab_id": tab_id,
                "frame_id": patch.frame_id,
                "document_epoch": patch.document_epoch,
                "mutation_seq": patch.mutation_seq,
                "cursor": patch.cursor,
                "unchanged": false,
                "truncated_count": truncated_count,
                "content_trust": "untrusted_web",
                "challenge_detected": challenge_kind.is_some(),
                "nodes": nodes,
            });
            if let (Some(kind), Some(obj)) = (challenge_kind, out.as_object_mut()) {
                obj.insert("challenge_kind".to_owned(), Value::String(kind.to_owned()));
            }
            out
        }
    };
    if let (Some(settled), Some(obj)) = (settled_flag, payload.as_object_mut()) {
        obj.insert("settled".to_owned(), Value::Bool(settled));
    }
    InProcessOutput::json(&payload)
}

pub(crate) async fn handle_find<A: EngineAdapter + 'static>(
    state: &Arc<BrowserServerState<A>>,
    params: &Value,
) -> Result<InProcessOutput, AxpError> {
    let tab_id = require_u64(params, "tab_id")?;
    let query = require_str(params, "query")?;
    let limit = optional_u32(params, "limit")?.unwrap_or(DEFAULT_FIND_LIMIT);
    let tab = state.get_tab(tab_id).await.map_err(map_host_err)?;
    check_semantic_access(state, &tab, BROWSER_FIND)?;

    let frame_ids = state.tab_subtree_frames(tab.root_frame_id);
    let refs =
        fetch_subtree_find_refs(state, tab.root_frame_id, frame_ids, query.to_owned(), limit)
            .await?;
    let mut matches = Vec::with_capacity(refs.len());
    for node_ref in &refs {
        let opaque_ref = state
            .seal_ref(
                tab_id,
                node_ref.frame_id,
                node_ref.origin_id,
                node_ref.document_epoch,
                node_ref.slot_index,
                node_ref.slot_generation,
            )
            .map_err(map_host_err)?;
        matches.push(json!({
            "opaque_ref": opaque_ref,
            "slot_index": node_ref.slot_index,
            "slot_generation": node_ref.slot_generation,
        }));
    }
    let total_count = matches.len();
    InProcessOutput::json(&json!({
        "tab_id": tab_id,
        "frame_id": tab.root_frame_id,
        "total_count": total_count,
        "next_cursor": Value::Null,
        "content_trust": "untrusted_web",
        "matches": matches,
    }))
}

pub(crate) async fn handle_act<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    params: &Value,
) -> Result<InProcessOutput, AxpError> {
    let ref_hex = require_str(params, "opaque_ref")?;
    let expected_control_gen = optional_u64(params, "expected_control_generation")?;
    let op_id = optional_str(params, "op_id")?;
    let op_seq = optional_u64(params, "op_seq")?.unwrap_or(0);

    let token = decode_hex_opaque_ref(ref_hex).map_err(map_host_err)?;
    let payload = token
        .open(state.session_key())
        .map_err(|err| invalid_params(format!("invalid opaque_ref signature: {err}")))?;
    if payload.session_id != state.session_id() {
        return Err(invalid_params("opaque_ref belongs to a different session"));
    }

    let (tab, control_gen, guard) = state
        .try_begin_agent_dispatch(
            payload.tab_id,
            expected_control_gen,
            InFlightOp {
                op_id: op_id.map(str::to_owned),
                op_seq,
                control_generation: 0,
                document_epoch: 0,
            },
        )
        .await
        .map_err(map_host_err)?;
    state
        .validate_tab_frame_ref(
            &tab,
            payload.frame_id,
            payload.origin_id,
            payload.document_epoch,
        )
        .map_err(map_host_err)?;
    state
        .check_tab_subtree_frame_isolation(tab.tab_id, tab.root_frame_id, payload.frame_id)
        .map_err(map_host_err)?;
    check_cap(state, &tab.profile_id, BROWSER_ACT)?;
    let (op, is_secret_fill) = resolve_act_op(state, &tab, &payload, params).await?;

    let request = ActRequest {
        frame_id: payload.frame_id,
        origin_id: payload.origin_id,
        document_epoch: payload.document_epoch,
        control_generation: control_gen,
        slot_index: payload.slot_index,
        slot_generation: payload.slot_generation,
        op,
    };

    if let Some(op_id) = op_id {
        return execute_act_with_receipt(
            state,
            &tab,
            request,
            op_id,
            op_seq,
            is_secret_fill,
            guard,
        )
        .await;
    }
    state
        .subsystems()
        .consume_agent_action(state.session_id())
        .map_err(map_host_err)?;

    let outcome = state.adapter().act(request).await.map_err(map_host_err)?;
    guard.complete();
    if outcome.applied || outcome.mutation_seq != tab.mutation_seq {
        invalidate_frame_cache(state, payload.frame_id);
    }
    state
        .update_tab_watermark(tab.tab_id, tab.document_epoch, outcome.mutation_seq, None)
        .await;
    let detail = if is_secret_fill {
        let redacted = if outcome.applied {
            REDACTED_SECRET_DETAIL
        } else {
            REDACTED_SECRET_FAILED_DETAIL
        };
        Some(redacted.to_owned())
    } else {
        outcome.detail
    };
    let mut payload = json!({
        "applied": outcome.applied,
        "mutation_seq": outcome.mutation_seq,
        "detail": detail,
    });
    crate::server::provider::action_parse::attach_dialogs_json(&mut payload, &outcome.dialogs);
    InProcessOutput::json(&payload)
}

async fn execute_act_with_receipt<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    tab: &TabRecord,
    request: ActRequest,
    op_id: &str,
    op_seq: u64,
    is_secret_fill: bool,
    guard: InFlightGuard,
) -> Result<InProcessOutput, AxpError> {
    let receipts = state
        .receipts_for_profile(&tab.profile_id)
        .map_err(map_host_err)?;
    match receipts
        .begin_dispatch(op_id, op_seq)
        .map_err(map_host_err)?
    {
        DispatchDecision::Existing(receipt) => {
            guard.complete();
            return format_replayed_receipt(tab.mutation_seq, receipt);
        }
        DispatchDecision::RejectedExpired { op_seq, watermark } => {
            guard.complete();
            return Err(invalid_params(format!(
                "expired op_seq {op_seq} <= evicted watermark {watermark}"
            )));
        }
        DispatchDecision::Proceed => {}
    }
    let make_receipt = |status, reason| ActionReceipt {
        op_id: op_id.to_owned(),
        op_seq,
        status,
        reason,
        document_epoch: tab.document_epoch,
    };
    if let Err(err) = state.subsystems().consume_agent_action(state.session_id()) {
        let _ = receipts.record_outcome(make_receipt(ActionStatus::Failed, Some(err.to_string())));
        guard.complete();
        return Err(map_host_err(err));
    }

    let target_frame_id = request.frame_id;
    let result = match state.adapter().act(request).await {
        Ok(outcome) => {
            if outcome.applied || outcome.mutation_seq != tab.mutation_seq {
                invalidate_frame_cache(state, target_frame_id);
            }
            state
                .update_tab_watermark(tab.tab_id, tab.document_epoch, outcome.mutation_seq, None)
                .await;
            let status = if outcome.applied {
                ActionStatus::Verified
            } else {
                ActionStatus::Failed
            };
            let detail = if is_secret_fill {
                let redacted = if outcome.applied {
                    REDACTED_SECRET_DETAIL
                } else {
                    REDACTED_SECRET_FAILED_DETAIL
                };
                Some(redacted.to_owned())
            } else {
                outcome.detail
            };
            let receipt = make_receipt(status, detail.clone());
            record_and_format_receipt(
                &receipts,
                tab.mutation_seq,
                outcome.applied,
                outcome.mutation_seq,
                detail,
                &outcome.dialogs,
                receipt,
            )
        }
        Err(HostError::TransportClosed) => {
            let reason = HostError::TransportClosed.to_string();
            let receipt = make_receipt(ActionStatus::OutcomeUnknown, Some(reason.clone()));
            record_and_format_receipt(
                &receipts,
                tab.mutation_seq,
                false,
                tab.mutation_seq,
                Some(reason),
                &[],
                receipt,
            )
        }
        Err(err) => {
            let receipt = make_receipt(ActionStatus::Failed, Some(err.to_string()));
            match receipts.record_outcome(receipt).map_err(map_host_err)? {
                OutcomeWrite::Applied => Err(map_host_err(err)),
                OutcomeWrite::AlreadyTerminal(existing) => {
                    format_replayed_receipt(tab.mutation_seq, existing)
                }
            }
        }
    };
    guard.complete();
    result
}

fn record_and_format_receipt(
    receipts: &crate::receipts::ReceiptLedger,
    fallback_mutation_seq: u64,
    applied: bool,
    mutation_seq: u64,
    detail: Option<String>,
    dialogs: &[axp_browser_ipc::WireDialogEvent],
    receipt: ActionReceipt,
) -> Result<InProcessOutput, AxpError> {
    match receipts
        .record_outcome(receipt.clone())
        .map_err(map_host_err)?
    {
        OutcomeWrite::Applied => {
            let mut payload = json!({
                "applied": applied,
                "mutation_seq": mutation_seq,
                "detail": detail,
                "replayed": false,
                "receipt": receipt,
            });
            crate::server::provider::action_parse::attach_dialogs_json(&mut payload, dialogs);
            InProcessOutput::json(&payload)
        }
        OutcomeWrite::AlreadyTerminal(existing) => {
            format_replayed_receipt(fallback_mutation_seq, existing)
        }
    }
}

fn format_replayed_receipt(
    mutation_seq: u64,
    receipt: ActionReceipt,
) -> Result<InProcessOutput, AxpError> {
    InProcessOutput::json(&json!({
        "applied": receipt.status == ActionStatus::Verified,
        "mutation_seq": mutation_seq,
        "detail": receipt.reason.clone(),
        "replayed": true,
        "receipt": receipt,
    }))
}

pub(crate) async fn handle_wait<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    params: &Value,
    ctx: InvocationContext,
) -> Result<InProcessOutput, AxpError> {
    let tab_id = require_u64(params, "tab_id")?;
    let min_mutation_seq = optional_u64(params, "min_mutation_seq")?;
    let query = optional_str(params, "query")?;
    let timeout_ms = optional_u64(params, "timeout_ms")?
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
        .min(MAX_WAIT_TIMEOUT_MS);
    let tab = state.get_tab(tab_id).await.map_err(map_host_err)?;
    check_cap(state, &tab.profile_id, BROWSER_WAIT)?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    loop {
        if ctx.cancel_token.is_cancelled() {
            return Err(AxpError::JobCancelled);
        }
        let wm = state
            .adapter()
            .watermark(tab.root_frame_id)
            .await
            .map_err(map_host_err)?;
        let seq_ok = min_mutation_seq.is_none_or(|target| wm.mutation_seq >= target);
        let query_ok = match query {
            Some(q) => !state
                .adapter()
                .find(tab.root_frame_id, q, 1)
                .await
                .map_err(map_host_err)?
                .is_empty(),
            None => true,
        };
        if seq_ok && query_ok {
            state
                .update_tab_watermark(tab_id, wm.document_epoch, wm.mutation_seq, Some(wm.cursor))
                .await;
            return InProcessOutput::json(&json!({
                "tab_id": tab_id,
                "satisfied": true,
                "mutation_seq": wm.mutation_seq,
                "cursor": wm.cursor,
            }));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return InProcessOutput::json(&json!({
                "tab_id": tab_id,
                "satisfied": false,
                "mutation_seq": wm.mutation_seq,
                "cursor": wm.cursor,
            }));
        }
        let sleep_dur = remaining.min(WAIT_POLL_INTERVAL);
        tokio::select! {
            biased;
            () = ctx.cancel_token.cancelled() => return Err(AxpError::JobCancelled),
            () = tokio::time::sleep(sleep_dur) => {}
        }
    }
}

pub(crate) async fn handle_close<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    params: &Value,
) -> Result<InProcessOutput, AxpError> {
    let tab_id = require_u64(params, "tab_id")?;
    let tab = state.get_tab(tab_id).await.map_err(map_host_err)?;
    check_cap(state, &tab.profile_id, BROWSER_CLOSE)?;
    if let Err(err) = state.adapter().close(tab_id).await {
        if matches!(err, HostError::TransportClosed) {
            state.remove_tab(tab_id).await;
        }
        return Err(map_host_err(err));
    }
    state.remove_tab(tab_id).await;
    InProcessOutput::json(&json!({
        "tab_id": tab_id,
        "closed": true,
    }))
}

fn parse_consistency(params: &Value) -> Result<ObserveConsistency, AxpError> {
    match optional_str(params, "consistency")? {
        None | Some("consistent") => Ok(ObserveConsistency::Consistent),
        Some("cached") => Ok(ObserveConsistency::Cached),
        Some("settled") => Ok(ObserveConsistency::Settled),
        Some(other) => Err(invalid_params(format!(
            "unsupported consistency `{other}`; expected cached, consistent, or settled"
        ))),
    }
}

fn check_cap<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    profile_id: &str,
    cap: &str,
) -> Result<(), AxpError> {
    state
        .subsystems()
        .check_agent_capability(state.session_id(), profile_id, cap)
        .map_err(map_host_err)
}

fn check_semantic_access<A: EngineAdapter + 'static>(
    state: &BrowserServerState<A>,
    tab: &TabRecord,
    cap: &str,
) -> Result<(), AxpError> {
    check_cap(state, &tab.profile_id, cap)?;
    state
        .subsystems()
        .check_agent_modality(
            state.session_id(),
            tab.tab_id,
            &tab.profile_id,
            ModalityKind::Semantic,
        )
        .map_err(map_host_err)
}
