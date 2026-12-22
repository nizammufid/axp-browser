//! `SocketPairAdapter` multiplexing `EngineAdapter` calls over framed Unix IPC.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use axp_browser_ipc::{
    FramedReader, FramedTransport, FramedWriter, HostToRenderer, IpcError,
    MAX_LOCAL_STORAGE_WRITES, MAX_SUBRESOURCE_CHUNK_BYTES, RendererToHost, WireNodeRef,
    WireObservation, WireRequest, WireResponse,
};
use axp_browser_net::{CookieJar, NetworkClient, PartitionedStorage};
use tokio::sync::{Mutex, oneshot};

use super::net_bridge::{
    OriginTuple, build_default_network_client, build_loopback_network_client,
    build_network_client_with_options, build_subresource_headers, check_same_origin_post,
    execute_host_post, fetch_document_html, fetch_page_subresources_with_limit, parse_origin,
    require_network_client, should_fetch_url,
};
use super::wire_codec::{
    check_subresource_ack, dispatch_command, expect_navigated, map_ipc, unexpected_or_error,
};
use crate::adapter::{
    ActRequest, ActionResult, CaptureResult, EngineAdapter, NavigatedState, SettledState,
    WatermarkState,
};
use crate::cache::ObservationCache;
use crate::error::HostError;
use crate::validity::NodeValidityTable;

#[derive(Debug, Default)]
struct PendingState {
    closed: Option<String>,
    waiters: HashMap<u64, oneshot::Sender<Result<RendererToHost, HostError>>>,
}

