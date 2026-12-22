//! Async `EngineAdapter` trait (native RPITIT) and `InProcessTestAdapter`.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use axp_browser_ipc::{
    NO_PARENT_SLOT, WireActionOp, WireDialogEvent, WireInputEvent, WireNodeEntry, WireNodeRef,
    WireObservation, WireProjectionPatch, WireRect,
};
use axp_browser_proto::DevToolsSnapshot;

use crate::error::HostError;

/// Committed navigation state returned by `open_url` and `navigate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigatedState {
    /// Tab identifier owning the frame.
    pub tab_id: u64,
    /// Active frame identifier.
    pub frame_id: u64,
    /// Active origin identifier.
    pub origin_id: u64,
    /// Active document epoch.
    pub document_epoch: u64,
    /// Committed URL string.
    pub url: String,
}

/// Renderer watermark snapshot used to gate host observation cache freshness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkState {
    /// Target frame identifier.
    pub frame_id: u64,
    /// Current document epoch in the renderer.
    pub document_epoch: u64,
    /// Current mutation sequence counter.
    pub mutation_seq: u64,
    /// Current projection patch cursor.
    pub cursor: u64,
}

/// Renderer quiescence status returned by `wait_settled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledState {
    /// Target frame identifier.
    pub frame_id: u64,
    /// Current document epoch in the renderer.
    pub document_epoch: u64,
    /// Current mutation sequence counter.
    pub mutation_seq: u64,
    /// Current projection patch cursor.
    pub cursor: u64,
    /// `true` when the frame has no pending fetches or in-flight work.
    pub settled: bool,
}

/// Fenced action dispatch parameters sent to an `EngineAdapter`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActRequest {
    /// Target frame identifier.
    pub frame_id: u64,
    /// Expected origin identifier.
    pub origin_id: u64,
    /// Expected document epoch.
    pub document_epoch: u64,
    /// Authoritative control generation fencing stale agent actions.
    pub control_generation: u64,
    /// Target node slot index.
    pub slot_index: u32,
    /// Target node slot generation.
    pub slot_generation: u32,
    /// Action operation payload.
    pub op: WireActionOp,
}

/// Outcome returned by `EngineAdapter::act`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    /// `true` when the renderer applied the action.
    pub applied: bool,
    /// Renderer mutation sequence after the action attempt.
    pub mutation_seq: u64,
    /// Optional diagnostic detail.
    pub detail: Option<String>,
    /// Recorded untrusted-web JS dialogs triggered during the action turn.
    pub dialogs: Vec<WireDialogEvent>,
}

/// Outcome returned by `EngineAdapter::send_input`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputResult {
    /// `true` when the input changed DOM, focus, scroll, or requested navigation.
    pub applied: bool,
    /// Optional resolved URL when the input activated a link or submitted a GET form.
    pub navigate_url: Option<String>,
    /// Renderer mutation sequence after handling the event.
    pub mutation_seq: u64,
    /// Renderer projection cursor after handling the event.
    pub cursor: u64,
}

/// Captured RGBA8 frame pixels returned by `EngineAdapter::capture`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureResult {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Raw RGBA8 pixel buffer.
    pub rgba: Vec<u8>,
    /// Layout-resolved sensitive pixel regions requiring redaction for agents.
    pub sensitive_rects: Vec<WireRect>,
}

/// Async host-to-engine boundary implemented by IPC adapters and test doubles.
pub trait EngineAdapter: Send + Sync {
    /// Open `url` in a new tab root frame.
    fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> impl Future<Output = Result<NavigatedState, HostError>> + Send;

    /// Open `url` in a new tab root frame bound to `profile_id`.
    ///
    /// Adapters that do not isolate multiple profiles delegate to [`Self::open_url`].
    fn open_url_in_profile(
        &self,
        tab_id: u64,
        _profile_id: &str,
        url: &str,
    ) -> impl Future<Output = Result<NavigatedState, HostError>> + Send {
        self.open_url(tab_id, url)
    }

    /// Navigate an existing frame to `url`.
    fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> impl Future<Output = Result<NavigatedState, HostError>> + Send;

