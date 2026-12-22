//! `rkyv` + `bytecheck` wire command, patch, and reply types shared between
//! `axp-browser-host` and sandboxed renderers.

use crate::codec::{
    decode_checked_patch, decode_checked_request, decode_checked_response, encode_checked_patch,
    encode_checked_request, encode_checked_response,
};
use crate::error::IpcError;
use crate::input_wire::{WireInputEvent, WireInputOutcome};

/// Sentinel `parent_slot` indicating a root semantic node with no parent.
pub const NO_PARENT_SLOT: u32 = u32::MAX;

/// Maximum payload bytes permitted in a single `SubresourceChunk` IPC message (1 MiB).
pub const MAX_SUBRESOURCE_CHUNK_BYTES: usize = 1024 * 1024;

/// Maximum concurrent in-flight subresource chunks permitted per stream.
pub const MAX_SUBRESOURCE_CREDITS: u32 = 4;

/// Maximum number of subresource hints reported in a single `Navigated` reply.
pub const MAX_SUBRESOURCE_HINTS: usize = 32;

/// Maximum number of `localStorage` writes reported in a single `Navigated` reply.
pub const MAX_LOCAL_STORAGE_WRITES: usize = 256;

/// Maximum payload bytes permitted in a single `WireActionOp::UploadFile` operation (4 MiB).
pub const MAX_UPLOAD_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Compute a lowercase 16-hex-character 64-bit FNV-1a digest of `bytes`.
///
/// Returns an empty string when `bytes` is empty.
#[must_use]
pub fn fnv1a_64_hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Kind of subresource discovered during document parsing.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum WireSubresourceKind {
    /// Image subresource referenced by the document.
    Image,
    /// Stylesheet subresource referenced by the document.
    Stylesheet,
    /// Script subresource referenced by the document.
    Script,
    /// Programmatic JavaScript `fetch()` network request.
    Fetch,
    /// Same-origin HTML document subresource referenced by an `<iframe>`.
    Document,
}

/// Fetch and XMLHttpRequest credentials mode governing cookie attachment and CORS checks.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub enum WireCredentialsMode {
    /// Omit cookies on both same-origin and cross-origin requests.
    Omit,
    /// Attach cookies only on same-origin requests (default).
    #[default]
    SameOrigin,
    /// Attach cookies on same-origin and cross-origin requests.
    Include,
}

impl WireCredentialsMode {
    /// Return the lowercase string representation (`"omit"`, `"same-origin"`, or `"include"`).
    #[must_use]
    pub const fn as_header_str(self) -> &'static str {
        match self {
            Self::Omit => "omit",
            Self::SameOrigin => "same-origin",
            Self::Include => "include",
        }
    }

    /// Parse a credentials mode string (`"omit"` or `"include"`), defaulting to `SameOrigin`.
    #[must_use]
    pub fn from_header_str(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("omit") {
            Self::Omit
        } else if trimmed.eq_ignore_ascii_case("include") {
            Self::Include
        } else {
            Self::SameOrigin
        }
    }
}

/// Hint for a subresource referenced by a navigated document.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireSubresourceHint {
    /// Subresource category.
    pub kind: WireSubresourceKind,
    /// Raw URL attribute value from the document.
    pub raw_url: String,
    /// Optional HTTP method for `Fetch` hints (`None` defaults to `GET`).
    pub method: Option<String>,
    /// Optional request headers for `Fetch` hints.
    pub headers: Vec<(String, String)>,
    /// Optional request body bytes for `Fetch` hints.
    pub body: Option<Vec<u8>>,
    /// Credentials mode governing cookie attachment and CORS checks for `Fetch` hints.
    pub credentials: WireCredentialsMode,
    /// Optional request timeout in milliseconds for `Fetch` hints.
    pub timeout_ms: Option<u32>,
}

impl WireSubresourceHint {
    /// Construct a simple GET subresource hint with no custom headers or body.
    #[must_use]
    pub fn get(kind: WireSubresourceKind, raw_url: impl Into<String>) -> Self {
        Self {
            kind,
            raw_url: raw_url.into(),
            method: None,
            headers: Vec::new(),
            body: None,
            credentials: WireCredentialsMode::SameOrigin,
            timeout_ms: None,
        }
    }
}