struct PendingGuard {
    pending: Arc<Mutex<PendingState>>,
    request_id: u64,
    armed: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut pending) = self.pending.try_lock() {
            pending.waiters.remove(&self.request_id);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pending = Arc::clone(&self.pending);
            let request_id = self.request_id;
            handle.spawn(async move {
                pending.lock().await.waiters.remove(&request_id);
            });
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct FrameMeta {
    tab_id: u64,
    origin_id: u64,
    pub(super) document_epoch: u64,
    url: String,
    origin: Option<OriginTuple>,
}

#[derive(Debug, Default)]
pub(super) struct AdapterState {
    pub(super) frames: HashMap<u64, FrameMeta>,
    pub(super) clocks: super::observe::FrameClocks,
    validity: NodeValidityTable,
    pub(super) cache: ObservationCache,
}

pub(super) const LOCAL_STORAGE_KEY: &str = "__axp_local_storage_v1";

/// Host-side `EngineAdapter` backed by a connected `FramedTransport` `socketpair`.
pub struct SocketPairAdapter {
    next_request_id: AtomicU64,
    pub(super) next_stream_id: AtomicU64,
    pub(super) subresource_errors: AtomicU64,
    pub(super) storage_errors: AtomicU64,
    last_http_status: AtomicU16,
    pub(super) bench_mode: AtomicBool,
    writer: Arc<Mutex<FramedWriter>>,
    pending: Arc<Mutex<PendingState>>,
    pub(super) state: Arc<Mutex<AdapterState>>,
    pub(super) net_client: Result<NetworkClient, String>,
    pub(super) fetch_https: bool,
    pub(super) profile_id: String,
    pub(super) web_storage: Option<Arc<PartitionedStorage>>,
}

impl SocketPairAdapter {
    /// Construct a fail-closed `SocketPairAdapter` with the default `PublicOnly` `NetworkClient`.
    ///
    /// Fetches both `http://` and `https://` document URLs through the strict SSRF-filtered client.
    #[must_use]
    pub fn new(transport: FramedTransport) -> Self {
        Self::build_with_net_client(transport, build_default_network_client(), true)
    }

    /// Construct a `SocketPairAdapter` allowing loopback HTTP for local fixtures and tests.
    ///
    /// Fetches `http://` document URLs through an `AllowLoopback` client and passes `html: None`
    /// for `https://` URLs so synthetic test domains do not trigger DNS lookups.
    #[must_use]
    pub fn for_loopback(transport: FramedTransport) -> Self {
        Self::build_with_net_client(transport, build_loopback_network_client(), false)
    }

    /// Construct a `SocketPairAdapter` with an explicit caller-supplied `NetworkClient`.
    ///
    /// Fetches both `http://` and `https://` document URLs through `net_client`.
    #[must_use]
    pub fn with_network_client(transport: FramedTransport, net_client: NetworkClient) -> Self {
        Self::build_with_net_client(transport, Ok(net_client), true)
    }

    /// Construct a `SocketPairAdapter` sharing a caller-owned `CookieJar`.
    #[must_use]
    pub fn with_cookie_jar(
        transport: FramedTransport,
        allow_loopback: bool,
        cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
    ) -> Self {
        Self::with_cookie_jar_and_options(transport, allow_loopback, cookie_jar, None, false)
    }

    /// Construct a `SocketPairAdapter` sharing a `CookieJar` with explicit proxy and browser-header options.
    #[must_use]
    pub fn with_cookie_jar_and_options(
        transport: FramedTransport,
        allow_loopback: bool,
        cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
        proxy_url: Option<&str>,
        browser_headers: bool,
    ) -> Self {
        let client = build_network_client_with_options(
            allow_loopback,
            proxy_url,
            browser_headers,
            cookie_jar,
        );
        Self::build_with_net_client(transport, client, true)
    }

    /// Set the ephemeral profile ID used for cookie partitioning when no persistent
    /// `CookieJar` profile is attached.
    #[must_use]
    pub fn with_profile_id(mut self, profile_id: impl Into<String>) -> Self {
        self.profile_id = profile_id.into();
        self
    }

    /// Attach a persistent [`PartitionedStorage`] store for per-origin `localStorage`.
    #[must_use]
    pub fn with_web_storage(mut self, storage: Arc<PartitionedStorage>) -> Self {
        self.web_storage = Some(storage);
        self
    }

    fn build_with_net_client(
        transport: FramedTransport,
        net_client: Result<NetworkClient, String>,
        fetch_https: bool,
    ) -> Self {
        let (reader, writer) = transport.into_split();
        let pending: Arc<Mutex<PendingState>> = Arc::new(Mutex::new(PendingState::default()));
        let pending_bg = Arc::clone(&pending);
        tokio::spawn(async move {
            run_mux_reader(reader, pending_bg).await;
        });
        Self {
            next_request_id: AtomicU64::new(1),
            next_stream_id: AtomicU64::new(1),
            subresource_errors: AtomicU64::new(0),
            storage_errors: AtomicU64::new(0),
            last_http_status: AtomicU16::new(0),
            bench_mode: AtomicBool::new(false),
            writer: Arc::new(Mutex::new(writer)),
            pending,
            state: Arc::new(Mutex::new(AdapterState::default())),
            net_client,
            fetch_https,
            profile_id: "default".to_owned(),
            web_storage: None,
        }
    }

    /// Perform the host handshake and return a fail-closed `PublicOnly` `SocketPairAdapter`.
    pub async fn connect(
        mut transport: FramedTransport,
        build_id: &str,
    ) -> Result<Self, HostError> {
        transport.handshake_host(build_id).await.map_err(map_ipc)?;
        Ok(Self::new(transport))
    }

    /// Perform the host handshake and return a loopback-enabled `SocketPairAdapter` for tests.
    pub async fn connect_loopback(
        mut transport: FramedTransport,
        build_id: &str,
    ) -> Result<Self, HostError> {
        transport.handshake_host(build_id).await.map_err(map_ipc)?;
        Ok(Self::for_loopback(transport))
    }

    /// Perform the host handshake and return a `SocketPairAdapter` sharing `cookie_jar`.
    pub async fn connect_with_cookie_jar(
        mut transport: FramedTransport,
        build_id: &str,
        allow_loopback: bool,
        cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
    ) -> Result<Self, HostError> {
        transport.handshake_host(build_id).await.map_err(map_ipc)?;
        Ok(Self::with_cookie_jar(transport, allow_loopback, cookie_jar))
    }

    /// Perform the host handshake and return a `SocketPairAdapter` sharing `cookie_jar`
    /// with explicit proxy and browser-header options.
    pub async fn connect_with_cookie_jar_and_options(
        mut transport: FramedTransport,
        build_id: &str,
        allow_loopback: bool,
        cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
        proxy_url: Option<&str>,
        browser_headers: bool,
    ) -> Result<Self, HostError> {
        transport.handshake_host(build_id).await.map_err(map_ipc)?;
        Ok(Self::with_cookie_jar_and_options(
            transport,
            allow_loopback,
            cookie_jar,
            proxy_url,
            browser_headers,
        ))
    }

    /// Wrap an already-handshaked Unix stream in non-blocking mode and start the mux reader.
    #[cfg(unix)]
    pub fn from_stream(stream: std::os::unix::net::UnixStream) -> Result<Self, HostError> {
        stream
            .set_nonblocking(true)
            .map_err(|err| HostError::Ipc(err.to_string()))?;
        let tokio_stream = tokio::net::UnixStream::from_std(stream)
            .map_err(|err| HostError::Ipc(err.to_string()))?;
        Ok(Self::new(FramedTransport::new(tokio_stream)))
    }

    /// Register expected frame identity metadata before observing a pre-existing frame.
    pub async fn register_frame(
        &self,
        tab_id: u64,
        frame_id: u64,
        origin_id: u64,
        document_epoch: u64,
    ) {
        let mut state = self.state.lock().await;
        state.frames.insert(
            frame_id,
            FrameMeta {
                tab_id,
                origin_id,
                document_epoch,
                url: String::new(),
                origin: None,
            },
        );
    }

    /// Return the number of live entries stored in the host `NodeValidityTable` for `frame_id`.
    pub async fn validity_len(&self, frame_id: u64) -> usize {
        self.state.lock().await.validity.frame_len(frame_id)
    }

    /// Return the number of subresource fetch or IPC push attempts that failed.
    #[must_use]
    pub fn subresource_error_count(&self) -> u64 {
        self.subresource_errors.load(Ordering::Relaxed)
    }

    /// Return the number of `localStorage` persistence or deserialization errors encountered.
    #[must_use]
    pub fn storage_error_count(&self) -> u64 {
        self.storage_errors.load(Ordering::Relaxed)
    }

    /// Return the HTTP status code of the most recent document fetch, if any.
    #[must_use]
    pub fn last_http_status(&self) -> Option<u16> {
        let status = self.last_http_status.load(Ordering::Relaxed);
        (status != 0).then_some(status)
    }

    /// Push a host-fetched subresource response over the live IPC transport in bounded chunks.
    pub async fn push_subresource(
        &self,
        stream_id: u64,
        url: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<(), HostError> {
        let headers = vec![
            ("x-axp-url".to_owned(), url.to_owned()),
            ("content-type".to_owned(), content_type.to_owned()),
        ];
        let _ = self
            .push_subresource_with_headers(stream_id, 200, headers, bytes)
            .await?;
        Ok(())
    }

    pub(super) async fn frame_url(&self, frame_id: u64) -> Option<String> {
        self.state
            .lock()
            .await
            .frames
            .get(&frame_id)
            .map(|m| m.url.clone())
    }

    pub(super) async fn push_subresource_with_headers(
        &self,
        stream_id: u64,
        status: u16,
        headers: Vec<(String, String)>,
        bytes: &[u8],
    ) -> Result<Vec<(String, Option<String>)>, HostError> {
        let reply = self
            .call(HostToRenderer::SubresourceHeaders {
                stream_id,
                status,
                headers,
                total_len: Some(bytes.len() as u64),
            })
            .await?;
        let (hdr_credits, mut writes) = check_subresource_ack(reply, stream_id)?;
        writes.truncate(MAX_LOCAL_STORAGE_WRITES);

        let mut remaining_credits = hdr_credits;
        let chunks: Vec<&[u8]> = if bytes.is_empty() {
            vec![&[]]
        } else {
            bytes.chunks(MAX_SUBRESOURCE_CHUNK_BYTES).collect()
        };
        let last_idx = chunks.len().saturating_sub(1);
        for (idx, chunk) in chunks.into_iter().enumerate() {
            if remaining_credits == 0 {
                return Err(HostError::Ipc(
                    "renderer granted zero subresource credits".to_owned(),
                ));
            }
            remaining_credits -= 1;
            let seq = u32::try_from(idx)
                .map_err(|_| HostError::InvalidParams("subresource chunk index overflow".into()))?;
            let reply = self
                .call(HostToRenderer::SubresourceChunk {
                    stream_id,
                    seq,
                    bytes: chunk.to_vec(),
                    eof: idx == last_idx,
                })
                .await?;
            let (chunk_credits, ack) = check_subresource_ack(reply, stream_id)?;
            remaining_credits = remaining_credits.saturating_add(chunk_credits);
            let cap = MAX_LOCAL_STORAGE_WRITES.saturating_sub(writes.len());
            writes.extend(ack.into_iter().take(cap));
        }
        Ok(writes)
    }

    async fn fetch_html_for_url(&self, url: &str) -> Result<(String, Option<String>), HostError> {
        if !should_fetch_url(url, self.fetch_https) {
            self.last_http_status.store(0, Ordering::Relaxed);
            return Ok((url.to_owned(), None));
        }
        let client = require_network_client(&self.net_client)?;
        let Some(doc) =
            fetch_document_html(client, url, self.fetch_https, &self.profile_id).await?
        else {
            self.last_http_status.store(0, Ordering::Relaxed);
            return Ok((url.to_owned(), None));
        };
        self.last_http_status.store(doc.status, Ordering::Relaxed);
        let final_url = if doc.final_url.is_empty() {
            url.to_owned()
        } else {
            doc.final_url
        };
        Ok((final_url, Some(doc.html)))
    }

    pub(super) async fn call(&self, command: HostToRenderer) -> Result<RendererToHost, HostError> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            if pending.closed.is_some() {
                return Err(HostError::TransportClosed);
            }
            pending.waiters.insert(request_id, tx);
        }
        let mut guard = PendingGuard {
            pending: Arc::clone(&self.pending),
            request_id,
            armed: true,
        };

        let request = WireRequest {
            request_id,
            command,
        };
        if let Err(err) = self.writer.lock().await.send_request(&request).await {
            self.pending.lock().await.waiters.remove(&request_id);
            guard.armed = false;
            return Err(map_ipc(err));
        }
        let result = rx.await;
        guard.armed = false;
        result.map_err(|_| HostError::TransportClosed)?
    }

    async fn cleanup_tab(&self, tab_id: u64) {
        let mut state = self.state.lock().await;
        state.cache.invalidate_tab(tab_id);
        let removed: Vec<u64> = state
            .frames
            .iter()
            .filter_map(|(&fid, meta)| (meta.tab_id == tab_id).then_some(fid))
            .collect();
        for fid in removed {
            state.frames.remove(&fid);
            state.validity.remove_frame(fid);
        }
    }

    async fn record_frame_nav(&self, nav: &NavigatedState) {
        let mut state = self.state.lock().await;
        state.frames.insert(
            nav.frame_id,
            FrameMeta {
                tab_id: nav.tab_id,
                origin_id: nav.origin_id,
                document_epoch: nav.document_epoch,
                url: nav.url.clone(),
                origin: parse_origin(&nav.url),
            },
        );
        state.cache.invalidate_frame(nav.frame_id);
    }

    async fn validate_and_cache_observation(
        &self,
        frame_id: u64,
        observation: WireObservation,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        if let WireObservation::Patch(ref patch) = observation {
            let mut state = self.state.lock().await;
            let meta = state
                .frames
                .get(&frame_id)
                .ok_or(HostError::UnknownFrame(frame_id))?;
            let (origin_id, document_epoch, tab_id) =
                (meta.origin_id, meta.document_epoch, meta.tab_id);
            state
                .validity
                .apply_and_check_patch(frame_id, origin_id, document_epoch, patch)?;
            if patch.is_snapshot {
                state
                    .cache
                    .insert_with_max_nodes(tab_id, patch.clone(), max_nodes);
            }
        }
        Ok(observation)
    }

    async fn check_post_same_origin(&self, frame_id: u64, url: &str) -> Result<String, HostError> {
        let state = self.state.lock().await;
        let origin = state.frames.get(&frame_id).and_then(|m| m.origin.as_ref());
        check_same_origin_post(frame_id, origin, url)
    }

    async fn finish_navigation(&self, reply: RendererToHost) -> Result<NavigatedState, HostError> {
        let navigated = expect_navigated(reply)?;
        let nav = navigated.state;
        let mut subresources = navigated.subresources;
        self.record_frame_nav(&nav).await;
        self.persist_local_storage_writes(&nav.url, navigated.local_storage_writes);
        if subresources.is_empty() {
            return Ok(nav);
        }
        let scripts = super::bench::clamp_hints(&mut subresources, self.max_subresource_hints());
        if let Ok(client) = &self.net_client {
            let max_bytes = self.max_subresource_bytes();
            let (fetched, fetch_failures) = fetch_page_subresources_with_limit(
                client,
                &nav.url,
                subresources,
                self.fetch_https,
                &self.profile_id,
                max_bytes,
            )
            .await;
            self.subresource_errors
                .fetch_add(fetch_failures, Ordering::Relaxed);
            for item in fetched {
                let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
                let headers = build_subresource_headers(&item, nav.frame_id);
                match self
                    .push_subresource_with_headers(stream_id, item.status, headers, &item.body)
                    .await
                {
                    Ok(writes) => self.persist_local_storage_writes(&nav.url, writes),
                    Err(_) => {
                        self.subresource_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        self.finish_page_scripts(nav, scripts).await
    }
}

impl EngineAdapter for SocketPairAdapter {
    async fn open_url(&self, tab_id: u64, url: &str) -> Result<NavigatedState, HostError> {
        let (effective_url, html) = self.fetch_html_for_url(url).await?;
        let local_storage_seed = self.load_local_storage_seed(&effective_url);
        let reply = self
            .call(HostToRenderer::OpenUrl {
                tab_id,
                url: effective_url,
                html,
                local_storage_seed,
            })
            .await?;
        self.finish_navigation(reply).await
    }

    async fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> Result<NavigatedState, HostError> {
        let (effective_url, html) = self.fetch_html_for_url(url).await?;
        let local_storage_seed = self.load_local_storage_seed(&effective_url);
        let reply = self
            .call(HostToRenderer::Navigate {
                tab_id,
                frame_id,
                url: effective_url,
                html,
                local_storage_seed,
            })
            .await?;
        self.finish_navigation(reply).await
    }

    async fn watermark(&self, frame_id: u64) -> Result<WatermarkState, HostError> {
        match self.call(HostToRenderer::Watermark { frame_id }).await? {
            RendererToHost::Watermark {
                frame_id,
                document_epoch,
                mutation_seq,
                cursor,
            } => Ok(WatermarkState {
                frame_id,
                document_epoch,
                mutation_seq,
                cursor,
            }),
            other => Err(unexpected_or_error(other, "Watermark")),
        }
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        quiet_window_ms: u64,
        max_wait_ms: u64,
    ) -> Result<SettledState, HostError> {
        self.wait_settled_rpc(frame_id, quiet_window_ms, max_wait_ms)
            .await
    }

    async fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        let reply = self
            .call(HostToRenderer::Observe {
                frame_id,
                since_cursor,
                max_nodes,
            })
            .await?;
        match reply {
            RendererToHost::Observation(obs) => {
                self.validate_and_cache_observation(frame_id, obs, max_nodes)
                    .await
            }
            other => Err(unexpected_or_error(other, "Observation")),
        }
    }

    async fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<Vec<WireNodeRef>, HostError> {
        let reply = self
            .call(HostToRenderer::Find {
                frame_id,
                query: query.to_string(),
                limit,
            })
            .await?;
        match reply {
            RendererToHost::FindResult { matches, .. } => Ok(matches),
            other => Err(unexpected_or_error(other, "FindResult")),
        }
    }

    async fn act(&self, request: ActRequest) -> Result<ActionResult, HostError> {
        let reply = self
            .call(HostToRenderer::Act {
                frame_id: request.frame_id,
                origin_id: request.origin_id,
                document_epoch: request.document_epoch,
                control_generation: request.control_generation,
                slot_index: request.slot_index,
                slot_generation: request.slot_generation,
                op: request.op,
            })
            .await?;
        match reply {
            RendererToHost::ActionOutcome {
                applied,
                mutation_seq,
                detail,
                dialogs,
            } => Ok(ActionResult {
                applied,
                mutation_seq,
                detail,
                dialogs,
            }),
            RendererToHost::HttpPostRequest {
                url,
                payload_json,
                mutation_seq,
            } => {
                let initiator_origin = self.check_post_same_origin(request.frame_id, &url).await?;
                let client = require_network_client(&self.net_client)?;
                execute_host_post(
                    client,
                    &url,
                    &payload_json,
                    mutation_seq,
                    Some(initiator_origin),
                    &self.profile_id,
                )
                .await
            }
            other => Err(unexpected_or_error(other, "ActionOutcome")),
        }
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        let reply = self
            .call(HostToRenderer::PushControlGeneration { control_generation })
            .await?;
        match reply {
            RendererToHost::ControlGenAck { control_generation } => Ok(control_generation),
            other => Err(unexpected_or_error(other, "ControlGenAck")),
        }
    }

    async fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<CaptureResult, HostError> {
        let reply = self
            .call(HostToRenderer::Capture {
                frame_id,
                max_width,
                max_height,
            })
            .await?;
        match reply {
            RendererToHost::CaptureFrame {
                width,
                height,
                rgba,
                sensitive_rects,
            } => Ok(CaptureResult {
                width,
                height,
                rgba,
                sensitive_rects,
            }),
            other => Err(unexpected_or_error(other, "CaptureFrame")),
        }
    }

    async fn send_input(
        &self,
        frame_id: u64,
        event: axp_browser_ipc::WireInputEvent,
    ) -> Result<crate::adapter::InputResult, HostError> {
        self.send_input_rpc(frame_id, event).await
    }

    async fn query_devtools(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        self.query_devtools_rpc(frame_id).await
    }

    async fn close(&self, tab_id: u64) -> Result<(), HostError> {
        let reply = match self.call(HostToRenderer::Close { tab_id }).await {
            Ok(reply) => reply,
            Err(HostError::TransportClosed) => {
                self.cleanup_tab(tab_id).await;
                return Err(HostError::TransportClosed);
            }
            Err(err) => return Err(err),
        };
        match reply {
            RendererToHost::Closed { .. } => {
                self.cleanup_tab(tab_id).await;
                Ok(())
            }
            other => Err(unexpected_or_error(other, "Closed")),
        }
    }
}

/// Child-side IPC loop serving `WireRequest` messages via `adapter`.
pub async fn serve_renderer_loop<A: EngineAdapter>(
    mut transport: FramedTransport,
    adapter: A,
) -> Result<(), HostError> {
    loop {
        let request = match transport.recv_request().await {
            Ok(req) => req,
            Err(IpcError::TransportClosed) => return Ok(()),
            Err(err) => return Err(map_ipc(err)),
        };
        let response = WireResponse {
            request_id: request.request_id,
            reply: dispatch_command(&adapter, request.command).await,
        };
        if let Err(err) = transport.send_response(&response).await {
            if matches!(err, IpcError::TransportClosed) {
                return Ok(());
            }
            return Err(map_ipc(err));
        }
    }
}

async fn run_mux_reader(mut reader: FramedReader, pending: Arc<Mutex<PendingState>>) {
    loop {
        match reader.recv_response().await {
            Ok(response) => {
                if let Some(tx) = pending.lock().await.waiters.remove(&response.request_id) {
                    let _ = tx.send(Ok(response.reply));
                }
            }
            Err(err) => {
                let is_closed = matches!(err, IpcError::TransportClosed);
                let err_msg = err.to_string();
                let mut pending = pending.lock().await;
                pending.closed = Some(err_msg.clone());
                for (_, tx) in pending.waiters.drain() {
                    let mapped = if is_closed {
                        HostError::TransportClosed
                    } else {
                        HostError::Ipc(err_msg.clone())
                    };
                    let _ = tx.send(Err(mapped));
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use axp_browser_ipc::{
        FramedTransport, HostToRenderer, MAX_LOCAL_STORAGE_WRITES, MAX_SUBRESOURCE_HINTS,
        RendererToHost, WireResponse, WireSubresourceHint, WireSubresourceKind,
    };
    use axp_browser_net::{CookieJar, PartitionedStorage};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::SocketPairAdapter;
    use crate::adapter::EngineAdapter;

    fn unique_storage_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "axp-host-webstorage-{tag}-{}-{id}.redb",
            std::process::id()
        ))
    }

    async fn spawn_ok_http_server() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, handle)
    }

    async fn run_fake_child(
        mut child: FramedTransport,
        url: String,
        hint_count: usize,
        accept_subresources: bool,
    ) -> usize {
        let mut header_count = 0usize;
        while let Ok(req) = child.recv_request().await {
            let reply = match req.command {
                HostToRenderer::OpenUrl { tab_id, .. } => {
                    let subresources = (0..hint_count)
                        .map(|i| {
                            WireSubresourceHint::get(WireSubresourceKind::Image, format!("/r{i}"))
                        })
                        .collect();
                    RendererToHost::Navigated {
                        tab_id,
                        frame_id: 1,
                        origin_id: 1,
                        document_epoch: 1,
                        url: url.clone(),
                        subresources,
                        local_storage_writes: Vec::new(),
                    }
                }
                HostToRenderer::SubresourceHeaders { stream_id, .. } => {
                    header_count += 1;
                    if accept_subresources {
                        RendererToHost::SubresourceAck {
                            stream_id,
                            credits: 1,
                            local_storage_writes: Vec::new(),
                        }
                    } else {
                        RendererToHost::SubresourceCancel { stream_id }
                    }
                }
                HostToRenderer::SubresourceChunk { stream_id, .. } => {
                    if accept_subresources {
                        RendererToHost::SubresourceAck {
                            stream_id,
                            credits: 1,
                            local_storage_writes: Vec::new(),
                        }
                    } else {
                        RendererToHost::SubresourceCancel { stream_id }
                    }
                }
                _ => RendererToHost::Error {
                    code: 4,
                    message: "unexpected command".to_owned(),
                },
            };
            let resp = WireResponse {
                request_id: req.request_id,
                reply,
            };
            if child.send_response(&resp).await.is_err() {
                break;
            }
        }
        header_count
    }

    #[tokio::test]
    async fn finish_navigation_clamps_subresource_hints_to_max() {
        let (addr, server) = spawn_ok_http_server().await;
        let url = format!("http://{addr}/");
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport);
        let child_task = tokio::spawn(run_fake_child(
            child_transport,
            url.clone(),
            MAX_SUBRESOURCE_HINTS + 10,
            true,
        ));

        let nav = adapter.open_url(1, &url).await.expect("open_url succeeds");
        assert_eq!(nav.frame_id, 1);
        assert_eq!(adapter.subresource_error_count(), 0);

        drop(adapter);
        let pushed_streams = child_task.await.expect("child task joins");
        server.abort();
        assert_eq!(pushed_streams, MAX_SUBRESOURCE_HINTS);
    }

    #[tokio::test]
    async fn finish_navigation_counts_subresource_push_errors() {
        let (addr, server) = spawn_ok_http_server().await;
        let url = format!("http://{addr}/");
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport);
        let child_task = tokio::spawn(run_fake_child(child_transport, url.clone(), 2, false));

        let _ = adapter.open_url(1, &url).await.expect("open_url succeeds");
        assert_eq!(adapter.subresource_error_count(), 2);

        drop(adapter);
        let pushed_streams = child_task.await.expect("child task joins");
        server.abort();
        assert_eq!(pushed_streams, 2);
    }

    #[tokio::test]
    async fn finish_navigation_counts_http_subresource_fetch_failures() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = match path {
                        "/" | "/r0" => {
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        }
                        "/r1" => {
                            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nmissing"
                        }
                        _ => {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom"
                        }
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let url = format!("http://{addr}/");
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport);
        let child_task = tokio::spawn(run_fake_child(child_transport, url.clone(), 3, true));

        let _ = adapter.open_url(1, &url).await.expect("open_url succeeds");
        assert_eq!(adapter.subresource_error_count(), 2);

        drop(adapter);
        let pushed_streams = child_task.await.expect("child task joins");
        server.abort();
        assert_eq!(pushed_streams, 1);
    }

    #[tokio::test]
    async fn with_profile_id_uses_custom_profile_in_cookie_context() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let cookie = if path == "/" {
                        "sid=custom; Path=/"
                    } else {
                        "asset=yes; Path=/"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nSet-Cookie: {cookie}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let jar = Arc::new(Mutex::new(CookieJar::new()));
        let url = format!("http://{addr}/");
        let origin = format!("http://{addr}");
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::with_cookie_jar(host_transport, true, Arc::clone(&jar))
            .with_profile_id("tenant-alpha");
        let child_task = tokio::spawn(run_fake_child(child_transport, url.clone(), 1, true));

        let _ = adapter.open_url(1, &url).await.expect("open_url succeeds");
        assert_eq!(adapter.subresource_error_count(), 0);

        drop(adapter);
        let pushed_streams = child_task.await.expect("child task joins");
        server.abort();
        assert_eq!(pushed_streams, 1);

        let guard = jar.lock().expect("lock cookie jar");
        let custom_names: Vec<&str> = guard
            .cookies_for("tenant-alpha", &origin, &origin)
            .into_iter()
            .map(|c| c.name.as_str())
            .collect();
        assert!(custom_names.contains(&"sid"));
        assert!(custom_names.contains(&"asset"));
        assert!(guard.cookies_for("default", &origin, &origin).is_empty());
    }

    async fn run_storage_fake_child(
        mut child: FramedTransport,
        mut scripted_writes: std::collections::VecDeque<Vec<(String, Option<String>)>>,
    ) -> Vec<Vec<(String, String)>> {
        let mut received_seeds = Vec::new();
        while let Ok(req) = child.recv_request().await {
            let reply = match req.command {
                HostToRenderer::OpenUrl {
                    tab_id,
                    url,
                    local_storage_seed,
                    ..
                } => {
                    received_seeds.push(local_storage_seed);
                    RendererToHost::Navigated {
                        tab_id,
                        frame_id: 1,
                        origin_id: 1,
                        document_epoch: 1,
                        url,
                        subresources: Vec::new(),
                        local_storage_writes: scripted_writes.pop_front().unwrap_or_default(),
                    }
                }
                HostToRenderer::Navigate {
                    tab_id,
                    frame_id,
                    url,
                    local_storage_seed,
                    ..
                } => {
                    received_seeds.push(local_storage_seed);
                    RendererToHost::Navigated {
                        tab_id,
                        frame_id,
                        origin_id: 1,
                        document_epoch: 2,
                        url,
                        subresources: Vec::new(),
                        local_storage_writes: scripted_writes.pop_front().unwrap_or_default(),
                    }
                }
                _ => RendererToHost::Error {
                    code: 4,
                    message: "unexpected command".to_owned(),
                },
            };
            let resp = WireResponse {
                request_id: req.request_id,
                reply,
            };
            if child.send_response(&resp).await.is_err() {
                break;
            }
        }
        received_seeds
    }

    #[tokio::test]
    async fn local_storage_seed_loads_and_writes_persist_across_restarts() {
        let db_path = unique_storage_path("persist");
        let _ = std::fs::remove_file(&db_path);

        {
            let storage = Arc::new(PartitionedStorage::open(&db_path).expect("open storage"));
            let (host_transport, child_transport) =
                FramedTransport::pair().expect("transport pair");
            let adapter = SocketPairAdapter::for_loopback(host_transport)
                .with_profile_id("prof-a")
                .with_web_storage(storage);
            let writes = std::collections::VecDeque::from([
                vec![
                    ("theme".to_owned(), Some("dark".to_owned())),
                    ("token".to_owned(), Some("abc".to_owned())),
                ],
                vec![
                    ("theme".to_owned(), Some("light".to_owned())),
                    ("token".to_owned(), None),
                ],
            ]);
            let child_task = tokio::spawn(run_storage_fake_child(child_transport, writes));

            let nav = adapter
                .open_url(1, "https://App.Example.Test:443/home")
                .await
                .expect("open_url succeeds");
            let _ = adapter
                .navigate(1, nav.frame_id, "https://app.example.test/settings")
                .await
                .expect("navigate succeeds");

            drop(adapter);
            let seeds = child_task.await.expect("child task joins");
            assert_eq!(seeds.len(), 2);
            assert!(seeds[0].is_empty());
            assert_eq!(
                seeds[1],
                vec![
                    ("theme".to_owned(), "dark".to_owned()),
                    ("token".to_owned(), "abc".to_owned()),
                ]
            );
        }

        let reopened = Arc::new(PartitionedStorage::open(&db_path).expect("reopen storage"));
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport)
            .with_profile_id("prof-a")
            .with_web_storage(Arc::clone(&reopened));
        let child_task = tokio::spawn(run_storage_fake_child(
            child_transport,
            std::collections::VecDeque::new(),
        ));

        let _ = adapter
            .open_url(1, "https://app.example.test/dashboard")
            .await
            .expect("open_url after restart");
        let _ = adapter
            .open_url(2, "https://other.example.test/")
            .await
            .expect("open_url other origin");
        drop(adapter);
        let seeds = child_task.await.expect("child task joins");
        assert_eq!(seeds.len(), 2);
        assert_eq!(seeds[0], vec![("theme".to_owned(), "light".to_owned())]);
        assert!(seeds[1].is_empty());

        let (host_b, child_b) = FramedTransport::pair().expect("transport pair");
        let adapter_b = SocketPairAdapter::for_loopback(host_b)
            .with_profile_id("prof-b")
            .with_web_storage(reopened);
        let child_b_task = tokio::spawn(run_storage_fake_child(
            child_b,
            std::collections::VecDeque::new(),
        ));
        let _ = adapter_b
            .open_url(1, "https://app.example.test/dashboard")
            .await
            .expect("open_url other profile");
        drop(adapter_b);
        let seeds_b = child_b_task.await.expect("child b joins");
        assert_eq!(seeds_b, vec![Vec::<(String, String)>::new()]);

        let _ = std::fs::remove_file(&db_path);
    }

    #[tokio::test]
    async fn local_storage_writes_are_clamped_to_max_limit() {
        let db_path = unique_storage_path("clamp");
        let _ = std::fs::remove_file(&db_path);

        let storage = Arc::new(PartitionedStorage::open(&db_path).expect("open storage"));
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport).with_web_storage(storage);
        let overflow_writes: Vec<(String, Option<String>)> = (0..(MAX_LOCAL_STORAGE_WRITES + 16))
            .map(|i| (format!("k{i:04}"), Some(format!("v{i}"))))
            .collect();
        let child_task = tokio::spawn(run_storage_fake_child(
            child_transport,
            std::collections::VecDeque::from([overflow_writes]),
        ));

        let _ = adapter
            .open_url(1, "https://clamp.example.test/write")
            .await
            .expect("open_url write");
        let _ = adapter
            .open_url(2, "https://clamp.example.test/read")
            .await
            .expect("open_url read");
        drop(adapter);

        let seeds = child_task.await.expect("child task joins");
        assert_eq!(seeds.len(), 2);
        assert!(seeds[0].is_empty());
        assert_eq!(seeds[1].len(), MAX_LOCAL_STORAGE_WRITES);
        assert_eq!(seeds[1][0], ("k0000".to_owned(), "v0".to_owned()));
        assert_eq!(
            seeds[1][MAX_LOCAL_STORAGE_WRITES - 1],
            (
                format!("k{:04}", MAX_LOCAL_STORAGE_WRITES - 1),
                format!("v{}", MAX_LOCAL_STORAGE_WRITES - 1)
            )
        );

        let _ = std::fs::remove_file(&db_path);
    }

    #[tokio::test]
    async fn storage_error_count_increments_on_corrupt_local_storage_json() {
        let db_path = unique_storage_path("corrupt-json");
        let _ = std::fs::remove_file(&db_path);

        let storage = Arc::new(PartitionedStorage::open(&db_path).expect("open storage"));
        storage
            .set(
                "default",
                "https://corrupt.example.test",
                super::LOCAL_STORAGE_KEY,
                b"{not valid json",
            )
            .expect("seed corrupt json");

        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter =
            SocketPairAdapter::for_loopback(host_transport).with_web_storage(Arc::clone(&storage));
        assert_eq!(adapter.storage_error_count(), 0);

        let child_task = tokio::spawn(run_storage_fake_child(
            child_transport,
            std::collections::VecDeque::from([vec![(
                "recovered".to_owned(),
                Some("yes".to_owned()),
            )]]),
        ));

        let _ = adapter
            .open_url(1, "https://corrupt.example.test/page")
            .await
            .expect("open_url with corrupt seed");
        assert_eq!(adapter.storage_error_count(), 2);

        let raw_after_nav = storage
            .get(
                "default",
                "https://corrupt.example.test",
                super::LOCAL_STORAGE_KEY,
            )
            .expect("read raw storage");
        assert_eq!(
            raw_after_nav.as_deref(),
            Some(b"{not valid json".as_slice())
        );

        adapter.persist_local_storage_writes(
            "https://corrupt.example.test/page",
            vec![("extra".to_owned(), Some("value".to_owned()))],
        );
        assert_eq!(adapter.storage_error_count(), 3);
        let raw_after_write = storage
            .get(
                "default",
                "https://corrupt.example.test",
                super::LOCAL_STORAGE_KEY,
            )
            .expect("read raw storage after persist");
        assert_eq!(
            raw_after_write.as_deref(),
            Some(b"{not valid json".as_slice())
        );

        let _ = adapter
            .open_url(2, "https://corrupt.example.test/next")
            .await
            .expect("open_url still succeeds with empty seed");
        assert_eq!(adapter.storage_error_count(), 4);

        drop(adapter);
        let seeds = child_task.await.expect("child task joins");
        assert_eq!(seeds.len(), 2);
        assert!(seeds[0].is_empty());
        assert!(seeds[1].is_empty());

        let _ = std::fs::remove_file(&db_path);
    }

    #[tokio::test]
    async fn push_subresource_enforces_renderer_credit_flow_control() {
        let (host_transport, mut child_transport) =
            FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport);
        let child_task = tokio::spawn(async move {
            while let Ok(req) = child_transport.recv_request().await {
                let reply = match req.command {
                    HostToRenderer::SubresourceHeaders { stream_id, .. } => {
                        RendererToHost::SubresourceAck {
                            stream_id,
                            credits: 0,
                            local_storage_writes: Vec::new(),
                        }
                    }
                    _ => RendererToHost::Error {
                        code: 4,
                        message: "unexpected command".to_owned(),
                    },
                };
                if child_transport
                    .send_response(&WireResponse {
                        request_id: req.request_id,
                        reply,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let err = adapter
            .push_subresource(1, "/asset.bin", "application/octet-stream", b"abc")
            .await
            .expect_err("zero credits must fail");
        assert!(matches!(
            err,
            crate::error::HostError::Ipc(ref msg)
                if msg == "renderer granted zero subresource credits"
        ));

        drop(adapter);
        let _ = child_task.await;
    }

    #[tokio::test]
    async fn subresource_ack_local_storage_writes_persist_to_web_storage() {
        let (addr, server) = spawn_ok_http_server().await;
        let url = format!("http://{addr}/");
        let db_path = unique_storage_path("subresource-ack");
        let _ = std::fs::remove_file(&db_path);

        let storage = Arc::new(PartitionedStorage::open(&db_path).expect("open storage"));
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter = SocketPairAdapter::for_loopback(host_transport).with_web_storage(storage);

        let child_task = tokio::spawn(async move {
            let mut child = child_transport;
            let mut received_seeds = Vec::new();
            let mut nav_count = 0usize;
            while let Ok(req) = child.recv_request().await {
                let reply = match req.command {
                    HostToRenderer::OpenUrl {
                        tab_id,
                        url,
                        local_storage_seed,
                        ..
                    } => {
                        received_seeds.push(local_storage_seed);
                        nav_count += 1;
                        let (subresources, local_storage_writes) = if nav_count == 1 {
                            (
                                vec![WireSubresourceHint::get(
                                    WireSubresourceKind::Fetch,
                                    "/api/data",
                                )],
                                vec![("initial".to_owned(), Some("1".to_owned()))],
                            )
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        RendererToHost::Navigated {
                            tab_id,
                            frame_id: 1,
                            origin_id: 1,
                            document_epoch: nav_count as u64,
                            url,
                            subresources,
                            local_storage_writes,
                        }
                    }
                    HostToRenderer::SubresourceHeaders { stream_id, .. } => {
                        RendererToHost::SubresourceAck {
                            stream_id,
                            credits: 1,
                            local_storage_writes: Vec::new(),
                        }
                    }
                    HostToRenderer::SubresourceChunk { stream_id, eof, .. } => {
                        let local_storage_writes = if eof {
                            vec![
                                ("from_fetch".to_owned(), Some("ok".to_owned())),
                                ("initial".to_owned(), Some("2".to_owned())),
                            ]
                        } else {
                            Vec::new()
                        };
                        RendererToHost::SubresourceAck {
                            stream_id,
                            credits: 1,
                            local_storage_writes,
                        }
                    }
                    _ => RendererToHost::Error {
                        code: 4,
                        message: "unexpected command".to_owned(),
                    },
                };
                let resp = WireResponse {
                    request_id: req.request_id,
                    reply,
                };
                if child.send_response(&resp).await.is_err() {
                    break;
                }
            }
            received_seeds
        });

        let _ = adapter.open_url(1, &url).await.expect("first open_url");
        let _ = adapter.open_url(2, &url).await.expect("second open_url");
        assert_eq!(adapter.subresource_error_count(), 0);
        assert_eq!(adapter.storage_error_count(), 0);

        drop(adapter);
        let seeds = child_task.await.expect("child task joins");
        server.abort();
        let _ = std::fs::remove_file(&db_path);

        assert_eq!(seeds.len(), 2);
        assert!(seeds[0].is_empty());
        assert_eq!(
            seeds[1],
            vec![
                ("from_fetch".to_owned(), "ok".to_owned()),
                ("initial".to_owned(), "2".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn allow_loopback_with_cookie_jar_keeps_https_enabled_and_records_status() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind challenge listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let body = "<!DOCTYPE html><html><title>Just a moment...</title></html>";
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let jar = Arc::new(Mutex::new(CookieJar::new()));
        let (host_transport, child_transport) = FramedTransport::pair().expect("transport pair");
        let adapter =
            SocketPairAdapter::with_cookie_jar_and_options(host_transport, true, jar, None, false);
        assert!(
            adapter.fetch_https,
            "allow_loopback must not disable https://"
        );
        assert_eq!(adapter.last_http_status(), None);

        let url = format!("http://{addr}/challenge");
        let child_task = tokio::spawn(run_fake_child(child_transport, url.clone(), 0, true));
        let _ = adapter
            .open_url(1, &url)
            .await
            .expect("403 HTML passthrough");
        assert_eq!(adapter.last_http_status(), Some(403));

        drop(adapter);
        let _ = child_task.await;
        server.abort();
    }
}