    /// Navigate an existing frame to `url` within `profile_id`.
    ///
    /// Adapters that do not isolate multiple profiles delegate to [`Self::navigate`].
    fn navigate_in_profile(
        &self,
        tab_id: u64,
        frame_id: u64,
        _profile_id: &str,
        url: &str,
    ) -> impl Future<Output = Result<NavigatedState, HostError>> + Send {
        self.navigate(tab_id, frame_id, url)
    }

    /// Query the renderer's live `(document_epoch, mutation_seq, cursor)` watermark.
    fn watermark(
        &self,
        frame_id: u64,
    ) -> impl Future<Output = Result<WatermarkState, HostError>> + Send;

    /// Check whether `frame_id` has settled within `quiet_window_ms` and `max_wait_ms`.
    fn wait_settled(
        &self,
        frame_id: u64,
        quiet_window_ms: u64,
        max_wait_ms: u64,
    ) -> impl Future<Output = Result<SettledState, HostError>> + Send;

    /// Request an incremental projection patch or full snapshot for `frame_id`.
    fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> impl Future<Output = Result<WireObservation, HostError>> + Send;

    /// Find semantic nodes matching `query` within `frame_id`.
    fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<WireNodeRef>, HostError>> + Send;

    /// Dispatch a control-generation-fenced semantic action.
    fn act(
        &self,
        request: ActRequest,
    ) -> impl Future<Output = Result<ActionResult, HostError>> + Send;

    /// Forward an interactive user input event to `frame_id`.
    fn send_input(
        &self,
        frame_id: u64,
        event: WireInputEvent,
    ) -> impl Future<Output = Result<InputResult, HostError>> + Send;

    /// Advance the renderer's live control generation fence.
    fn push_control_generation(
        &self,
        control_generation: u64,
    ) -> impl Future<Output = Result<u64, HostError>> + Send;

    /// Capture a bounded RGBA8 visual snapshot of `frame_id`.
    fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> impl Future<Output = Result<CaptureResult, HostError>> + Send;

    /// Query live DevTools telemetry snapshot for `frame_id`.
    fn query_devtools(
        &self,
        frame_id: u64,
    ) -> impl Future<Output = Result<DevToolsSnapshot, HostError>> + Send;

    /// Close `tab_id` and drop its associated frames.
    fn close(&self, tab_id: u64) -> impl Future<Output = Result<(), HostError>> + Send;
}

#[derive(Debug, Clone)]
struct SimFrame {
    tab_id: u64,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    url: String,
    mutation_seq: u64,
    cursor: u64,
    nodes: HashMap<u32, WireNodeEntry>,
}

#[derive(Debug, Default)]
struct InProcessState {
    next_frame_id: u64,
    next_origin_id: u64,
    live_control_generation: u64,
    frames: HashMap<u64, SimFrame>,
    injected_errors: VecDeque<HostError>,
}

/// Deterministic in-process `EngineAdapter` for host and renderer-loop tests.
#[derive(Debug, Clone, Default)]
pub struct InProcessTestAdapter {
    state: Arc<Mutex<InProcessState>>,
}

impl InProcessTestAdapter {
    /// Create a new `InProcessTestAdapter` at `control_generation = 0`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inject a fault returned by the next adapter operation.
    pub fn inject_next_error(&self, error: HostError) {
        if let Ok(mut state) = self.state.lock() {
            state.injected_errors.push_back(error);
        }
    }

    /// Return the renderer's current fenced `control_generation`.
    #[must_use]
    pub fn live_control_generation(&self) -> u64 {
        self.state
            .lock()
            .map_or(0, |state| state.live_control_generation)
    }

