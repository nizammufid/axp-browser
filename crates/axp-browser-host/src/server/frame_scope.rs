//! Tab-scoped `FrameTree` lookup and `OpaqueRef` validation helpers.

use crate::adapter::EngineAdapter;
use crate::error::HostError;
use crate::server::state::{BrowserServerState, TabRecord};

/// Maximum iframe nesting depth traversed by `observe`, `find`, and `query`.
pub const MAX_OBSERVE_FRAME_DEPTH: usize = 4;
/// Maximum total frames traversed per tab during `observe`, `find`, and `query`.
pub const MAX_OBSERVE_FRAMES: usize = 16;

impl<A: EngineAdapter + 'static> BrowserServerState<A> {
    /// Return `root_frame_id` followed by bounded descendant frame IDs in BFS order.
    #[must_use]
    pub(crate) fn tab_subtree_frames(&self, root_frame_id: u64) -> Vec<u64> {
        self.frame_tree
            .lock()
            .ok()
            .map(|tree| {
                tree.subtree_frame_ids_bounded(
                    root_frame_id,
                    MAX_OBSERVE_FRAME_DEPTH,
                    MAX_OBSERVE_FRAMES,
                )
            })
            .filter(|ids| !ids.is_empty())
            .unwrap_or_else(|| vec![root_frame_id])
    }

    /// Validate that `(frame_id, origin_id, document_epoch)` matches a live frame in `tab`.
    ///
    /// Supports both the tab's root frame and any child frame attached in `FrameTree`.
    pub(crate) fn validate_tab_frame_ref(
        &self,
        tab: &TabRecord,
        frame_id: u64,
        origin_id: u64,
        document_epoch: u64,
    ) -> Result<(), HostError> {
        let tree = self
            .frame_tree
            .lock()
            .map_err(|_| HostError::InvalidParams("frame tree lock poisoned".to_owned()))?;
        if let Some(entry) = tree.get(frame_id) {
            if entry.tab_id != tab.tab_id
                || entry.origin_id != origin_id
                || entry.document_epoch != document_epoch
            {
                return Err(HostError::InvalidParams(
                    "opaque_ref identity does not match live frame state".to_owned(),
                ));
            }
            return Ok(());
        }
        if frame_id == tab.root_frame_id
            && origin_id == tab.origin_id
            && document_epoch == tab.document_epoch
        {
            return Ok(());
        }
        Err(HostError::InvalidParams(
            "opaque_ref frame is not attached to live tab".to_owned(),
        ))
    }

    /// Enforce site-isolation ownership for either the root frame or a bound child frame in `tab`.
    pub(crate) fn check_tab_subtree_frame_isolation(
        &self,
        tab_id: u64,
        root_frame_id: u64,
        frame_id: u64,
    ) -> Result<(), HostError> {
        if frame_id == root_frame_id {
            return self.check_tab_frame_isolation(tab_id, frame_id);
        }
        let tree = self
            .frame_tree
            .lock()
            .map_err(|_| HostError::Server("frame_tree lock poisoned".to_owned()))?;
        let Some(entry) = tree.get(frame_id) else {
            return Err(HostError::SiteIsolationViolation(format!(
                "child frame {frame_id} is not attached to tab {tab_id}"
            )));
        };
        if entry.tab_id != tab_id {
            return Err(HostError::SiteIsolationViolation(format!(
                "child frame {frame_id} belongs to tab {}, not {tab_id}",
                entry.tab_id
            )));
        }
        drop(tree);
        let policy = self
            .security_policy
            .lock()
            .map_err(|_| HostError::Server("security_policy lock poisoned".to_owned()))?;
        let owner = policy.frame_owner(frame_id).ok_or_else(|| {
            HostError::SiteIsolationViolation(format!(
                "child frame {frame_id} has no bound process slot"
            ))
        })?;
        policy.check_frame_access(owner, frame_id)
    }

    /// Resolve the normalized site origin bound to `frame_id` in `ChildProcessSecurityPolicy`,
    /// failing closed when unbound or when the owning `SiteInstanceKey` profile mismatches.
    pub(crate) fn frame_site_origin(
        &self,
        frame_id: u64,
        expected_profile: &str,
    ) -> Result<String, HostError> {
        let policy = self
            .security_policy
            .lock()
            .map_err(|_| HostError::Server("security_policy lock poisoned".to_owned()))?;
        let slot = policy.frame_owner(frame_id).ok_or_else(|| {
            HostError::SiteIsolationViolation(format!(
                "frame {frame_id} has no bound process slot for origin lookup"
            ))
        })?;
        let key = policy.site_instance(slot).ok_or_else(|| {
            HostError::SiteIsolationViolation(format!(
                "process slot {} has no bound site instance",
                slot.0
            ))
        })?;
        if key.profile_id != expected_profile {
            return Err(HostError::SiteIsolationViolation(format!(
                "frame {frame_id} profile mismatch"
            )));
        }
        Ok(key.site_origin.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axp_browser_ipc::{
        NO_PARENT_SLOT, WireInputEvent, WireNodeEntry, WireNodeRef, WireObservation,
        WireProjectionPatch,
    };
    use axp_browser_proto::DevToolsSnapshot;
    use serde_json::json;

    use crate::adapter::{
        ActRequest, ActionResult, CaptureResult, EngineAdapter, InputResult, NavigatedState,
        SettledState, WatermarkState,
    };
    use crate::error::HostError;
    use crate::frame_tree::{FrameEntry, RectF32};
    use crate::server::provider::handlers::{handle_act, handle_find, handle_observe, handle_open};
    use crate::server::state::{BrowserServerOptions, BrowserServerState};

    struct MultiFrameAdapter {
        observe_calls: AtomicUsize,
    }

    impl EngineAdapter for MultiFrameAdapter {
        async fn open_url(&self, tab_id: u64, url: &str) -> Result<NavigatedState, HostError> {
            Ok(NavigatedState {
                tab_id,
                frame_id: 1,
                origin_id: 1,
                document_epoch: 1,
                url: url.to_owned(),
            })
        }
        async fn navigate(
            &self,
            tab_id: u64,
            _f: u64,
            url: &str,
        ) -> Result<NavigatedState, HostError> {
            self.open_url(tab_id, url).await
        }
        async fn watermark(&self, frame_id: u64) -> Result<WatermarkState, HostError> {
            Ok(WatermarkState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
            })
        }
        async fn wait_settled(
            &self,
            frame_id: u64,
            _q: u64,
            _m: u64,
        ) -> Result<SettledState, HostError> {
            Ok(SettledState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
                settled: true,
            })
        }
        async fn observe(
            &self,
            frame_id: u64,
            _since: Option<u64>,
            _max: u32,
        ) -> Result<WireObservation, HostError> {
            self.observe_calls.fetch_add(1, Ordering::SeqCst);
            let (origin_id, slot_index, label, enabled, selected, expanded) = if frame_id == 1 {
                (1, 1, "RootBtn", Some(false), None, Some(true))
            } else {
                // Intentionally collide on (slot_index = 1, generation = 1) across frames.
                (2, 1, "ChildBtn", Some(true), Some(true), None)
            };
            Ok(WireObservation::Patch(WireProjectionPatch {
                frame_id,
                origin_id,
                document_epoch: 1,
                cursor: 1,
                mutation_seq: 1,
                is_snapshot: true,
                omitted_nodes: 0,
                nodes: vec![WireNodeEntry {
                    slot_index,
                    slot_generation: 1,
                    parent_slot: NO_PARENT_SLOT,
                    role: "button".to_owned(),
                    label: label.to_owned(),
                    value: None,
                    bounds: [0.0, 0.0, 40.0, 20.0],
                    enabled,
                    focused: None,
                    selected,
                    expanded,
                }],
                removed_slots: Vec::new(),
                geometry_scroll_deltas: Vec::new(),
            }))
        }
        async fn find(
            &self,
            frame_id: u64,
            _q: &str,
            _l: u32,
        ) -> Result<Vec<WireNodeRef>, HostError> {
            Ok(vec![WireNodeRef {
                frame_id,
                origin_id: if frame_id == 1 { 1 } else { 2 },
                document_epoch: 1,
                slot_index: if frame_id == 1 { 1 } else { 9 },
                slot_generation: 1,
            }])
        }
        async fn act(&self, req: ActRequest) -> Result<ActionResult, HostError> {
            Ok(ActionResult {
                applied: req.frame_id == 2,
                mutation_seq: 2,
                detail: None,
                dialogs: Vec::new(),
            })
        }
        async fn push_control_generation(&self, g: u64) -> Result<u64, HostError> {
            Ok(g)
        }
        async fn capture(&self, _f: u64, _w: u32, _h: u32) -> Result<CaptureResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn send_input(&self, _f: u64, _e: WireInputEvent) -> Result<InputResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn query_devtools(&self, _f: u64) -> Result<DevToolsSnapshot, HostError> {
            Ok(DevToolsSnapshot::default())
        }
        async fn close(&self, _t: u64) -> Result<(), HostError> {
            Ok(())
        }
    }

    async fn setup_child_frame_state() -> Result<
        (
            Arc<MultiFrameAdapter>,
            Arc<BrowserServerState<MultiFrameAdapter>>,
            u64,
        ),
        Box<dyn std::error::Error>,
    > {
        let adapter = Arc::new(MultiFrameAdapter {
            observe_calls: AtomicUsize::new(0),
        });
        let state = Arc::new(BrowserServerState::with_options(
            Arc::clone(&adapter),
            BrowserServerOptions {
                enforce_agent_grants: false,
                ..BrowserServerOptions::default()
            },
        )?);
        let opened = handle_open(&state, &json!({ "url": "https://example.test/root" })).await?;
        let opened_val = opened.result.ok_or("missing open result")?;
        let tab_id = opened_val["tab_id"].as_u64().ok_or("missing tab_id")?;
        if let Ok(mut tree) = state.frame_tree.lock() {
            tree.attach_child_frame(
                2,
                FrameEntry {
                    tab_id,
                    parent_frame_id: Some(1),
                    renderer_pid: 9999,
                    origin_id: 2,
                    document_epoch: 1,
                    surface_id: None,
                    parent_clip_rect: RectF32 {
                        x: 0.0,
                        y: 0.0,
                        width: 100.0,
                        height: 100.0,
                    },
                    transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    z_order: 1,
                    visible: true,
                },
            )?;
        }
        if let Ok(mut policy) = state.security_policy.lock() {
            let child_slot = crate::process_pool::ProcessSlotId(2);
            let child_site = crate::process_pool::SiteInstanceKey::new(
                "default",
                "https://child.example.test",
                crate::process_pool::CoopCoepGroup::Default,
            )?;
            policy.bind_process(child_slot, child_site);
            policy.bind_frame(child_slot, 2)?;
        }
        Ok((adapter, state, tab_id))
    }

    #[tokio::test]
    async fn child_frame_observe_find_act_and_query_cache() -> Result<(), Box<dyn std::error::Error>>
    {
        let (adapter, state, tab_id) = setup_child_frame_state().await?;

        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_out = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx).await?;
        let obs_val = obs_out.result.ok_or("missing observe result")?;
        assert_eq!(obs_val["content_trust"], "untrusted_web");
        assert_eq!(obs_val["nodes"].as_array().map(Vec::len), Some(2));
        let child_ref = obs_val["nodes"][1]["opaque_ref"]
            .as_str()
            .ok_or("missing child ref")?;

        let find_out = handle_find(&state, &json!({ "tab_id": tab_id, "query": "btn" })).await?;
        let find_val = find_out.result.ok_or("missing find result")?;
        assert_eq!(find_val["content_trust"], "untrusted_web");
        assert_eq!(find_val["matches"].as_array().map(Vec::len), Some(2));

        let act_out = handle_act(
            &state,
            &json!({ "opaque_ref": child_ref, "action": "activate" }),
        )
        .await?;
        let act_val = act_out.result.ok_or("missing act result")?;
        assert_eq!(act_val["applied"], true);

        let before = adapter.observe_calls.load(Ordering::SeqCst);
        let q1 = crate::server::provider::query::handle_query(
            &state,
            &json!({
                "tab": tab_id,
                "predicates": [{ "field": "selected", "op": "eq", "value": true }]
            }),
        )
        .await?;
        let q1_val = q1.result.ok_or("missing query result")?;
        assert_eq!(q1_val["content_trust"], "untrusted_web");
        assert_eq!(q1_val["rows"].as_array().map(Vec::len), Some(1));
        let queried_ref = q1_val["rows"][0]["ref"]
            .as_str()
            .ok_or("missing queried child ref")?;
        let queried_token = crate::server::state::decode_hex_opaque_ref(queried_ref)?;
        let queried_payload = queried_token.open(state.session_key())?;
        assert_eq!(
            queried_payload.frame_id, 2,
            "query row must seal child frame_id even when (slot_index, generation) collides"
        );
        assert_eq!(queried_payload.origin_id, 2);
        let after_first = adapter.observe_calls.load(Ordering::SeqCst);

        let _q2 =
            crate::server::provider::query::handle_query(&state, &json!({ "tab": tab_id })).await?;
        let after_second = adapter.observe_calls.load(Ordering::SeqCst);
        assert!(after_first > before);
        assert_eq!(
            after_second, after_first,
            "second query must hit ObservationCache"
        );
        Ok(())
    }

    #[tokio::test]
    async fn fill_secret_uses_child_frame_origin_and_rejects_parent_secret()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::vault::CredentialVault;
        use zeroize::Zeroizing;

        let (_adapter, state, tab_id) = setup_child_frame_state().await?;
        let vault = Arc::new(CredentialVault::in_memory(Zeroizing::new([0x33u8; 32]))?);
        vault.put(
            "default",
            "https://example.test",
            "parent-entry",
            "alice",
            "parent-secret",
        )?;
        vault.put(
            "default",
            "https://child.example.test",
            "child-entry",
            "bob",
            "child-secret",
        )?;
        state.subsystems().set_vault(Some(vault))?;

        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_out = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx).await?;
        let obs_val = obs_out.result.ok_or("missing observe result")?;
        let child_ref = obs_val["nodes"][1]["opaque_ref"]
            .as_str()
            .ok_or("missing child ref")?
            .to_owned();

        let parent_attempt = handle_act(
            &state,
            &json!({
                "opaque_ref": child_ref,
                "action": "fill_secret",
                "vault_entry_id": "parent-entry"
            }),
        )
        .await;
        assert!(
            parent_attempt.is_err(),
            "child frame must not fill parent origin secret"
        );

        let child_attempt = handle_act(
            &state,
            &json!({
                "opaque_ref": child_ref,
                "action": "fill_secret",
                "vault_entry_id": "child-entry"
            }),
        )
        .await?;
        let child_val = child_attempt.result.ok_or("missing child act result")?;
        assert_eq!(child_val["applied"], true);
        assert_eq!(child_val["detail"], "secret filled");

        // Unbinding the child frame must fail closed instead of falling back to tab.url.
        if let Ok(mut policy) = state.security_policy.lock() {
            policy.unbind_process(crate::process_pool::ProcessSlotId(2));
        }
        let unbound_res = state.frame_site_origin(2, "default");
        assert!(
            unbound_res.is_err(),
            "unbound child frame must fail closed on origin lookup"
        );
        Ok(())
    }

    #[tokio::test]
    async fn navigate_invalidates_cached_child_frame_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_adapter, state, tab_id) = setup_child_frame_state().await?;
        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let _obs = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx).await?;
        {
            let cache = state
                .observation_cache()
                .lock()
                .map_err(|_| "cache lock poisoned")?;
            assert!(
                cache.lookup(2).is_some(),
                "child frame observation must be cached before navigate"
            );
        }

        let _nav = crate::server::provider::nav_tabs::handle_navigate(
            &state,
            &json!({ "tab_id": tab_id, "url": "https://other.example.test/next" }),
        )
        .await?;
        let cache = state
            .observation_cache()
            .lock()
            .map_err(|_| "cache lock poisoned")?;
        assert!(
            cache.lookup(2).is_none(),
            "browser.navigate must evict cached child frame observation for the tab"
        );
        Ok(())
    }

    #[tokio::test]
    async fn capture_target_ref_rejects_cross_frame_ref() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_adapter, state, tab_id) = setup_child_frame_state().await?;
        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_out = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx).await?;
        let obs_val = obs_out.result.ok_or("missing observe result")?;
        let child_ref = obs_val["nodes"][1]["opaque_ref"]
            .as_str()
            .ok_or("missing child ref")?
            .to_owned();

        let cap_res = crate::server::provider::capture::handle_capture(
            &state,
            &json!({ "tab_id": tab_id, "target_ref": child_ref }),
        )
        .await;
        assert!(
            cap_res.is_err(),
            "browser.capture with cross-frame target_ref must fail closed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn observe_emits_consistent_metadata_for_root_and_child_nodes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_adapter, state, tab_id) = setup_child_frame_state().await?;
        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_out = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx).await?;
        let obs_val = obs_out.result.ok_or("missing observe result")?;
        let nodes = obs_val["nodes"].as_array().ok_or("missing nodes array")?;
        assert_eq!(nodes.len(), 2);

        for (node, expected_frame, expected_origin) in [(&nodes[0], 1, 1), (&nodes[1], 2, 2)] {
            assert_eq!(node["frame_id"], expected_frame);
            assert_eq!(node["origin_id"], expected_origin);
            let obj = node.as_object().ok_or("node must be object")?;
            for key in ["enabled", "focused", "selected", "expanded"] {
                assert!(obj.contains_key(key), "missing metadata key `{key}`");
            }
        }
        assert_eq!(nodes[0]["enabled"], false);
        assert_eq!(nodes[0]["expanded"], true);
        assert_eq!(nodes[1]["enabled"], true);
        assert_eq!(nodes[1]["selected"], true);
        Ok(())
    }

    struct StallingChildAdapter;

    impl EngineAdapter for StallingChildAdapter {
        async fn open_url(&self, tab_id: u64, url: &str) -> Result<NavigatedState, HostError> {
            Ok(NavigatedState {
                tab_id,
                frame_id: 1,
                origin_id: 1,
                document_epoch: 1,
                url: url.to_owned(),
            })
        }
        async fn navigate(
            &self,
            tab_id: u64,
            _f: u64,
            url: &str,
        ) -> Result<NavigatedState, HostError> {
            self.open_url(tab_id, url).await
        }
        async fn watermark(&self, frame_id: u64) -> Result<WatermarkState, HostError> {
            if frame_id == 3 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(WatermarkState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
            })
        }
        async fn wait_settled(
            &self,
            frame_id: u64,
            _q: u64,
            _m: u64,
        ) -> Result<SettledState, HostError> {
            Ok(SettledState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
                settled: true,
            })
        }
        async fn observe(
            &self,
            frame_id: u64,
            _since: Option<u64>,
            _max: u32,
        ) -> Result<WireObservation, HostError> {
            if frame_id == 3 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(WireObservation::Patch(WireProjectionPatch {
                frame_id,
                origin_id: frame_id,
                document_epoch: 1,
                cursor: 1,
                mutation_seq: 1,
                is_snapshot: true,
                omitted_nodes: 0,
                nodes: vec![WireNodeEntry {
                    slot_index: 1,
                    slot_generation: 1,
                    parent_slot: NO_PARENT_SLOT,
                    role: "button".to_owned(),
                    label: format!("Btn-{frame_id}"),
                    value: None,
                    bounds: [0.0, 0.0, 40.0, 20.0],
                    enabled: Some(true),
                    focused: Some(false),
                    selected: Some(false),
                    expanded: None,
                }],
                removed_slots: Vec::new(),
                geometry_scroll_deltas: Vec::new(),
            }))
        }
        async fn find(
            &self,
            frame_id: u64,
            _q: &str,
            _l: u32,
        ) -> Result<Vec<WireNodeRef>, HostError> {
            if frame_id == 3 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(vec![WireNodeRef {
                frame_id,
                origin_id: frame_id,
                document_epoch: 1,
                slot_index: 1,
                slot_generation: 1,
            }])
        }
        async fn act(&self, _req: ActRequest) -> Result<ActionResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn push_control_generation(&self, g: u64) -> Result<u64, HostError> {
            Ok(g)
        }
        async fn capture(&self, _f: u64, _w: u32, _h: u32) -> Result<CaptureResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn send_input(&self, _f: u64, _e: WireInputEvent) -> Result<InputResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn query_devtools(&self, _f: u64) -> Result<DevToolsSnapshot, HostError> {
            Ok(DevToolsSnapshot::default())
        }
        async fn close(&self, _t: u64) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn stalled_child_frame_times_out_without_blocking_healthy_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new(BrowserServerState::with_options(
            Arc::new(StallingChildAdapter),
            BrowserServerOptions {
                enforce_agent_grants: false,
                ..BrowserServerOptions::default()
            },
        )?);
        let opened = handle_open(&state, &json!({ "url": "https://example.test/root" })).await?;
        let tab_id = opened.result.ok_or("missing open result")?["tab_id"]
            .as_u64()
            .ok_or("missing tab_id")?;
        if let Ok(mut tree) = state.frame_tree.lock() {
            for (frame_id, pid, origin_id) in [(2u64, 9002u32, 2u64), (3u64, 9003u32, 3u64)] {
                tree.attach_child_frame(
                    frame_id,
                    FrameEntry {
                        tab_id,
                        parent_frame_id: Some(1),
                        renderer_pid: pid,
                        origin_id,
                        document_epoch: 1,
                        surface_id: None,
                        parent_clip_rect: RectF32 {
                            x: 0.0,
                            y: 0.0,
                            width: 100.0,
                            height: 100.0,
                        },
                        transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                        z_order: 1,
                        visible: true,
                    },
                )?;
            }
        }
        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_val = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx)
            .await?
            .result
            .ok_or("missing observe result")?;
        let obs_nodes = obs_val["nodes"].as_array().ok_or("missing nodes")?;
        assert_eq!(obs_nodes.len(), 2, "healthy root + child 2 must return");
        assert_eq!(obs_nodes[0]["frame_id"], 1);
        assert_eq!(obs_nodes[1]["frame_id"], 2);

        let find_val = handle_find(&state, &json!({ "tab_id": tab_id, "query": "btn" }))
            .await?
            .result
            .ok_or("missing find result")?;
        assert_eq!(find_val["matches"].as_array().map(Vec::len), Some(2));

        let query_val =
            crate::server::provider::query::handle_query(&state, &json!({ "tab": tab_id }))
                .await?
                .result
                .ok_or("missing query result")?;
        assert_eq!(query_val["rows"].as_array().map(Vec::len), Some(2));
        Ok(())
    }

    struct ChallengeChildAdapter;

    impl EngineAdapter for ChallengeChildAdapter {
        async fn open_url(&self, tab_id: u64, url: &str) -> Result<NavigatedState, HostError> {
            Ok(NavigatedState {
                tab_id,
                frame_id: 1,
                origin_id: 1,
                document_epoch: 1,
                url: url.to_owned(),
            })
        }
        async fn navigate(
            &self,
            tab_id: u64,
            _f: u64,
            url: &str,
        ) -> Result<NavigatedState, HostError> {
            self.open_url(tab_id, url).await
        }
        async fn watermark(&self, frame_id: u64) -> Result<WatermarkState, HostError> {
            Ok(WatermarkState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
            })
        }
        async fn wait_settled(
            &self,
            frame_id: u64,
            _q: u64,
            _m: u64,
        ) -> Result<SettledState, HostError> {
            Ok(SettledState {
                frame_id,
                document_epoch: 1,
                mutation_seq: 1,
                cursor: 1,
                settled: true,
            })
        }
        async fn observe(
            &self,
            frame_id: u64,
            _since: Option<u64>,
            _max: u32,
        ) -> Result<WireObservation, HostError> {
            let (origin_id, nodes) = if frame_id == 1 {
                (
                    1,
                    vec![WireNodeEntry {
                        slot_index: 1,
                        slot_generation: 1,
                        parent_slot: NO_PARENT_SLOT,
                        role: "heading".to_owned(),
                        label: "Checkout".to_owned(),
                        value: None,
                        bounds: [0.0, 0.0, 100.0, 20.0],
                        enabled: Some(true),
                        focused: Some(false),
                        selected: None,
                        expanded: None,
                    }],
                )
            } else {
                (
                    2,
                    vec![
                        WireNodeEntry {
                            slot_index: 1,
                            slot_generation: 1,
                            parent_slot: NO_PARENT_SLOT,
                            role: "region".to_owned(),
                            label: "cf-turnstile".to_owned(),
                            value: None,
                            bounds: [0.0, 0.0, 100.0, 40.0],
                            enabled: Some(true),
                            focused: Some(false),
                            selected: None,
                            expanded: None,
                        },
                        WireNodeEntry {
                            slot_index: 2,
                            slot_generation: 1,
                            parent_slot: 1,
                            role: "checkbox".to_owned(),
                            label: "Verify you are human".to_owned(),
                            value: None,
                            bounds: [0.0, 0.0, 20.0, 20.0],
                            enabled: Some(true),
                            focused: Some(false),
                            selected: Some(false),
                            expanded: None,
                        },
                    ],
                )
            };
            Ok(WireObservation::Patch(WireProjectionPatch {
                frame_id,
                origin_id,
                document_epoch: 1,
                cursor: 1,
                mutation_seq: 1,
                is_snapshot: true,
                omitted_nodes: 0,
                nodes,
                removed_slots: Vec::new(),
                geometry_scroll_deltas: Vec::new(),
            }))
        }
        async fn find(
            &self,
            _frame_id: u64,
            _q: &str,
            _l: u32,
        ) -> Result<Vec<WireNodeRef>, HostError> {
            Ok(Vec::new())
        }
        async fn act(&self, _req: ActRequest) -> Result<ActionResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn push_control_generation(&self, g: u64) -> Result<u64, HostError> {
            Ok(g)
        }
        async fn capture(&self, _f: u64, _w: u32, _h: u32) -> Result<CaptureResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn send_input(&self, _f: u64, _e: WireInputEvent) -> Result<InputResult, HostError> {
            Err(HostError::FaultInjected("unused".to_owned()))
        }
        async fn query_devtools(&self, _f: u64) -> Result<DevToolsSnapshot, HostError> {
            Ok(DevToolsSnapshot::default())
        }
        async fn close(&self, _t: u64) -> Result<(), HostError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn observe_detects_challenge_in_child_iframe() -> Result<(), Box<dyn std::error::Error>> {
        let state = Arc::new(BrowserServerState::with_options(
            Arc::new(ChallengeChildAdapter),
            BrowserServerOptions {
                enforce_agent_grants: false,
                ..BrowserServerOptions::default()
            },
        )?);
        let opened = handle_open(&state, &json!({ "url": "https://shop.test/checkout" })).await?;
        let tab_id = opened.result.ok_or("missing open result")?["tab_id"]
            .as_u64()
            .ok_or("missing tab_id")?;
        if let Ok(mut tree) = state.frame_tree.lock() {
            tree.attach_child_frame(
                2,
                FrameEntry {
                    tab_id,
                    parent_frame_id: Some(1),
                    renderer_pid: 9010,
                    origin_id: 2,
                    document_epoch: 1,
                    surface_id: None,
                    parent_clip_rect: RectF32 {
                        x: 0.0,
                        y: 0.0,
                        width: 100.0,
                        height: 100.0,
                    },
                    transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    z_order: 1,
                    visible: true,
                },
            )?;
        }
        let ctx = axp_core::InvocationContext {
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        let obs_val = handle_observe(&state, &json!({ "tab_id": tab_id }), ctx)
            .await?
            .result
            .ok_or("missing observe result")?;
        assert_eq!(obs_val["challenge_detected"], true);
        assert_eq!(obs_val["challenge_kind"], "cloudflare_turnstile");
        Ok(())
    }
}