/// Kind of synchronous browser JavaScript dialog intercepted inside a renderer.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum WireDialogKind {
    /// `window.alert(message)`.
    Alert,
    /// `window.confirm(message)`.
    Confirm,
    /// `window.prompt(message, defaultValue)`.
    Prompt,
}

/// Recorded untrusted-web JavaScript dialog event emitted during an action turn.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireDialogEvent {
    /// Dialog kind (`alert`, `confirm`, or `prompt`).
    pub kind: WireDialogKind,
    /// Untrusted dialog message text (bounded and truncated by the renderer).
    pub message: String,
    /// Optional default text supplied to `window.prompt`.
    pub default_value: Option<String>,
    /// Whether the active dialog policy accepted the dialog.
    pub accepted: bool,
}

/// Action operation dispatched from the host to a renderer target node.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum WireActionOp {
    /// Activate (click/submit) the target semantic node.
    Activate,
    /// Move focus to the target semantic node.
    Focus,
    /// Replace or enter text into the target semantic node.
    InputText {
        /// Text payload to apply to the node.
        text: String,
    },
    /// Replace or enter text into an input/textarea with optional clear and Enter submit.
    InputTextOpts {
        /// Text payload to apply to the node.
        text: String,
        /// Clear the existing value before applying `text`.
        clear_first: bool,
        /// Dispatch `keydown("Enter")` and submit an enclosing form if not prevented.
        submit_enter: bool,
    },
    /// Set an ISO-8601 date, time, or datetime-local value on a matching `<input>` control.
    SetDate {
        /// Validated ISO-8601 value string (`YYYY-MM-DD`, `HH:MM`, or `YYYY-MM-DDTHH:MM`).
        value: String,
    },
    /// Scroll the target semantic node by `(dx, dy)` CSS pixels.
    Scroll {
        /// Horizontal scroll delta.
        dx: f32,
        /// Vertical scroll delta.
        dy: f32,
    },
    /// Move the pointer over the target semantic node.
    Hover,
    /// Double-click the target semantic node.
    DoubleClick,
    /// Right-click (open context menu on) the target semantic node.
    RightClick,
    /// Select an option value on a `<select>` element.
    SelectOption {
        /// Option value string to select.
        value: String,
    },
    /// Dispatch a keyboard `keydown` event on the target node.
    KeyDown {
        /// KeyboardEvent `key` value (e.g. `"Enter"`, `"Escape"`).
        key: String,
    },
    /// Drag the source semantic node and drop it onto a target slot in the same frame.
    DragAndDrop {
        /// Target semantic node slot index inside the same frame.
        target_slot_index: u32,
        /// Target semantic node generation counter for ABA protection.
        target_slot_generation: u32,
    },
    /// Attach an approved file payload to an `<input type="file">` control.
    UploadFile {
        /// Sanitized basename of the uploaded file.
        filename: String,
        /// Raw file contents, bounded by [`MAX_UPLOAD_FILE_BYTES`].
        bytes: Vec<u8>,
    },
}

/// Correlated host-to-renderer IPC request envelope.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireRequest {
    /// Monotonic correlation identifier echoed in `WireResponse`.
    pub request_id: u64,
    /// Command payload for the renderer.
    pub command: HostToRenderer,
}