    /// Apply scripted node mutations to `frame_id` and bump `mutation_seq` and `cursor`.
    pub fn script_mutation(
        &self,
        frame_id: u64,
        nodes: Vec<WireNodeEntry>,
        removed_slots: &[u32],
    ) -> Result<WatermarkState, HostError> {
        let mut state = self.lock_state()?;
        let frame = state
            .frames
            .get_mut(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        for slot in removed_slots {
            frame.nodes.remove(slot);
        }
        for node in nodes {
            frame.nodes.insert(node.slot_index, node);
        }
        frame.mutation_seq = frame.mutation_seq.saturating_add(1);
        frame.cursor = frame.cursor.saturating_add(1);
        Ok(WatermarkState {
            frame_id: frame.frame_id,
            document_epoch: frame.document_epoch,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
        })
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, InProcessState>, HostError> {
        self.state
            .lock()
            .map_err(|_| HostError::FaultInjected("adapter state mutex poisoned".to_string()))
    }

    fn take_injected_error(state: &mut InProcessState) -> Result<(), HostError> {
        if let Some(err) = state.injected_errors.pop_front() {
            return Err(err);
        }
        Ok(())
    }
}

fn default_document_node(url: &str) -> WireNodeEntry {
    WireNodeEntry {
        slot_index: 0,
        slot_generation: 1,
        parent_slot: NO_PARENT_SLOT,
        role: "document".to_string(),
        label: url.to_string(),
        value: None,
        bounds: [0.0, 0.0, 1280.0, 720.0],
        enabled: Some(true),
        focused: None,
        selected: None,
        expanded: None,
    }
}

fn build_snapshot(frame: &SimFrame, max_nodes: u32) -> WireProjectionPatch {
    let mut nodes: Vec<WireNodeEntry> = frame.nodes.values().cloned().collect();
    nodes.sort_by_key(|node| node.slot_index);
    let omitted = nodes.len().saturating_sub(max_nodes as usize);
    nodes.truncate(max_nodes as usize);
    WireProjectionPatch {
        frame_id: frame.frame_id,
        origin_id: frame.origin_id,
        document_epoch: frame.document_epoch,
        cursor: frame.cursor,
        mutation_seq: frame.mutation_seq,
        is_snapshot: true,
        nodes,
        omitted_nodes: u32::try_from(omitted).unwrap_or(u32::MAX),
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    }
}

impl EngineAdapter for InProcessTestAdapter {
    async fn open_url(&self, tab_id: u64, url: &str) -> Result<NavigatedState, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        state.next_frame_id = state.next_frame_id.saturating_add(1);
        state.next_origin_id = state.next_origin_id.saturating_add(1);
        let frame_id = state.next_frame_id;
        let origin_id = state.next_origin_id;
        let mut nodes = HashMap::new();
        nodes.insert(0, default_document_node(url));
        let frame = SimFrame {
            tab_id,
            frame_id,
            origin_id,
            document_epoch: 1,
            url: url.to_string(),
            mutation_seq: 1,
            cursor: 1,
            nodes,
        };
        state.frames.insert(frame_id, frame);
        Ok(NavigatedState {
            tab_id,
            frame_id,
            origin_id,
            document_epoch: 1,
            url: url.to_string(),
        })
    }

    async fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> Result<NavigatedState, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let next_origin_id = state.next_origin_id.saturating_add(1);
        state.next_origin_id = next_origin_id;
        let frame = state
            .frames
            .get_mut(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        frame.tab_id = tab_id;
        frame.origin_id = next_origin_id;
        frame.document_epoch = frame.document_epoch.saturating_add(1);
        frame.url = url.to_string();
        frame.mutation_seq = frame.mutation_seq.saturating_add(1);
        frame.cursor = frame.cursor.saturating_add(1);
        frame.nodes.clear();
        frame.nodes.insert(0, default_document_node(url));
        Ok(NavigatedState {
            tab_id: frame.tab_id,
            frame_id: frame.frame_id,
            origin_id: frame.origin_id,
            document_epoch: frame.document_epoch,
            url: frame.url.clone(),
        })
    }

    async fn watermark(&self, frame_id: u64) -> Result<WatermarkState, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        Ok(WatermarkState {
            frame_id: frame.frame_id,
            document_epoch: frame.document_epoch,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
        })
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        _quiet_window_ms: u64,
        _max_wait_ms: u64,
    ) -> Result<SettledState, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        Ok(SettledState {
            frame_id: frame.frame_id,
            document_epoch: frame.document_epoch,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
            settled: true,
        })
    }

    async fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        if let Some(cursor) = since_cursor
            && cursor == frame.cursor
        {
            return Ok(WireObservation::Unchanged {
                frame_id: frame.frame_id,
                cursor: frame.cursor,
                mutation_seq: frame.mutation_seq,
            });
        }
        Ok(WireObservation::Patch(build_snapshot(frame, max_nodes)))
    }

    async fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<Vec<WireNodeRef>, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        let needle = query.to_ascii_lowercase();
        let mut matches: Vec<WireNodeRef> = frame
            .nodes
            .values()
            .filter(|node| {
                node.label.to_ascii_lowercase().contains(&needle)
                    || node.role.to_ascii_lowercase().contains(&needle)
            })
            .map(|node| WireNodeRef {
                frame_id: frame.frame_id,
                origin_id: frame.origin_id,
                document_epoch: frame.document_epoch,
                slot_index: node.slot_index,
                slot_generation: node.slot_generation,
            })
            .collect();
        matches.sort_by_key(|node| node.slot_index);
        matches.truncate(limit as usize);
        Ok(matches)
    }

    async fn act(&self, request: ActRequest) -> Result<ActionResult, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let live_gen = state.live_control_generation;
        if request.control_generation != live_gen {
            return Err(HostError::StaleControlGeneration {
                expected: live_gen,
                actual: request.control_generation,
            });
        }
        let frame = state
            .frames
            .get_mut(&request.frame_id)
            .ok_or(HostError::UnknownFrame(request.frame_id))?;
        if frame.origin_id != request.origin_id || frame.document_epoch != request.document_epoch {
            return Ok(ActionResult {
                applied: false,
                mutation_seq: frame.mutation_seq,
                detail: Some("stale frame identity".to_string()),
                dialogs: Vec::new(),
            });
        }
        let Some(node) = frame.nodes.get_mut(&request.slot_index) else {
            return Ok(ActionResult {
                applied: false,
                mutation_seq: frame.mutation_seq,
                detail: Some("unknown slot".to_string()),
                dialogs: Vec::new(),
            });
        };
        if node.slot_generation != request.slot_generation {
            return Ok(ActionResult {
                applied: false,
                mutation_seq: frame.mutation_seq,
                detail: Some("stale slot generation".to_string()),
                dialogs: Vec::new(),
            });
        }
        match request.op {
            WireActionOp::InputText { text } | WireActionOp::InputTextOpts { text, .. } => {
                node.value = Some(text);
            }
            WireActionOp::SetDate { value } => {
                node.value = Some(value);
            }
            _ => {}
        }
        frame.mutation_seq = frame.mutation_seq.saturating_add(1);
        frame.cursor = frame.cursor.saturating_add(1);
        Ok(ActionResult {
            applied: true,
            mutation_seq: frame.mutation_seq,
            detail: None,
            dialogs: Vec::new(),
        })
    }

    async fn send_input(
        &self,
        frame_id: u64,
        _event: WireInputEvent,
    ) -> Result<InputResult, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        Ok(InputResult {
            applied: false,
            navigate_url: None,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
        })
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        if control_generation > state.live_control_generation {
            state.live_control_generation = control_generation;
        }
        Ok(state.live_control_generation)
    }

    async fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<CaptureResult, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        if !state.frames.contains_key(&frame_id) {
            return Err(HostError::UnknownFrame(frame_id));
        }
        let width = max_width.min(1);
        let height = max_height.min(1);
        let rgba = vec![255u8; (width * height * 4) as usize];
        Ok(CaptureResult {
            width,
            height,
            rgba,
            sensitive_rects: Vec::new(),
        })
    }

    async fn query_devtools(&self, frame_id: u64) -> Result<DevToolsSnapshot, HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        let frame = state
            .frames
            .get(&frame_id)
            .ok_or(HostError::UnknownFrame(frame_id))?;
        Ok(DevToolsSnapshot {
            url: frame.url.clone(),
            title: frame.url.clone(),
            ..DevToolsSnapshot::default()
        })
    }

    async fn close(&self, tab_id: u64) -> Result<(), HostError> {
        let mut state = self.lock_state()?;
        Self::take_injected_error(&mut state)?;
        state.frames.retain(|_, frame| frame.tab_id != tab_id);
        Ok(())
    }
}