/// Command sent from `axp-browser-host` to a renderer process.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum HostToRenderer {
    /// Open a URL inside a new tab root frame.
    OpenUrl {
        /// Host-assigned tab identifier.
        tab_id: u64,
        /// Target URL string.
        url: String,
        /// Optional HTML payload pre-fetched by the host network layer.
        html: Option<String>,
        /// Initial `localStorage` key/value pairs seeded for the target origin.
        local_storage_seed: Vec<(String, String)>,
    },
    /// Navigate an existing frame to a new URL.
    Navigate {
        /// Host-assigned tab identifier.
        tab_id: u64,
        /// Target frame identifier.
        frame_id: u64,
        /// Target URL string.
        url: String,
        /// Optional HTML payload pre-fetched by the host network layer.
        html: Option<String>,
        /// Initial `localStorage` key/value pairs seeded for the target origin.
        local_storage_seed: Vec<(String, String)>,
    },
    /// Query the renderer's current document epoch, mutation sequence, and cursor.
    Watermark {
        /// Target frame identifier.
        frame_id: u64,
    },
    /// Query whether a frame has settled within a quiet window and wait budget.
    WaitSettled {
        /// Target frame identifier.
        frame_id: u64,
        /// Quiet window in milliseconds with no pending activity.
        quiet_window_ms: u64,
        /// Maximum wait budget in milliseconds.
        max_wait_ms: u64,
    },
    /// Request an incremental projection patch or full snapshot for a frame.
    Observe {
        /// Target frame identifier.
        frame_id: u64,
        /// Optional last patch cursor observed by the host.
        since_cursor: Option<u64>,
        /// Maximum number of nodes to return in a single patch.
        max_nodes: u32,
    },
    /// Search semantic nodes matching `query` within a frame.
    Find {
        /// Target frame identifier.
        frame_id: u64,
        /// Search query text.
        query: String,
        /// Maximum number of matches to return.
        limit: u32,
    },
    /// Dispatch a fenced semantic action against a specific node generation.
    Act {
        /// Target frame identifier.
        frame_id: u64,
        /// Expected origin identifier for the target frame.
        origin_id: u64,
        /// Expected document epoch for the target frame.
        document_epoch: u64,
        /// Host control generation token fencing stale agent actions.
        control_generation: u64,
        /// Target node slot index.
        slot_index: u32,
        /// Target node slot generation.
        slot_generation: u32,
        /// Action operation to perform.
        op: WireActionOp,
    },
    /// Forward an interactive user input event to a renderer frame.
    InputEvent {
        /// Target frame identifier.
        frame_id: u64,
        /// Input event payload.
        event: WireInputEvent,
    },
    /// Advance the renderer's live control generation fence.
    PushControlGeneration {
        /// New authoritative control generation from the host arbiter.
        control_generation: u64,
    },
    /// Request a bounded RGBA capture of a frame.
    Capture {
        /// Target frame identifier.
        frame_id: u64,
        /// Maximum capture width in pixels.
        max_width: u32,
        /// Maximum capture height in pixels.
        max_height: u32,
    },
    /// Query live DevTools telemetry snapshot for a frame as JSON.
    QueryDevTools {
        /// Target frame identifier.
        frame_id: u64,
    },
    /// Inject author-unmodifiable cosmetic ad-blocking CSS selectors for a frame.
    SetCosmeticRules {
        /// Target frame identifier.
        frame_id: u64,
        /// Cosmetic CSS selectors to force to `display: none !important`.
        selectors: Vec<String>,
    },
    /// Close a tab and release its renderer state.
    Close {
        /// Host-assigned tab identifier.
        tab_id: u64,
    },
    /// Deliver HTTP response headers for a host-brokered subresource stream.
    SubresourceHeaders {
        /// Stream identifier matching `RendererToHost::SubresourceFetchRequest`.
        stream_id: u64,
        /// Numeric HTTP status code.
        status: u16,
        /// Sanitized HTTP response headers.
        headers: Vec<(String, String)>,
        /// Optional `Content-Length` hint in bytes.
        total_len: Option<u64>,
    },
    /// Deliver a bounded chunk of response body bytes for a subresource stream.
    SubresourceChunk {
        /// Stream identifier matching `RendererToHost::SubresourceFetchRequest`.
        stream_id: u64,
        /// Zero-based sequential chunk index within the stream.
        seq: u32,
        /// Raw response bytes (at most `MAX_SUBRESOURCE_CHUNK_BYTES`).
        bytes: Vec<u8>,
        /// `true` when this chunk terminates the response body.
        eof: bool,
    },
    /// Enable or disable opt-in benchmark limits for the renderer.
    SetBenchMode {
        /// `true` to enable expanded benchmark JS and subresource limits.
        enabled: bool,
    },
    /// Advance a frame's event loop, draining due timers and one animation frame wave.
    TickFrame {
        /// Target frame identifier.
        frame_id: u64,
        /// Virtual time advance in milliseconds for due timers.
        advance_ms: u64,
    },
    /// Click the first element matching a CSS selector in a frame.
    ClickSelector {
        /// Target frame identifier.
        frame_id: u64,
        /// CSS selector matching the target element.
        selector: String,
    },
    /// Query the trimmed `textContent` of the first element matching a CSS selector.
    QuerySelectorText {
        /// Target frame identifier.
        frame_id: u64,
        /// CSS selector matching the target element.
        selector: String,
    },
}

/// Single semantic node entry transported inside a `WireProjectionPatch`.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireNodeEntry {
    /// Dense slot index within the frame's node table.
    pub slot_index: u32,
    /// Monotonic slot generation preventing stale slot reuse.
    pub slot_generation: u32,
    /// Parent slot index, or `NO_PARENT_SLOT` (`u32::MAX`) for roots.
    pub parent_slot: u32,
    /// Semantic role name.
    pub role: String,
    /// Accessible label or name.
    pub label: String,
    /// Optional current text or control value.
    pub value: Option<String>,
    /// Bounding rectangle `[x, y, width, height]` in frame coordinates.
    pub bounds: [f32; 4],
    /// Whether the node is interactable (`Some(false)` when disabled or `aria-disabled`).
    pub enabled: Option<bool>,
    /// Whether the node currently holds focus, when known.
    pub focused: Option<bool>,
    /// Whether the node is selected or checked (`selected`/`checked`/`aria-selected`).
    pub selected: Option<bool>,
    /// Whether the node is expanded (`aria-expanded`), when declared.
    pub expanded: Option<bool>,
}

/// Lightweight geometry and scroll offset delta for an existing node slot.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireGeometryScrollDelta {
    /// Target node slot index.
    pub slot_index: u32,
    /// Target node slot generation.
    pub slot_generation: u32,
    /// Updated horizontal scroll offset.
    pub scroll_x: f32,
    /// Updated vertical scroll offset.
    pub scroll_y: f32,
    /// Updated bounding rectangle `[x, y, width, height]`.
    pub bounds: [f32; 4],
}

/// Incremental semantic projection patch or full snapshot from a renderer.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireProjectionPatch {
    /// Frame identifier owning this projection patch.
    pub frame_id: u64,
    /// Origin identifier owning the active document.
    pub origin_id: u64,
    /// Document epoch that must match the host `FrameTree`.
    pub document_epoch: u64,
    /// Monotonic projection patch cursor.
    pub cursor: u64,
    /// Renderer mutation sequence reflected by this patch.
    pub mutation_seq: u64,
    /// `true` when this patch replaces all prior host validity state for the frame.
    pub is_snapshot: bool,
    /// Inserted or updated node entries.
    pub nodes: Vec<WireNodeEntry>,
    /// Nodes left out of `nodes` because of the node limit.
    pub omitted_nodes: u32,
    /// Slot indices removed in this patch.
    pub removed_slots: Vec<u32>,
    /// Geometry and scroll offset deltas applied without rebuilding node text.
    pub geometry_scroll_deltas: Vec<WireGeometryScrollDelta>,
}

/// Observation result returned for a `HostToRenderer::Observe` command.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum WireObservation {
    /// No new semantic changes occurred since the caller's cursor.
    Unchanged {
        /// Target frame identifier.
        frame_id: u64,
        /// Current unchanged projection cursor.
        cursor: u64,
        /// Current renderer mutation sequence.
        mutation_seq: u64,
    },
    /// Caller's cursor is stale or document epoch changed; request a full snapshot.
    ResetRequired {
        /// Target frame identifier.
        frame_id: u64,
        /// Current document epoch in the renderer.
        document_epoch: u64,
    },
    /// New projection patch or full snapshot.
    Patch(WireProjectionPatch),
}

/// Axis-aligned pixel rectangle transported across IPC.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireRect {
    /// Left pixel coordinate.
    pub x: u32,
    /// Top pixel coordinate.
    pub y: u32,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in pixels.
    pub height: u32,
}

/// Stable wire reference to a semantic node slot and generation.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireNodeRef {
    /// Frame identifier owning the node.
    pub frame_id: u64,
    /// Origin identifier owning the document.
    pub origin_id: u64,
    /// Document epoch owning the node.
    pub document_epoch: u64,
    /// Dense slot index inside the frame.
    pub slot_index: u32,
    /// Monotonic slot generation.
    pub slot_generation: u32,
}

/// Correlated renderer-to-host IPC reply envelope.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct WireResponse {
    /// Correlation identifier copied from the triggering `WireRequest`.
    pub request_id: u64,
    /// Reply payload from the renderer.
    pub reply: RendererToHost,
}

/// Reply payload sent from a renderer process to `axp-browser-host`.
// SAFETY: `rkyv` derives emit internal unsafe code for archived byte layout;
// all untrusted buffers are checked with `bytecheck` via `rkyv::access`.
#[allow(unsafe_code)]
#[derive(Debug, Clone, PartialEq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub enum RendererToHost {
    /// Result of `OpenUrl` or `Navigate`.
    Navigated {
        /// Tab identifier.
        tab_id: u64,
        /// Active frame identifier.
        frame_id: u64,
        /// Active origin identifier.
        origin_id: u64,
        /// Active document epoch.
        document_epoch: u64,
        /// Committed URL string.
        url: String,
        /// Bounded list of subresource hints discovered in the document.
        subresources: Vec<WireSubresourceHint>,
        /// Bounded list of `localStorage` mutations (`Some(value)` set, `None` remove)
        /// recorded during navigation, capped at `MAX_LOCAL_STORAGE_WRITES`.
        local_storage_writes: Vec<(String, Option<String>)>,
    },
    /// Current renderer watermark snapshot.
    Watermark {
        /// Frame identifier.
        frame_id: u64,
        /// Current document epoch.
        document_epoch: u64,
        /// Current mutation sequence.
        mutation_seq: u64,
        /// Current projection cursor.
        cursor: u64,
    },
    /// Result of `WaitSettled`.
    Settled {
        /// Frame identifier.
        frame_id: u64,
        /// Current document epoch.
        document_epoch: u64,
        /// Current mutation sequence.
        mutation_seq: u64,
        /// Current projection cursor.
        cursor: u64,
        /// `true` when the frame has no pending fetches or in-flight work.
        settled: bool,
    },
    /// Result of `Observe`.
    Observation(WireObservation),
    /// Result of `Find`.
    FindResult {
        /// Frame identifier searched.
        frame_id: u64,
        /// Matching semantic node references.
        matches: Vec<WireNodeRef>,
    },
    /// Result of `Act`.
    ActionOutcome {
        /// `true` when the action was applied in the renderer.
        applied: bool,
        /// Renderer mutation sequence after the action attempt.
        mutation_seq: u64,
        /// Optional diagnostic detail when rejected or noteworthy.
        detail: Option<String>,
        /// Recorded untrusted-web JS dialogs triggered during the action turn.
        dialogs: Vec<WireDialogEvent>,
    },
    /// Result of `InputEvent`.
    InputOutcome(WireInputOutcome),
    /// Renderer request asking the host network layer to execute a JSON `POST`.
    HttpPostRequest {
        /// Target URL string.
        url: String,
        /// Serialized JSON request payload.
        payload_json: String,
        /// Renderer mutation sequence after preparing the action.
        mutation_seq: u64,
    },
    /// Acknowledgement of `PushControlGeneration`.
    ControlGenAck {
        /// Live control generation enforced by the renderer.
        control_generation: u64,
    },
    /// Result of `Capture`.
    CaptureFrame {
        /// Captured frame width in pixels.
        width: u32,
        /// Captured frame height in pixels.
        height: u32,
        /// Raw RGBA8 pixel buffer.
        rgba: Vec<u8>,
        /// Layout-resolved sensitive pixel regions requiring redaction for agents.
        sensitive_rects: Vec<WireRect>,
    },
    /// Result of `QueryDevTools` serialized as JSON.
    DevToolsSnapshot {
        /// Frame identifier queried.
        frame_id: u64,
        /// Serialized `DevToolsSnapshot` JSON payload.
        json: String,
    },
    /// Acknowledgement of `SetCosmeticRules`.
    CosmeticRulesAck {
        /// Target frame identifier.
        frame_id: u64,
        /// Number of active cosmetic selectors applied.
        rule_count: u32,
    },
    /// Acknowledgement of `Close`.
    Closed {
        /// Closed tab identifier.
        tab_id: u64,
    },
    /// Renderer request asking the host network layer to stream a subresource.
    SubresourceFetchRequest {
        /// Renderer-assigned stream identifier.
        stream_id: u64,
        /// Frame identifier initiating the fetch.
        frame_id: u64,
        /// Control generation token fencing stale renderer requests.
        control_generation: u64,
        /// Target subresource URL.
        url: String,
        /// HTTP method name.
        method: String,
        /// Request headers supplied by the renderer.
        headers: Vec<(String, String)>,
        /// Maximum response body bytes accepted for this stream.
        max_body_bytes: u32,
    },
    /// Cancel an in-flight host-brokered subresource stream.
    SubresourceCancel {
        /// Stream identifier to abort.
        stream_id: u64,
    },
    /// Acknowledge host-delivered subresource headers or a body chunk.
    SubresourceAck {
        /// Stream identifier being acknowledged.
        stream_id: u64,
        /// Flow-control chunk credits granted to the host.
        credits: u32,
        /// Bounded `localStorage` write diffs produced when a completed subresource triggers script replay.
        local_storage_writes: Vec<(String, Option<String>)>,
    },
    /// Typed renderer-side error reply.
    Error {
        /// Numeric error code.
        code: u32,
        /// Human-readable error message.
        message: String,
    },
    /// Acknowledgement of `SetBenchMode`.
    BenchModeAck {
        /// Active benchmark mode state in the renderer.
        enabled: bool,
    },
    /// Result of `TickFrame`.
    TickFrameResult {
        /// Target frame identifier.
        frame_id: u64,
        /// Newly discovered subresources (dynamic scripts, module imports, fetches).
        pending_subresources: Vec<WireSubresourceHint>,
        /// Number of timers still queued after this tick.
        pending_timers: u32,
        /// Number of `requestAnimationFrame` callbacks still queued after this tick.
        pending_raf: u32,
        /// Most recent JavaScript error recorded on the frame, if any.
        last_script_error: Option<String>,
    },
    /// Result of `ClickSelector`.
    ClickSelectorResult {
        /// `true` when a matching element was found and clicked.
        clicked: bool,
        /// Most recent JavaScript error recorded on the frame, if any.
        last_script_error: Option<String>,
    },
    /// Result of `QuerySelectorText`.
    QuerySelectorTextResult {
        /// `true` when a matching element was found.
        found: bool,
        /// Trimmed `textContent` of the matched element when found.
        text: Option<String>,
    },
}

impl WireRequest {
    /// Encode this request with `rkyv` while enforcing `MAX_FRAME_BYTES`.
    pub fn encode_checked(&self) -> Result<Vec<u8>, IpcError> {
        encode_checked_request(self)
    }

    /// Run `bytecheck` verification and decode a request enforcing `MAX_FRAME_BYTES`.
    pub fn decode_checked(bytes: &[u8]) -> Result<Self, IpcError> {
        decode_checked_request(bytes)
    }
}

impl WireResponse {
    /// Encode this response with `rkyv` while enforcing frame, node, and depth limits.
    pub fn encode_checked(&self) -> Result<Vec<u8>, IpcError> {
        encode_checked_response(self)
    }

    /// Run `bytecheck` verification and decode a response enforcing frame, node, and depth limits.
    pub fn decode_checked(bytes: &[u8]) -> Result<Self, IpcError> {
        decode_checked_response(bytes)
    }
}

impl WireProjectionPatch {
    /// Encode this patch with `rkyv` while enforcing frame, node, and depth limits.
    pub fn encode_checked(&self) -> Result<Vec<u8>, IpcError> {
        encode_checked_patch(self)
    }

    /// Run `bytecheck` verification and decode a patch enforcing frame, node, and depth limits.
    pub fn decode_checked(bytes: &[u8]) -> Result<Self, IpcError> {
        decode_checked_patch(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigated_with_subresource_hints_round_trips() {
        let response = WireResponse {
            request_id: 42,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 4,
                url: "https://example.test/page".to_string(),
                subresources: vec![
                    WireSubresourceHint::get(WireSubresourceKind::Image, "/assets/logo.png"),
                    WireSubresourceHint::get(WireSubresourceKind::Stylesheet, "/assets/main.css"),
                    WireSubresourceHint::get(
                        WireSubresourceKind::Script,
                        "https://cdn.example.test/app.js",
                    ),
                ],
                local_storage_writes: Vec::new(),
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated with subresources");
        let decoded =
            WireResponse::decode_checked(&encoded).expect("decode navigated with subresources");
        assert_eq!(decoded, response);
    }

    #[test]
    fn navigated_without_subresource_hints_round_trips() {
        let response = WireResponse {
            request_id: 7,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 1,
                url: "https://example.test/empty".to_string(),
                subresources: Vec::new(),
                local_storage_writes: Vec::new(),
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated without subresources");
        let decoded =
            WireResponse::decode_checked(&encoded).expect("decode navigated without subresources");
        assert_eq!(decoded, response);
    }

    #[test]
    fn navigated_with_fetch_subresource_hint_round_trips() {
        let response = WireResponse {
            request_id: 99,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 5,
                url: "https://example.test/app".to_owned(),
                subresources: vec![WireSubresourceHint::get(
                    WireSubresourceKind::Fetch,
                    "/api/part",
                )],
                local_storage_writes: Vec::new(),
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated with fetch subresource");
        let decoded = WireResponse::decode_checked(&encoded)
            .expect("decode navigated with fetch subresource");
        assert_eq!(decoded, response);
    }

    #[test]
    fn navigated_with_post_fetch_subresource_hint_round_trips() {
        let response = WireResponse {
            request_id: 100,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 6,
                url: "https://example.test/app".to_owned(),
                subresources: vec![WireSubresourceHint {
                    kind: WireSubresourceKind::Fetch,
                    raw_url: "/api/submit".to_owned(),
                    method: Some("POST".to_owned()),
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("x-csrf-token".to_owned(), "tok-123".to_owned()),
                    ],
                    body: Some(br#"{"item":"widget","qty":2}"#.to_vec()),
                    credentials: WireCredentialsMode::SameOrigin,
                    timeout_ms: None,
                }],
                local_storage_writes: Vec::new(),
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated with post fetch subresource");
        let decoded = WireResponse::decode_checked(&encoded)
            .expect("decode navigated with post fetch subresource");
        assert_eq!(decoded, response);
    }

    #[test]
    fn navigated_with_fetch_credentials_and_timeout_round_trips() {
        let response = WireResponse {
            request_id: 105,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 8,
                url: "https://example.test/app".to_owned(),
                subresources: vec![
                    WireSubresourceHint {
                        kind: WireSubresourceKind::Fetch,
                        raw_url: "https://api.example.test/omit".to_owned(),
                        method: Some("GET".to_owned()),
                        headers: vec![("accept".to_owned(), "application/json".to_owned())],
                        body: None,
                        credentials: WireCredentialsMode::Omit,
                        timeout_ms: Some(100),
                    },
                    WireSubresourceHint {
                        kind: WireSubresourceKind::Fetch,
                        raw_url: "https://example.test/same-origin".to_owned(),
                        method: Some("GET".to_owned()),
                        headers: Vec::new(),
                        body: None,
                        credentials: WireCredentialsMode::SameOrigin,
                        timeout_ms: None,
                    },
                    WireSubresourceHint {
                        kind: WireSubresourceKind::Fetch,
                        raw_url: "https://api.example.test/session".to_owned(),
                        method: Some("GET".to_owned()),
                        headers: vec![("accept".to_owned(), "application/json".to_owned())],
                        body: None,
                        credentials: WireCredentialsMode::Include,
                        timeout_ms: Some(150),
                    },
                ],
                local_storage_writes: Vec::new(),
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated with fetch credentials and timeout");
        let decoded = WireResponse::decode_checked(&encoded)
            .expect("decode navigated with fetch credentials and timeout");
        assert_eq!(decoded, response);
    }

    #[test]
    fn credentials_mode_header_str_round_trips() {
        assert_eq!(
            WireCredentialsMode::default(),
            WireCredentialsMode::SameOrigin
        );
        for (mode, expected) in [
            (WireCredentialsMode::Omit, "omit"),
            (WireCredentialsMode::SameOrigin, "same-origin"),
            (WireCredentialsMode::Include, "include"),
        ] {
            assert_eq!(mode.as_header_str(), expected);
            assert_eq!(WireCredentialsMode::from_header_str(expected), mode);
        }
        assert_eq!(
            WireCredentialsMode::from_header_str("unknown"),
            WireCredentialsMode::SameOrigin
        );
        assert_eq!(
            WireCredentialsMode::from_header_str(""),
            WireCredentialsMode::SameOrigin
        );
    }

    #[test]
    fn fnv1a_64_hex_matches_empty_and_known_vectors() {
        assert_eq!(fnv1a_64_hex(b""), "");
        assert_eq!(fnv1a_64_hex(b"a"), "af63dc4c8601ec8c");
        assert_eq!(fnv1a_64_hex(b"foobar"), "85944171f73967e8");
    }

    #[test]
    fn open_url_and_navigate_local_storage_seed_round_trip() {
        let open_req = WireRequest {
            request_id: 101,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "https://example.test/".to_owned(),
                html: Some("<p>hi</p>".to_owned()),
                local_storage_seed: vec![
                    ("theme".to_owned(), "dark".to_owned()),
                    ("token".to_owned(), "abc".to_owned()),
                ],
            },
        };
        let encoded_open = open_req.encode_checked().expect("encode open_url");
        let decoded_open = WireRequest::decode_checked(&encoded_open).expect("decode open_url");
        assert_eq!(decoded_open, open_req);

        let nav_req = WireRequest {
            request_id: 102,
            command: HostToRenderer::Navigate {
                tab_id: 1,
                frame_id: 2,
                url: "https://example.test/next".to_owned(),
                html: None,
                local_storage_seed: vec![("draft".to_owned(), "hello".to_owned())],
            },
        };
        let encoded_nav = nav_req.encode_checked().expect("encode navigate");
        let decoded_nav = WireRequest::decode_checked(&encoded_nav).expect("decode navigate");
        assert_eq!(decoded_nav, nav_req);
    }

    #[test]
    fn navigated_with_local_storage_writes_round_trips() {
        let response = WireResponse {
            request_id: 103,
            reply: RendererToHost::Navigated {
                tab_id: 1,
                frame_id: 2,
                origin_id: 3,
                document_epoch: 7,
                url: "https://example.test/store".to_owned(),
                subresources: Vec::new(),
                local_storage_writes: vec![
                    ("theme".to_owned(), Some("light".to_owned())),
                    ("obsolete".to_owned(), None),
                ],
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode navigated with local_storage_writes");
        let decoded = WireResponse::decode_checked(&encoded)
            .expect("decode navigated with local_storage_writes");
        assert_eq!(decoded, response);
    }

    #[test]
    fn subresource_ack_with_local_storage_writes_round_trips() {
        let response = WireResponse {
            request_id: 104,
            reply: RendererToHost::SubresourceAck {
                stream_id: 9,
                credits: MAX_SUBRESOURCE_CREDITS,
                local_storage_writes: vec![
                    ("async_token".to_owned(), Some("TOK-W15".to_owned())),
                    ("stale_key".to_owned(), None),
                ],
            },
        };

        let encoded = response
            .encode_checked()
            .expect("encode subresource ack with local_storage_writes");
        let decoded = WireResponse::decode_checked(&encoded)
            .expect("decode subresource ack with local_storage_writes");
        assert_eq!(decoded, response);
    }
}
