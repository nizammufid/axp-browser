//! `CoreRenderer` frame management, script evaluation, observation, and capture.

use std::collections::HashMap;

use axp_browser_ipc::{RendererToHost, WireCredentialsMode, WireObservation};

use crate::css::StyleMap;
use crate::dom::SlabDom;
use crate::error::CoreEngineError;
#[cfg(target_os = "linux")]
use crate::fonts::canonical_generic_orlo_family;
use crate::fonts::resolve_bundled_orlo_font;
use crate::images::DecodedImageCache;
use crate::js::{JsFetchResponse, JsRunOutcome, RafMode};
use crate::layout::LayoutTree;
use crate::project::{collect_sensitive_wire_rects, find_wire_refs_with_layout};
use crate::raster::{PaintContext, render_rgba_with_font_resolver};
use crate::subresource::SubresourceBuffer;

use super::bench::collect_ordered_scripts;
use super::frame_state::{
    FrameState, ImeTraceEvent, append_pending_fetch_hints, apply_script_to_frame,
    build_document_state, collect_pending_fetch_keys, diff_local_storage,
    discover_subresource_hints, merge_local_storage_seed, normalized_origin,
    primary_document_font_style, record_ime_cancel, seed_seen_subresources,
};
use super::navigation::{NavigationCommit, commit_navigation_frame, resolve_navigation_html};

/// Core HTML5/DOM renderer serving host commands over `FramedTransport`.
pub struct CoreRenderer {
    pub(super) frames: HashMap<u64, FrameState>,
    next_frame_id: u64,
    next_origin_id: u64,
    pub(super) last_active_frame_id: Option<u64>,
    pub(super) live_control_generation: u64,
    pub(super) subresources: SubresourceBuffer,
    font_bytes: Option<Vec<u8>>,
    #[cfg(target_os = "linux")]
    font_slab: Option<axp_browser_ipc::SharedFontSlab>,
    pub(super) image_cache: DecodedImageCache,
    pub(super) fetch_cache: HashMap<(String, String, String, String), JsFetchResponse>,
    pub(super) local_storage_by_origin: HashMap<String, HashMap<String, String>>,
    pub(super) bench_mode: bool,
    pub(super) allow_jit: bool,
}

impl Default for CoreRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreRenderer {
    /// Create a new socket-free `CoreRenderer`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            frames: HashMap::new(),
            next_frame_id: 0,
            next_origin_id: 0,
            last_active_frame_id: None,
            live_control_generation: 0,
            subresources: SubresourceBuffer::default(),
            font_bytes: None,
            #[cfg(target_os = "linux")]
            font_slab: None,
            image_cache: DecodedImageCache::default(),
            fetch_cache: HashMap::new(),
            local_storage_by_origin: HashMap::new(),
            bench_mode: false,
            allow_jit: true,
        }
    }

    /// Register a pre-fetched HTTP `GET` response for in-page `fetch(url)` calls.
    pub fn register_fetch_response(
        &mut self,
        url: impl Into<String>,
        status: u16,
        headers: Vec<(String, String)>,
        body: impl Into<String>,
    ) {
        self.register_fetch_response_for_method("GET", url, status, headers, body);
    }

    /// Register a pre-fetched HTTP response for in-page `fetch(url, { method })` calls.
    pub fn register_fetch_response_for_method(
        &mut self,
        method: impl Into<String>,
        url: impl Into<String>,
        status: u16,
        headers: Vec<(String, String)>,
        body: impl Into<String>,
    ) {
        let method = method.into().to_ascii_uppercase();
        let url = url.into();
        let body_bytes = body.into().into_bytes();
        self.fetch_cache.insert(
            (
                method,
                url.clone(),
                String::new(),
                WireCredentialsMode::SameOrigin.as_header_str().to_owned(),
            ),
            JsFetchResponse {
                status,
                url,
                headers,
                body_bytes,
                timed_out: false,
            },
        );
    }

    /// Attach raw TrueType/OpenType font bytes used by software rasterization during capture.
    pub fn set_font_bytes(&mut self, bytes: Vec<u8>) {
        self.font_bytes = Some(bytes);
    }

    /// Attach a sealed Linux [`axp_browser_ipc::SharedFontSlab`] used during capture.
    #[cfg(target_os = "linux")]
    pub fn set_font_slab(&mut self, slab: axp_browser_ipc::SharedFontSlab) {
        self.font_slab = Some(slab);
    }

    /// Enable or disable JIT compilation and `WebAssembly` for all realms created by this renderer.
    pub fn set_allow_jit(&mut self, allow_jit: bool) {
        self.allow_jit = allow_jit;
        for frame in self.frames.values_mut() {
            frame.allow_jit = allow_jit;
        }
    }

    /// Resolve active font bytes for an optional CSS font family list, weight, and italic style.
    ///
    /// On Linux, splits comma-separated `family` candidates (mapping generic CSS keywords such as
    /// `sans-serif`/`system-ui`/`ui-sans-serif`/`serif` to `"Orlo Sans"` and
    /// `monospace`/`ui-monospace` to `"Orlo Mono"`) and returns the first match in the attached
    /// `SharedFontSlab`. When `family` is `None`, queries `"Orlo Sans"` for `(weight, italic)` in
    /// the slab before falling back to slot `0`, explicit `font_bytes`, or the bundled Orlo font
    /// face matching `family`, `weight`, and `italic`.
    #[must_use]
    pub fn active_font_for_style(
        &self,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Option<&[u8]> {
        #[cfg(target_os = "linux")]
        if let Some(slab) = self.font_slab.as_ref() {
            if let Some(family_list) = family {
                if let Some(bytes) = find_font_in_slab(slab, family_list, weight, italic) {
                    return Some(bytes);
                }
            } else {
                let normalized_weight = if weight >= 600 { 700 } else { 400 };
                if let Some(bytes) = slab
                    .find_font("Orlo Sans", weight, italic)
                    .or_else(|| slab.find_font("Orlo Sans", normalized_weight, italic))
                {
                    return Some(bytes);
                }
            }
            if let Some(bytes) = slab.font_bytes(0) {
                return Some(bytes);
            }
        }
        self.font_bytes
            .as_deref()
            .or_else(|| Some(resolve_bundled_orlo_font(family, weight, italic)))
    }

    /// Resolve active font bytes for an optional CSS font family.
    ///
    /// Delegates to [`Self::active_font_for_style`] with normal weight (`400`) and
    /// non-italic style (`false`).
    #[must_use]
    pub fn active_font_for_family(&self, family: Option<&str>) -> Option<&[u8]> {
        self.active_font_for_style(family, 400, false)
    }

    /// Return a reference to the renderer's decoded image cache.
    #[must_use]
    pub fn image_cache(&self) -> &DecodedImageCache {
        &self.image_cache
    }

    /// Return the current live control generation enforced by the renderer.
    #[must_use]
    pub fn live_control_generation(&self) -> u64 {
        self.live_control_generation
    }

    /// Return the number of currently active frames retained by the renderer.
    #[must_use]
    pub fn active_frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Return a reference to the active `SlabDom` for `frame_id`.
    #[must_use]
    pub fn dom(&self, frame_id: u64) -> Option<&SlabDom> {
        self.frames.get(&frame_id).map(|f| &f.dom)
    }

    /// Return a reference to the computed `StyleMap` for `frame_id`.
    #[must_use]
    pub fn styles(&self, frame_id: u64) -> Option<&StyleMap> {
        self.frames.get(&frame_id).map(|f| &f.styles)
    }

    /// Return a reference to the computed `LayoutTree` for `frame_id`.
    #[must_use]
    pub fn layout(&self, frame_id: u64) -> Option<&LayoutTree> {
        self.frames.get(&frame_id).map(|f| &f.layout)
    }

    /// Return recorded IME trace events for `frame_id`.
    #[must_use]
    pub fn ime_events(&self, frame_id: u64) -> Option<&[ImeTraceEvent]> {
        self.frames.get(&frame_id).map(|f| f.ime_events.as_slice())
    }

    /// Return whether the most recent IME composition on `frame_id` was cancelled.
    #[must_use]
    pub fn ime_cancelled(&self, frame_id: u64) -> Option<bool> {
        self.frames.get(&frame_id).map(|f| f.ime_cancelled)
    }

    /// Record a cancelled IME composition on `frame_id`.
    pub fn cancel_ime(&mut self, frame_id: u64) -> Result<(), CoreEngineError> {
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        record_ime_cancel(frame);
        Ok(())
    }

    /// Return the most recent inline script error recorded during navigation for `frame_id`.
    #[must_use]
    pub fn last_script_error(&self, frame_id: u64) -> Option<&str> {
        self.frames
            .get(&frame_id)
            .and_then(|f| f.last_script_error.as_deref())
    }

    /// Evaluate a JavaScript snippet against `frame_id` and refresh styles and layout on mutation.
    pub fn eval_script(
        &mut self,
        frame_id: u64,
        source: &str,
    ) -> Result<JsRunOutcome, CoreEngineError> {
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let origin = normalized_origin(&frame.url);
        let local_storage = self.local_storage_by_origin.entry(origin).or_default();
        apply_script_to_frame(frame, source, &self.fetch_cache, local_storage)
    }

    /// Execute content scripts inside a fresh isolated JS world sharing `frame_id`'s DOM.
    ///
    /// Page JS globals remain invisible to content scripts, and content-script globals
    /// remain invisible to page JS. Styles and layout refresh automatically on DOM mutation.
    pub fn run_isolated_content_scripts(
        &mut self,
        frame_id: u64,
        scripts: &[String],
    ) -> Result<crate::js::IsolatedWorldOutcome, CoreEngineError> {
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        super::frame_state::apply_isolated_scripts_to_frame(frame, scripts)
    }

    pub(super) fn open_url(
        &mut self,
        tab_id: u64,
        url: &str,
        html: Option<&str>,
        local_storage_seed: Vec<(String, String)>,
    ) -> Result<RendererToHost, CoreEngineError> {
        let mut session_storage = HashMap::new();
        let prep = self.prepare_navigation(
            url,
            html,
            1,
            local_storage_seed,
            &mut session_storage,
            HashMap::new(),
        )?;
        self.next_frame_id = self.next_frame_id.saturating_add(1);
        self.next_origin_id = self.next_origin_id.saturating_add(1);
        let frame_id = self.next_frame_id;
        let origin_id = self.next_origin_id;
        let frame = FrameState {
            tab_id,
            frame_id,
            origin_id,
            document_epoch: 1,
            url: url.to_owned(),
            mutation_seq: 1,
            cursor: 1,
            dom: prep.built.dom,
            styles: prep.built.styles,
            layout: prep.built.layout,
            viewport: prep.built.viewport,
            ime_events: Vec::new(),
            ime_seq: 0,
            ime_cancelled: false,
            focused_slot: None,
            hovered_slot: None,
            pointer_down_slot: None,
            video_frames: HashMap::new(),
            canvas_frames: prep.built.canvas_frames,
            last_script_error: prep.built.last_script_error,
            console_logs: prep.built.console_logs,
            layout_us: prep.built.layout_us,
            paint_us: 0,
            script_us: prep.built.script_us,
            last_frame_bytes: 0,
            pending_fetch_urls: prep.pending_fetch_urls,
            module_sources: HashMap::new(),
            pending_script_urls: prep.manifest.external_urls,
            pending_script_order: prep.pending_script_order,
            script_sources: HashMap::new(),
            import_map: prep.manifest.import_map,
            lifecycle_dispatched: !prep.manifest.has_external,
            seen_subresource_urls: prep.seen_subresource_urls,
            pending_tick_subresources: Vec::new(),
            child_frames: HashMap::new(),
            pending_iframes: HashMap::new(),
            initial_html: prep.initial_html,
            replay_local_storage: prep.replay_local_storage,
            replay_session_storage: prep.replay_session_storage,
            session_storage,
            js_raf_mode: RafMode::default(),
            js_farbling_seed: None,
            js_epoch: 1,
            js_actor: prep.built.js_actor,
            allow_jit: self.allow_jit,
            pending_dialogs: Vec::new(),
            cosmetic_selectors: Vec::new(),
        };
        self.frames.insert(frame_id, frame);
        self.last_active_frame_id = Some(frame_id);
        Ok(RendererToHost::Navigated {
            tab_id,
            frame_id,
            origin_id,
            document_epoch: 1,
            url: url.to_owned(),
            subresources: prep.subresources,
            local_storage_writes: prep.local_storage_writes,
        })
    }

    pub(super) fn navigate(
        &mut self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
        html: Option<&str>,
        local_storage_seed: Vec<(String, String)>,
    ) -> Result<RendererToHost, CoreEngineError> {
        let (old_origin, next_epoch) = {
            let f = self
                .frames
                .get(&frame_id)
                .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
            (
                normalized_origin(&f.url),
                f.document_epoch.saturating_add(1),
            )
        };
        let same_origin = old_origin != "null" && old_origin == normalized_origin(url);
        let mut session_storage = if same_origin {
            self.frames
                .get_mut(&frame_id)
                .map(|f| std::mem::take(&mut f.session_storage))
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        let before_session_storage = session_storage.clone();
        let prep = self.prepare_navigation(
            url,
            html,
            next_epoch,
            local_storage_seed,
            &mut session_storage,
            before_session_storage,
        )?;
        self.next_origin_id = self.next_origin_id.saturating_add(1);
        let origin_id = self.next_origin_id;
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        commit_navigation_frame(
            frame,
            NavigationCommit {
                tab_id,
                origin_id,
                url,
                built: prep.built,
                pending_fetch_urls: prep.pending_fetch_urls,
                pending_script_urls: prep.manifest.external_urls,
                pending_script_order: prep.pending_script_order,
                import_map: prep.manifest.import_map,
                lifecycle_dispatched: !prep.manifest.has_external,
                seen_subresource_urls: prep.seen_subresource_urls,
                initial_html: prep.initial_html,
                replay_local_storage: prep.replay_local_storage,
                replay_session_storage: prep.replay_session_storage,
                session_storage,
            },
        );
        let (doc_epoch, frame_url) = (frame.document_epoch, frame.url.clone());
        self.last_active_frame_id = Some(frame_id);
        Ok(RendererToHost::Navigated {
            tab_id,
            frame_id,
            origin_id,
            document_epoch: doc_epoch,
            url: frame_url,
            subresources: prep.subresources,
            local_storage_writes: prep.local_storage_writes,
        })
    }

    fn prepare_navigation(
        &mut self,
        url: &str,
        html: Option<&str>,
        epoch: u64,
        local_storage_seed: Vec<(String, String)>,
        session_storage: &mut HashMap<String, String>,
        before_session_storage: HashMap<String, String>,
    ) -> Result<PreparedNavigation, CoreEngineError> {
        let raw_html = html.ok_or_else(|| CoreEngineError::InvalidUrl {
            url: url.to_owned(),
            reason: "renderer requires pre-fetched HTML from host".to_owned(),
        })?;
        let html = resolve_navigation_html(url, raw_html)?;
        let html = html.as_ref();
        self.subresources.clear();
        self.image_cache.evict_all();
        self.fetch_cache.clear();
        let limits = self.active_js_limits();
        let max_hints = self.max_subresource_hints();
        let local_storage = self
            .local_storage_by_origin
            .entry(normalized_origin(url))
            .or_default();
        merge_local_storage_seed(local_storage, local_storage_seed);
        let before_local_storage = local_storage.clone();
        let parsed_dom = crate::dom::parse_html_chunked(html);
        let manifest = collect_ordered_scripts(&parsed_dom, url);
        let defer_scripts = manifest.has_external;
        let built = build_document_state(
            url,
            parsed_dom,
            epoch,
            limits,
            defer_scripts,
            local_storage,
            session_storage,
        );
        let pending_script_order = filter_pending_script_order(manifest.entries, defer_scripts);
        let local_storage_writes = diff_local_storage(&before_local_storage, local_storage);
        let mut subresources = discover_subresource_hints(&built.dom, max_hints);
        append_pending_fetch_hints(&mut subresources, &built.pending_fetches, max_hints);
        let seen_subresource_urls = seed_seen_subresources(url, &subresources);
        let pending_fetch_urls = collect_pending_fetch_keys(&subresources);
        let has_pending = !pending_fetch_urls.is_empty();
        Ok(PreparedNavigation {
            built,
            manifest: PreparedScriptManifest {
                external_urls: manifest.external_urls,
                import_map: manifest.import_map,
                has_external: manifest.has_external,
            },
            pending_script_order,
            subresources,
            local_storage_writes,
            seen_subresource_urls,
            pending_fetch_urls,
            initial_html: has_pending.then(|| html.to_owned()),
            replay_local_storage: has_pending.then_some(before_local_storage),
            replay_session_storage: has_pending.then_some(before_session_storage),
        })
    }

    pub(super) fn watermark(&self, frame_id: u64) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        Ok(RendererToHost::Watermark {
            frame_id: frame.frame_id,
            document_epoch: frame.document_epoch,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
        })
    }

    pub(super) fn wait_settled(
        &self,
        frame_id: u64,
        _quiet_window_ms: u64,
        _max_wait_ms: u64,
    ) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        Ok(RendererToHost::Settled {
            frame_id: frame.frame_id,
            document_epoch: frame.document_epoch,
            mutation_seq: frame.mutation_seq,
            cursor: frame.cursor,
            settled: frame.pending_fetch_urls.is_empty(),
        })
    }

    pub(super) fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        if since_cursor == Some(frame.cursor) {
            return Ok(RendererToHost::Observation(WireObservation::Unchanged {
                frame_id: frame.frame_id,
                cursor: frame.cursor,
                mutation_seq: frame.mutation_seq,
            }));
        }
        let patch = crate::project::project_snapshot_with_layout_and_focus(
            &frame.dom,
            &frame.layout,
            &frame.styles,
            frame.frame_id,
            frame.origin_id,
            frame.document_epoch,
            frame.cursor,
            frame.mutation_seq,
            max_nodes,
            frame.focused_slot.map(|(idx, _)| idx),
        );
        Ok(RendererToHost::Observation(WireObservation::Patch(patch)))
    }

    pub(super) fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let matches = find_wire_refs_with_layout(
            &frame.dom,
            &frame.styles,
            frame.frame_id,
            frame.origin_id,
            frame.document_epoch,
            query,
            limit,
        );
        Ok(RendererToHost::FindResult { frame_id, matches })
    }

    pub(super) fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let doc_font_style = primary_document_font_style(&frame.dom);
        let paint_ctx = PaintContext {
            font_bytes: self.active_font_for_style(
                doc_font_style.family.as_deref(),
                doc_font_style.weight,
                doc_font_style.italic,
            ),
            images: Some(&self.image_cache),
            video_frames: Some(&frame.video_frames),
            canvas_frames: Some(&frame.canvas_frames),
        };
        let raster = render_rgba_with_font_resolver(
            &frame.dom,
            &frame.layout,
            &frame.styles,
            &paint_ctx,
            |fam, weight, italic| {
                self.active_font_for_style(fam.or(doc_font_style.family.as_deref()), weight, italic)
            },
            max_width,
            max_height,
        )?;
        let (w, h) = (raster.width, raster.height);
        let sensitive_rects =
            collect_sensitive_wire_rects(&frame.dom, &frame.layout, &frame.styles, w, h);
        Ok(RendererToHost::CaptureFrame {
            width: w,
            height: h,
            rgba: raster.rgba,
            sensitive_rects,
        })
    }

    pub(super) fn handle_subresource_chunk(
        &mut self,
        stream_id: u64,
        seq: u32,
        bytes: Vec<u8>,
        eof: bool,
    ) -> RendererToHost {
        let mut reply = self.subresources.append_chunk(stream_id, seq, bytes, eof);
        if eof && let Some(completed) = self.subresources.take_completed(stream_id) {
            let writes = self.ingest_completed_subresource(completed);
            if let RendererToHost::SubresourceAck {
                ref mut local_storage_writes,
                ..
            } = reply
            {
                *local_storage_writes = writes;
            }
        }
        reply
    }
}

struct PreparedScriptManifest {
    external_urls: std::collections::HashSet<String>,
    import_map: crate::js::ImportMap,
    has_external: bool,
}

struct PreparedNavigation {
    built: super::frame_state::BuiltDocumentState,
    manifest: PreparedScriptManifest,
    pending_script_order: Vec<super::bench::PendingScriptEntry>,
    subresources: Vec<axp_browser_ipc::WireSubresourceHint>,
    local_storage_writes: Vec<(String, Option<String>)>,
    seen_subresource_urls: std::collections::HashSet<String>,
    pending_fetch_urls: std::collections::HashSet<(String, String, String, String)>,
    initial_html: Option<String>,
    replay_local_storage: Option<HashMap<String, String>>,
    replay_session_storage: Option<HashMap<String, String>>,
}

fn filter_pending_script_order(
    entries: Vec<super::bench::PendingScriptEntry>,
    defer_scripts: bool,
) -> Vec<super::bench::PendingScriptEntry> {
    if defer_scripts {
        return entries;
    }
    entries
        .into_iter()
        .filter(|e| {
            matches!(
                e,
                super::bench::PendingScriptEntry::ExternalClassic { .. }
                    | super::bench::PendingScriptEntry::ExternalDefer { .. }
                    | super::bench::PendingScriptEntry::ExternalModule { .. }
            )
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn find_font_in_slab<'a>(
    slab: &'a axp_browser_ipc::SharedFontSlab,
    family_list: &str,
    weight: u16,
    italic: bool,
) -> Option<&'a [u8]> {
    let normalized_weight = if weight >= 600 { 700 } else { 400 };
    for raw_candidate in family_list.split(',') {
        let trimmed = raw_candidate.trim();
        let candidate = trimmed
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| {
                trimmed
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
            })
            .unwrap_or(trimmed)
            .trim();
        if candidate.is_empty() {
            continue;
        }
        if let Some(bytes) = slab.find_font(candidate, weight, italic) {
            return Some(bytes);
        }
        if let Some(mapped) = canonical_generic_orlo_family(candidate)
            && let Some(bytes) = slab
                .find_font(mapped, weight, italic)
                .or_else(|| slab.find_font(mapped, normalized_weight, italic))
                .or_else(|| {
                    italic
                        .then(|| slab.find_font(mapped, normalized_weight, false))
                        .flatten()
                })
        {
            return Some(bytes);
        }
    }
    None
}

#[cfg(test)]
fn primary_document_font_family(dom: &SlabDom) -> Option<String> {
    primary_document_font_style(dom).family
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_font_for_family_falls_back_to_bundled_orlo_and_font_bytes() {
        let mut renderer = CoreRenderer::new();
        assert_eq!(
            renderer.active_font_for_family(None),
            Some(resolve_bundled_orlo_font(None, 400, false))
        );
        assert_eq!(
            renderer.active_font_for_family(Some("monospace")),
            Some(resolve_bundled_orlo_font(Some("monospace"), 400, false))
        );
        assert_eq!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 700, true),
            Some(resolve_bundled_orlo_font(Some("DejaVu Sans"), 700, true))
        );

        renderer.set_font_bytes(b"RAW-FONT".to_vec());
        assert_eq!(
            renderer.active_font_for_family(None),
            Some(b"RAW-FONT".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_family(Some("DejaVu Sans")),
            Some(b"RAW-FONT".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 700, true),
            Some(b"RAW-FONT".as_slice())
        );
    }

    #[test]
    fn primary_document_font_family_extracts_from_inline_and_stylesheet() {
        use crate::dom::parse_html_chunked;

        let inline_dom = parse_html_chunked(
            r#"<!doctype html><html><body style="color: black; font-family: 'Liberation Sans', sans-serif !important;">hi</body></html>"#,
        );
        assert_eq!(
            primary_document_font_family(&inline_dom).as_deref(),
            Some("Liberation Sans")
        );

        let style_dom = parse_html_chunked(
            r#"<!doctype html><html><head><style>body { font-family: "DejaVu Sans", sans-serif; }</style></head><body>hi</body></html>"#,
        );
        assert_eq!(
            primary_document_font_family(&style_dom).as_deref(),
            Some("DejaVu Sans")
        );

        let html_dom = parse_html_chunked(
            r#"<!doctype html><html style="font-family: Noto Sans;"><body>hi</body></html>"#,
        );
        assert_eq!(
            primary_document_font_family(&html_dom).as_deref(),
            Some("Noto Sans")
        );

        let plain_dom = parse_html_chunked("<!doctype html><html><body>hi</body></html>");
        assert_eq!(primary_document_font_family(&plain_dom), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_font_for_family_matches_slab_family_and_falls_back_to_slot_zero() {
        use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder};

        let mut builder = SharedFontSlabBuilder::new();
        builder
            .add_font("DejaVu Sans", 400, false, b"DEJAVU-BYTES")
            .expect("add DejaVu Sans");
        builder
            .add_font("DejaVu Sans", 700, false, b"DEJAVU-BOLD-BYTES")
            .expect("add DejaVu Sans bold");
        builder
            .add_font("DejaVu Sans", 400, true, b"DEJAVU-ITALIC-BYTES")
            .expect("add DejaVu Sans italic");
        builder
            .add_font("Liberation Sans", 400, false, b"LIBERATION-BYTES")
            .expect("add Liberation Sans");
        let fd = builder.seal_to_memfd().expect("seal font slab");
        let slab = SharedFontSlab::from_fd(fd).expect("map font slab");

        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(slab);

        assert_eq!(
            renderer.active_font_for_family(Some("Liberation Sans")),
            Some(b"LIBERATION-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_family(Some("liberation sans")),
            Some(b"LIBERATION-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 700, false),
            Some(b"DEJAVU-BOLD-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 400, true),
            Some(b"DEJAVU-ITALIC-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 900, true),
            Some(b"DEJAVU-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_family(Some("Missing Family")),
            Some(b"DEJAVU-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_family(None),
            Some(b"DEJAVU-BYTES".as_slice())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_resolves_requested_font_family_from_shared_font_slab() {
        use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder};

        let system_font = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").ok();
        let mut builder = SharedFontSlabBuilder::new();
        builder
            .add_font("Fallback Invalid", 400, false, b"NOT-A-VALID-TTF")
            .expect("add invalid slot 0");
        builder
            .add_font(
                "DejaVu Sans",
                400,
                false,
                system_font.as_deref().unwrap_or(b"PLACEHOLDER-TTF"),
            )
            .expect("add DejaVu Sans slot 1");
        let fd = builder.seal_to_memfd().expect("seal font slab");
        let slab = SharedFontSlab::from_fd(fd).expect("map font slab");

        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(slab);

        let matched_html = r#"<!doctype html><html><head><style>
            #heading { position: absolute; left: 20px; top: 20px; width: 200px; height: 60px; font-size: 32px; color: rgb(0, 0, 0); }
        </style></head><body style="font-family: 'DejaVu Sans', sans-serif;">
            <div id="heading">HELLO</div>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id: matched_id,
            ..
        } = renderer
            .open_url(
                1,
                "https://example.test/matched",
                Some(matched_html),
                Vec::new(),
            )
            .expect("open matched doc")
        else {
            panic!("expected Navigated");
        };

        let RendererToHost::CaptureFrame {
            width,
            height,
            rgba: matched_rgba,
            ..
        } = renderer
            .capture(matched_id, 640, 360)
            .expect("capture matched doc")
        else {
            panic!("expected CaptureFrame");
        };
        assert_eq!((width, height), (640, 360));
        assert_eq!(matched_rgba.len(), (640 * 360 * 4) as usize);

        let fallback_html = r#"<!doctype html><html><head><style>
            #heading { position: absolute; left: 20px; top: 20px; width: 200px; height: 60px; font-size: 32px; color: rgb(0, 0, 0); }
        </style></head><body style="font-family: 'Unknown Family';">
            <div id="heading">HELLO</div>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id: fallback_id,
            ..
        } = renderer
            .open_url(
                2,
                "https://example.test/fallback",
                Some(fallback_html),
                Vec::new(),
            )
            .expect("open fallback doc")
        else {
            panic!("expected Navigated");
        };

        let RendererToHost::CaptureFrame {
            rgba: fallback_rgba,
            ..
        } = renderer
            .capture(fallback_id, 640, 360)
            .expect("capture fallback doc")
        else {
            panic!("expected CaptureFrame");
        };

        if system_font.is_some() {
            let count_dark = |rgba: &[u8]| -> usize {
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0] < 200 && px[1] < 200 && px[2] < 200)
                    .count()
            };
            assert!(
                count_dark(&matched_rgba) > 0,
                "expected glyph pixels when capture resolves requested DejaVu Sans from slot 1"
            );
            assert_eq!(
                count_dark(&fallback_rgba),
                0,
                "expected no glyph pixels when capture falls back to invalid slot 0"
            );
        }
    }

    #[test]
    fn open_url_discovers_subresource_hints_and_skips_empty_or_data_urls() {
        use axp_browser_ipc::{MAX_SUBRESOURCE_HINTS, WireSubresourceHint, WireSubresourceKind};

        let mut renderer = CoreRenderer::new();
        let plain_html = "<!doctype html><html><body><p>Plain page</p></body></html>";
        let RendererToHost::Navigated { subresources, .. } = renderer
            .open_url(
                1,
                "https://example.test/plain",
                Some(plain_html),
                Vec::new(),
            )
            .expect("open plain doc")
        else {
            panic!("expected Navigated");
        };
        assert!(subresources.is_empty());

        let rich_html = r#"<!doctype html><html><head>
            <link rel="stylesheet" href=" /styles/main.css ">
            <link rel="stylesheet" href="/styles/main.css">
            <link rel="icon" href="/favicon.ico">
            <link rel="alternate stylesheet" href="/styles/alt.css">
            <script src="/app.js"></script>
            <script src="   "></script>
            <script src="data:text/javascript,console.log(1)"></script>
            <script>window.__inline = 1;</script>
        </head><body>
            <img src="/img/hero.png">
            <img src="/img/hero.png">
            <img src="DATA:image/png;base64,AAAA">
            <img src="">
        </body></html>"#;
        let RendererToHost::Navigated { subresources, .. } = renderer
            .open_url(2, "https://example.test/rich", Some(rich_html), Vec::new())
            .expect("open rich doc")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(
            subresources,
            vec![
                WireSubresourceHint::get(
                    WireSubresourceKind::Stylesheet,
                    "/styles/main.css".to_owned(),
                ),
                WireSubresourceHint::get(
                    WireSubresourceKind::Stylesheet,
                    "/styles/alt.css".to_owned(),
                ),
                WireSubresourceHint::get(WireSubresourceKind::Script, "/app.js".to_owned()),
                WireSubresourceHint::get(WireSubresourceKind::Image, "/img/hero.png".to_owned()),
            ]
        );

        let mut many_imgs = String::from("<!doctype html><html><body>");
        for idx in 0..(MAX_SUBRESOURCE_HINTS + 10) {
            many_imgs.push_str(&format!(r#"<img src="/img/{idx}.png">"#));
        }
        many_imgs.push_str("</body></html>");
        let RendererToHost::Navigated { subresources, .. } = renderer
            .open_url(3, "https://example.test/many", Some(&many_imgs), Vec::new())
            .expect("open capped doc")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(subresources.len(), MAX_SUBRESOURCE_HINTS);
    }

    #[test]
    fn navigate_clears_image_cache() {
        use std::io::Cursor;

        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(
                1,
                "https://example.test/a",
                Some("<html><body>a</body></html>"),
                Vec::new(),
            )
            .expect("open initial doc")
        else {
            panic!("expected Navigated");
        };

        let mut png_bytes = Vec::new();
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .expect("encode 1x1 png");

        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 1,
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "image/png".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/logo.png".to_owned(),
                ),
            ],
            total_len: Some(png_bytes.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 1,
            seq: 0,
            bytes: png_bytes,
            eof: true,
        });
        assert_eq!(renderer.image_cache().len(), 1);

        let _ = renderer
            .navigate(
                1,
                frame_id,
                "https://example.test/b",
                Some("<html><body>b</body></html>"),
                Vec::new(),
            )
            .expect("navigate to b");
        assert!(renderer.image_cache().is_empty());
    }

    #[test]
    fn ingest_completed_subresource_applies_external_css_and_js() {
        use axp_browser_ipc::HostToRenderer;

        use crate::css::Display;

        let mut renderer = CoreRenderer::new();
        let html =
            r#"<!doctype html><html><head></head><body><div id="box">before</div></body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/app", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };

        let box_slot = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("box"))
            .expect("box slot")
            .slot_index;
        assert_ne!(
            renderer
                .styles(frame_id)
                .expect("styles")
                .get(&box_slot)
                .map(|s| s.display),
            Some(Display::None)
        );

        let css_bytes = b"#box { display: none; }".to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 10,
            status: 200,
            headers: vec![(
                "content-type".to_owned(),
                "text/css; charset=utf-8".to_owned(),
            )],
            total_len: Some(css_bytes.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 10,
            seq: 0,
            bytes: css_bytes,
            eof: true,
        });

        assert_eq!(
            renderer
                .styles(frame_id)
                .expect("styles after css")
                .get(&box_slot)
                .map(|s| s.display),
            Some(Display::None)
        );
        let RendererToHost::Watermark {
            mutation_seq: seq_after_css,
            cursor: cursor_after_css,
            ..
        } = renderer.watermark(frame_id).expect("watermark after css")
        else {
            panic!("expected Watermark");
        };
        assert_eq!(seq_after_css, 2);
        assert_eq!(cursor_after_css, 2);

        let js_bytes = b"document.getElementById('box').textContent = 'after-js';".to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 11,
            status: 200,
            headers: vec![(
                "content-type".to_owned(),
                "application/javascript".to_owned(),
            )],
            total_len: Some(js_bytes.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 11,
            seq: 0,
            bytes: js_bytes,
            eof: true,
        });

        assert_eq!(
            renderer
                .dom(frame_id)
                .expect("dom after js")
                .text_content(box_slot),
            "after-js"
        );
        let RendererToHost::Watermark {
            mutation_seq: seq_after_js,
            cursor: cursor_after_js,
            ..
        } = renderer.watermark(frame_id).expect("watermark after js")
        else {
            panic!("expected Watermark");
        };
        assert_eq!(seq_after_js, 3);
        assert_eq!(cursor_after_js, 3);
    }

    #[test]
    fn primary_document_font_style_extracts_weight_and_italic() {
        use crate::dom::parse_html_chunked;

        let dom = parse_html_chunked(
            r#"<!doctype html><html><head><style>
                :root { font-family: 'DejaVu Sans', sans-serif; font-weight: 600; }
                body { font-style: oblique 12deg; }
            </style></head><body style="font-weight: bold !important;">hi</body></html>"#,
        );
        let style = primary_document_font_style(&dom);
        assert_eq!(style.family.as_deref(), Some("DejaVu Sans"));
        assert_eq!(style.weight, 700);
        assert!(style.italic);

        let override_dom = parse_html_chunked(
            r#"<!doctype html><html><head><style>
                body { font-weight: bold; font-style: italic; }
            </style></head><body style="font-weight: 500; font-style: normal;">hi</body></html>"#,
        );
        let overridden = primary_document_font_style(&override_dom);
        assert_eq!(overridden.weight, 500);
        assert!(!overridden.italic);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_uses_active_font_for_style_for_bold_and_italic() {
        use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder};

        let system_font = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").ok();
        let mut builder = SharedFontSlabBuilder::new();
        builder
            .add_font("DejaVu Sans", 400, false, b"NOT-A-VALID-TTF")
            .expect("add invalid regular slot 0");
        builder
            .add_font(
                "DejaVu Sans",
                700,
                true,
                system_font.as_deref().unwrap_or(b"PLACEHOLDER-TTF"),
            )
            .expect("add bold italic slot 1");
        let fd = builder.seal_to_memfd().expect("seal font slab");
        let slab = SharedFontSlab::from_fd(fd).expect("map font slab");

        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(slab);

        let styled_html = r#"<!doctype html><html><head><style>
            body { font-family: 'DejaVu Sans', sans-serif; font-weight: bold; font-style: italic; }
            #heading { position: absolute; left: 20px; top: 20px; width: 200px; height: 60px; font-size: 32px; color: rgb(0, 0, 0); }
        </style></head><body><div id="heading">BOLD</div></body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(
                1,
                "https://example.test/bold-italic",
                Some(styled_html),
                Vec::new(),
            )
            .expect("open bold italic doc")
        else {
            panic!("expected Navigated");
        };

        let RendererToHost::CaptureFrame {
            width,
            height,
            rgba,
            ..
        } = renderer
            .capture(frame_id, 640, 360)
            .expect("capture bold italic doc")
        else {
            panic!("expected CaptureFrame");
        };
        assert_eq!((width, height), (640, 360));
        if system_font.is_some() {
            let dark_pixels = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] < 200 && px[1] < 200 && px[2] < 200)
                .count();
            assert!(
                dark_pixels > 0,
                "expected glyph pixels when capture resolves bold italic font from slot 1"
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn build_two_weight_slab(regular: &[u8], bold: &[u8]) -> axp_browser_ipc::SharedFontSlab {
        use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder};

        let mut builder = SharedFontSlabBuilder::new();
        builder
            .add_font("DejaVu Sans", 400, false, regular)
            .expect("add regular slot 0");
        builder
            .add_font("DejaVu Sans", 700, false, bold)
            .expect("add bold slot 1");
        SharedFontSlab::from_fd(builder.seal_to_memfd().expect("seal slab")).expect("map slab")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn capture_resolves_per_element_font_slots_from_shared_font_slab() {
        let regular_font = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").ok();
        let bold_font = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf").ok();
        let html = r#"<!doctype html><html><head><style>
            #regular { position: absolute; left: 20px; top: 20px; width: 300px; height: 80px; font-size: 36px; color: rgb(0, 0, 0); }
            #bold { position: absolute; left: 20px; top: 400px; width: 300px; height: 80px; font-size: 36px; color: rgb(0, 0, 0); }
        </style></head><body style="font-family: 'DejaVu Sans', sans-serif;">
            <div id="regular">HELLO</div>
            <div id="bold" style="font-weight: bold">HELLO</div>
        </body></html>"#;

        let bold_bytes = bold_font
            .as_deref()
            .or(regular_font.as_deref())
            .unwrap_or(b"BOLD-PLACEHOLDER-TTF");
        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(build_two_weight_slab(b"NOT-A-VALID-TTF", bold_bytes));
        assert_ne!(
            renderer.active_font_for_style(Some("DejaVu Sans"), 400, false),
            renderer.active_font_for_style(Some("DejaVu Sans"), 700, false)
        );

        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(
                1,
                "https://example.test/per-elem-font",
                Some(html),
                Vec::new(),
            )
            .expect("open per-elem doc")
        else {
            panic!("expected Navigated");
        };
        let RendererToHost::CaptureFrame {
            width,
            height,
            rgba,
            ..
        } = renderer
            .capture(frame_id, 640, 360)
            .expect("capture per-elem doc")
        else {
            panic!("expected CaptureFrame");
        };
        assert_eq!((width, height), (640, 360));

        let count_dark = |slice: &[u8]| -> usize {
            slice
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] < 200 && px[1] < 200 && px[2] < 200)
                .count()
        };
        let split_byte = (180 * 640 * 4) as usize;
        if bold_font.is_some() || regular_font.is_some() {
            assert_eq!(
                count_dark(&rgba[..split_byte]),
                0,
                "expected regular element to hit invalid slot 0"
            );
            assert!(
                count_dark(&rgba[split_byte..]) > 0,
                "expected bold element to resolve valid bold slot 1"
            );
        }

        if let (Some(reg_ttf), Some(bold_ttf)) = (regular_font.as_deref(), bold_font.as_deref()) {
            renderer.set_font_slab(build_two_weight_slab(reg_ttf, bold_ttf));
            let RendererToHost::CaptureFrame {
                rgba: both_rgba, ..
            } = renderer
                .capture(frame_id, 640, 360)
                .expect("capture dual font doc")
            else {
                panic!("expected CaptureFrame");
            };
            let top_dark = count_dark(&both_rgba[..split_byte]);
            let bottom_dark = count_dark(&both_rgba[split_byte..]);
            assert!(top_dark > 0, "expected regular element glyph pixels");
            assert!(bottom_dark > 0, "expected bold element glyph pixels");
            assert_ne!(
                top_dark, bottom_dark,
                "expected distinct glyph coverage from regular vs bold font slots"
            );
        }
    }

    #[test]
    fn eval_script_fetch_resolves_registered_response_and_data_url() {
        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body><div id="out">init</div></body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/app", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };

        renderer.register_fetch_response(
            "https://example.test/api/item",
            200,
            vec![("Content-Type".to_owned(), "application/json".to_owned())],
            r#"{"name":"Widget"}"#,
        );

        let outcome = renderer
            .eval_script(
                frame_id,
                r#"
                fetch('/api/item')
                    .then(function(r) {
                        if (!r.ok || r.status !== 200 || r.headers.get('content-type') !== 'application/json') {
                            throw new Error('unexpected response metadata');
                        }
                        return r.json();
                    })
                    .then(function(d) {
                        document.getElementById('out').textContent = d.name;
                    });
                "#,
            )
            .expect("eval fetch registered");
        assert!(outcome.dom_mutated);
        assert!(outcome.pending_fetches.is_empty());

        let out_slot = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("out"))
            .expect("out slot")
            .slot_index;
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(out_slot),
            "Widget"
        );

        let data_outcome = renderer
            .eval_script(
                frame_id,
                r#"
                fetch('data:application/json,{"name":"Inline"}')
                    .then(function(r) { return r.json(); })
                    .then(function(d) {
                        document.getElementById('out').textContent = d.name;
                    });
                "#,
            )
            .expect("eval fetch data url");
        assert!(data_outcome.dom_mutated);
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(out_slot),
            "Inline"
        );
    }

    #[test]
    fn ingest_fetch_subresource_and_navigate_clears_fetch_cache() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body><div id="out">init</div></body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/app", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };
        let out_slot = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("out"))
            .expect("out slot")
            .slot_index;

        let sub_body = br#"{"name":"FromSubresource"}"#.to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 21,
            status: 200,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/api/sub".to_owned(),
                ),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            total_len: Some(sub_body.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 21,
            seq: 0,
            bytes: sub_body,
            eof: true,
        });
        let _ = renderer
            .eval_script(
                frame_id,
                r#"
                fetch('/api/sub')
                    .then(function(r) { return r.json(); })
                    .then(function(d) {
                        document.getElementById('out').textContent = d.name;
                    });
                "#,
            )
            .expect("eval fetch subresource");
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(out_slot),
            "FromSubresource"
        );

        let _ = renderer
            .navigate(
                1,
                frame_id,
                "https://example.test/next",
                Some(html),
                Vec::new(),
            )
            .expect("navigate clears fetch cache");
        let after_nav = renderer
            .eval_script(frame_id, r#"fetch('/api/sub').catch(function() {});"#)
            .expect("eval after navigate");
        assert_eq!(
            after_nav.pending_fetches,
            vec![crate::js::JsPendingFetch {
                url: "https://example.test/api/sub".to_owned(),
                method: "GET".to_owned(),
                headers: Vec::new(),
                body: None,
                credentials: WireCredentialsMode::SameOrigin,
                timeout_ms: None,
            }]
        );
    }

    #[test]
    fn pending_fetches_emit_fetch_hint_and_re_evaluate_dom_on_ingest() {
        use axp_browser_ipc::{HostToRenderer, WireSubresourceHint, WireSubresourceKind};

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="status">loading</div>
            <script>
                fetch('/api/items')
                    .then(function(r) { return r.json(); })
                    .then(function(d) {
                        document.getElementById('status').textContent = d.label;
                    })
                    .catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            subresources,
            ..
        } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc with pending fetch")
        else {
            panic!("expected Navigated");
        };

        assert_eq!(
            subresources,
            vec![WireSubresourceHint {
                kind: WireSubresourceKind::Fetch,
                raw_url: "https://example.test/api/items".to_owned(),
                method: Some("GET".to_owned()),
                headers: Vec::new(),
                body: None,
                credentials: WireCredentialsMode::SameOrigin,
                timeout_ms: None,
            }]
        );
        let status_slot = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("status"))
            .expect("status slot")
            .slot_index;
        assert_eq!(
            renderer
                .dom(frame_id)
                .expect("dom")
                .text_content(status_slot),
            "loading"
        );

        let body = br#"{"label":"loaded"}"#.to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 31,
            status: 200,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/api/items".to_owned(),
                ),
                ("content-type".to_owned(), "application/json".to_owned()),
            ],
            total_len: Some(body.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 31,
            seq: 0,
            bytes: body,
            eof: true,
        });

        let updated_slot = renderer
            .dom(frame_id)
            .expect("dom after fetch ingest")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("status"))
            .expect("updated status slot")
            .slot_index;
        assert_eq!(
            renderer
                .dom(frame_id)
                .expect("dom after fetch ingest")
                .text_content(updated_slot),
            "loaded"
        );
        let RendererToHost::Watermark {
            mutation_seq,
            cursor,
            ..
        } = renderer.watermark(frame_id).expect("watermark after fetch")
        else {
            panic!("expected Watermark");
        };
        assert_eq!(mutation_seq, 2);
        assert_eq!(cursor, 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_font_for_style_matches_comma_separated_fallback_list() {
        use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder};

        let mut builder = SharedFontSlabBuilder::new();
        builder
            .add_font("DejaVu Sans", 400, false, b"DEJAVU-BYTES")
            .expect("add DejaVu Sans");
        builder
            .add_font("Liberation Sans", 400, false, b"LIBERATION-BYTES")
            .expect("add Liberation Sans");
        let fd = builder.seal_to_memfd().expect("seal font slab");
        let slab = SharedFontSlab::from_fd(fd).expect("map font slab");

        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(slab);

        assert_eq!(
            renderer.active_font_for_style(
                Some("Missing Font, 'Liberation Sans', sans-serif"),
                400,
                false,
            ),
            Some(b"LIBERATION-BYTES".as_slice())
        );
        assert_eq!(
            renderer.active_font_for_style(Some("\"Missing One\", 'Missing Two'"), 400, false,),
            Some(b"DEJAVU-BYTES".as_slice())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn active_font_for_style_maps_generic_families_in_bundled_orlo_slab() {
        let slab = crate::fonts::build_bundled_orlo_font_slab().expect("build orlo slab");
        let mut renderer = CoreRenderer::new();
        renderer.set_font_slab(slab);

        assert_eq!(
            renderer.active_font_for_style(Some("sans-serif"), 400, false),
            Some(resolve_bundled_orlo_font(Some("Orlo Sans"), 400, false))
        );
        assert_eq!(
            renderer.active_font_for_style(Some("system-ui"), 700, true),
            Some(resolve_bundled_orlo_font(Some("Orlo Sans"), 700, true))
        );
        assert_eq!(
            renderer.active_font_for_style(Some("monospace"), 400, false),
            Some(resolve_bundled_orlo_font(Some("Orlo Mono"), 400, false))
        );
        assert_eq!(
            renderer.active_font_for_style(Some("ui-monospace"), 700, true),
            Some(resolve_bundled_orlo_font(Some("Orlo Mono"), 700, true))
        );
        assert_eq!(
            renderer.active_font_for_style(None, 700, false),
            Some(resolve_bundled_orlo_font(Some("Orlo Sans"), 700, false))
        );
        assert_ne!(
            renderer.active_font_for_style(None, 700, false),
            Some(resolve_bundled_orlo_font(Some("Orlo Sans"), 400, false))
        );
        assert_eq!(
            renderer.active_font_for_style(None, 400, true),
            Some(resolve_bundled_orlo_font(Some("Orlo Sans"), 400, true))
        );
    }

    #[test]
    fn pending_post_fetch_emits_method_headers_and_body_hint() {
        use axp_browser_ipc::{WireSubresourceHint, WireSubresourceKind};

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <script>
                fetch('/api/submit', {
                    method: 'POST',
                    headers: { 'Content-Type': 'application/json', 'X-Trace': '42' },
                    body: '{"ok":true}'
                }).catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated { subresources, .. } = renderer
            .open_url(1, "https://example.test/form", Some(html), Vec::new())
            .expect("open doc with POST fetch")
        else {
            panic!("expected Navigated");
        };

        assert_eq!(
            subresources,
            vec![WireSubresourceHint {
                kind: WireSubresourceKind::Fetch,
                raw_url: "https://example.test/api/submit".to_owned(),
                method: Some("POST".to_owned()),
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("X-Trace".to_owned(), "42".to_owned()),
                ],
                body: Some(br#"{"ok":true}"#.to_vec()),
                credentials: WireCredentialsMode::SameOrigin,
                timeout_ms: None,
            }]
        );
    }

    #[test]
    fn ingest_non_2xx_fetch_subresource_populates_cache_and_clears_pending() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="status">loading</div>
            <script>
                fetch('/api/missing')
                    .then(function(r) {
                        return r.text().then(function(body) {
                            document.getElementById('status').textContent =
                                String(r.ok) + ':' + String(r.status) + ':' + body;
                        });
                    })
                    .catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc with missing fetch")
        else {
            panic!("expected Navigated");
        };

        let body = b"not found".to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 41,
            status: 404,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/api/missing".to_owned(),
                ),
                ("content-type".to_owned(), "text/plain".to_owned()),
            ],
            total_len: Some(body.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 41,
            seq: 0,
            bytes: body,
            eof: true,
        });

        let status_slot = renderer
            .dom(frame_id)
            .expect("dom after 404 fetch ingest")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("status"))
            .expect("status slot")
            .slot_index;
        assert_eq!(
            renderer
                .dom(frame_id)
                .expect("dom after 404 fetch ingest")
                .text_content(status_slot),
            "false:404:not found"
        );
        let RendererToHost::Watermark {
            mutation_seq,
            cursor,
            ..
        } = renderer.watermark(frame_id).expect("watermark after 404")
        else {
            panic!("expected Watermark");
        };
        assert_eq!(mutation_seq, 2);
        assert_eq!(cursor, 2);
    }

    #[test]
    fn open_url_does_not_fire_delayed_set_timeout_fetch_hints() {
        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body><script>
            setTimeout(function() {
                fetch('/api/delayed', { method: 'POST' }).catch(function() {});
            }, 50);
            setTimeout(function() {
                fetch('/api/immediate', { method: 'POST' }).catch(function() {});
            }, 0);
        </script></body></html>"#;
        let RendererToHost::Navigated { subresources, .. } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open_url")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(subresources.len(), 1);
        assert_eq!(
            subresources[0].raw_url,
            "https://example.test/api/immediate"
        );
        assert_eq!(subresources[0].method.as_deref(), Some("POST"));
    }

    #[test]
    fn fetch_cache_separates_get_and_post_for_same_url() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="get-out">init</div>
            <div id="post-out">init</div>
        </body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/app", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };

        renderer.register_fetch_response(
            "https://example.test/api/resource",
            200,
            Vec::new(),
            "get-body",
        );
        renderer.register_fetch_response_for_method(
            "post",
            "https://example.test/api/resource",
            201,
            Vec::new(),
            "post-body",
        );

        let _ = renderer
            .eval_script(
                frame_id,
                r#"
                fetch('/api/resource')
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('get-out').textContent = t; });
                fetch('/api/resource', { method: 'POST' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('post-out').textContent = t; });
                "#,
            )
            .expect("eval separated GET and POST");

        let dom = renderer.dom(frame_id).expect("dom");
        let get_slot = dom
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("get-out"))
            .expect("get-out slot")
            .slot_index;
        let post_slot = dom
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("post-out"))
            .expect("post-out slot")
            .slot_index;
        assert_eq!(dom.text_content(get_slot), "get-body");
        assert_eq!(dom.text_content(post_slot), "post-body");

        let sub_body = b"updated-post".to_vec();
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 51,
            status: 200,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                ("x-axp-method".to_owned(), "POST".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/api/resource".to_owned(),
                ),
            ],
            total_len: Some(sub_body.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 51,
            seq: 0,
            bytes: sub_body,
            eof: true,
        });

        let _ = renderer
            .eval_script(
                frame_id,
                r#"
                fetch('/api/resource')
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('get-out').textContent = t; });
                fetch('/api/resource', { method: 'POST' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('post-out').textContent = t; });
                "#,
            )
            .expect("eval after POST subresource ingest");
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(get_slot),
            "get-body"
        );
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(post_slot),
            "updated-post"
        );
    }

    #[test]
    fn ingest_status_zero_fetch_subresource_rejects_and_clears_pending() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="status">loading</div>
            <script>
                fetch('/api/offline', { method: 'POST', body: '{}' })
                    .then(function() {
                        document.getElementById('status').textContent = 'unexpected-ok';
                    })
                    .catch(function(e) {
                        document.getElementById('status').textContent = e.name + ':' + e.message;
                    });
            </script>
        </body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc with offline fetch")
        else {
            panic!("expected Navigated");
        };

        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 61,
            status: 0,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                ("x-axp-method".to_owned(), "POST".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://example.test/api/offline".to_owned(),
                ),
                (
                    "x-axp-body-hash".to_owned(),
                    axp_browser_ipc::fnv1a_64_hex(b"{}"),
                ),
            ],
            total_len: Some(0),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 61,
            seq: 0,
            bytes: Vec::new(),
            eof: true,
        });

        let status_slot = renderer
            .dom(frame_id)
            .expect("dom after status 0 fetch ingest")
            .iter_slots()
            .find(|slot| slot.attr("id") == Some("status"))
            .expect("status slot")
            .slot_index;
        assert_eq!(
            renderer
                .dom(frame_id)
                .expect("dom after status 0 fetch ingest")
                .text_content(status_slot),
            "TypeError:fetch network error"
        );
        assert!(
            renderer.frames[&frame_id].pending_fetch_urls.is_empty(),
            "pending_fetch_urls must be cleared after status 0 settlement"
        );
        assert!(
            renderer.fetch_cache.is_empty(),
            "status 0 entries must be evicted from fetch_cache after settlement"
        );
        let RendererToHost::Watermark {
            mutation_seq,
            cursor,
            ..
        } = renderer
            .watermark(frame_id)
            .expect("watermark after status 0")
        else {
            panic!("expected Watermark");
        };
        assert_eq!(mutation_seq, 2);
        assert_eq!(cursor, 2);
    }

    #[test]
    fn ingest_distinct_post_bodies_do_not_collide_in_fetch_cache() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="a">loading</div>
            <div id="b">loading</div>
            <script>
                fetch('/api/echo', { method: 'POST', body: 'alpha' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('a').textContent = t; })
                    .catch(function() {});
                fetch('/api/echo', { method: 'POST', body: 'beta' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('b').textContent = t; })
                    .catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            subresources,
            ..
        } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc with two POST fetches")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(subresources.len(), 2);

        for (stream_id, req_body, resp_body) in [
            (71u64, b"alpha".as_slice(), b"resp-alpha".as_slice()),
            (72u64, b"beta".as_slice(), b"resp-beta".as_slice()),
        ] {
            let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
                stream_id,
                status: 200,
                headers: vec![
                    ("x-axp-kind".to_owned(), "fetch".to_owned()),
                    ("x-axp-method".to_owned(), "POST".to_owned()),
                    (
                        "x-axp-url".to_owned(),
                        "https://example.test/api/echo".to_owned(),
                    ),
                    (
                        "x-axp-body-hash".to_owned(),
                        axp_browser_ipc::fnv1a_64_hex(req_body),
                    ),
                ],
                total_len: Some(resp_body.len() as u64),
            });
            let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
                stream_id,
                seq: 0,
                bytes: resp_body.to_vec(),
                eof: true,
            });
        }

        let dom = renderer.dom(frame_id).expect("dom after echo ingest");
        let a_slot = dom
            .iter_slots()
            .find(|s| s.attr("id") == Some("a"))
            .expect("a slot")
            .slot_index;
        let b_slot = dom
            .iter_slots()
            .find(|s| s.attr("id") == Some("b"))
            .expect("b slot")
            .slot_index;
        assert_eq!(dom.text_content(a_slot), "resp-alpha");
        assert_eq!(dom.text_content(b_slot), "resp-beta");
    }

    #[test]
    fn web_storage_persists_same_origin_and_isolates_cross_origin() {
        let mut renderer = CoreRenderer::new();
        let page1 = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                localStorage.setItem('token', 'abc');
                localStorage.setItem('theme', 'dark');
                sessionStorage.setItem('step', '1');
                document.getElementById('out').textContent =
                    localStorage.length + ':' + localStorage.key(0) + ':' + sessionStorage.getItem('step');
            </script>
        </body></html>"#;
        let RendererToHost::Navigated { frame_id, .. } = renderer
            .open_url(1, "https://app.example.test/one", Some(page1), Vec::new())
            .expect("open page1")
        else {
            panic!("expected Navigated");
        };
        let read_out = |r: &CoreRenderer| {
            let dom = r.dom(frame_id).expect("dom");
            let slot = dom
                .iter_slots()
                .find(|s| s.attr("id") == Some("out"))
                .expect("out slot")
                .slot_index;
            dom.text_content(slot)
        };
        assert_eq!(read_out(&renderer), "2:theme:1");

        let page2 = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                document.getElementById('out').textContent =
                    String(window.localStorage.getItem('token')) + ':' +
                    String(window.sessionStorage.getItem('step'));
            </script>
        </body></html>"#;
        let _ = renderer
            .navigate(
                1,
                frame_id,
                "https://app.example.test/two",
                Some(page2),
                Vec::new(),
            )
            .expect("same-origin navigate");
        assert_eq!(read_out(&renderer), "abc:1");

        let cross_origin = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                document.getElementById('out').textContent =
                    String(localStorage.getItem('token')) + ':' +
                    String(sessionStorage.getItem('step')) + ':' +
                    localStorage.length;
                localStorage.setItem('token', 'other');
            </script>
        </body></html>"#;
        let _ = renderer
            .navigate(
                1,
                frame_id,
                "https://other.example.test/",
                Some(cross_origin),
                Vec::new(),
            )
            .expect("cross-origin navigate");
        assert_eq!(read_out(&renderer), "null:null:0");

        let back = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                localStorage.removeItem('theme');
                document.getElementById('out').textContent =
                    String(localStorage.getItem('token')) + ':' +
                    String(localStorage.getItem('theme')) + ':' +
                    localStorage.length;
                localStorage.clear();
            </script>
        </body></html>"#;
        let _ = renderer
            .navigate(
                1,
                frame_id,
                "https://app.example.test/three",
                Some(back),
                Vec::new(),
            )
            .expect("navigate back to first origin");
        assert_eq!(read_out(&renderer), "abc:null:1");
        assert!(
            renderer
                .local_storage_by_origin
                .get("https://app.example.test")
                .is_some_and(HashMap::is_empty)
        );
    }

    #[test]
    fn open_url_and_navigate_merge_local_storage_seed_and_emit_writes() {
        let mut renderer = CoreRenderer::new();
        let page1 = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                document.getElementById('out').textContent =
                    String(localStorage.getItem('keep')) + ':' +
                    String(localStorage.getItem('update')) + ':' +
                    String(localStorage.getItem('drop'));
                localStorage.setItem('update', 'new-val');
                localStorage.setItem('added', 'fresh');
                localStorage.removeItem('drop');
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            local_storage_writes,
            ..
        } = renderer
            .open_url(
                1,
                "https://seed.example.test/start",
                Some(page1),
                vec![
                    ("keep".to_owned(), "same".to_owned()),
                    ("update".to_owned(), "old-val".to_owned()),
                    ("drop".to_owned(), "gone".to_owned()),
                ],
            )
            .expect("open_url with local_storage_seed")
        else {
            panic!("expected Navigated");
        };

        let out_slot = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|s| s.attr("id") == Some("out"))
            .expect("out slot")
            .slot_index;
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(out_slot),
            "same:old-val:gone"
        );
        assert_eq!(
            local_storage_writes,
            vec![
                ("added".to_owned(), Some("fresh".to_owned())),
                ("drop".to_owned(), None),
                ("update".to_owned(), Some("new-val".to_owned())),
            ]
        );

        let page2 = r#"<!doctype html><html><body>
            <div id="out">init</div>
            <script>
                document.getElementById('out').textContent =
                    String(localStorage.getItem('added')) + ':' +
                    String(localStorage.getItem('from_host'));
                localStorage.setItem('from_host', 'updated_by_nav');
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            local_storage_writes: nav_writes,
            ..
        } = renderer
            .navigate(
                1,
                frame_id,
                "https://seed.example.test/next",
                Some(page2),
                vec![("from_host".to_owned(), "seeded".to_owned())],
            )
            .expect("navigate with local_storage_seed")
        else {
            panic!("expected Navigated");
        };
        let out_slot2 = renderer
            .dom(frame_id)
            .expect("dom")
            .iter_slots()
            .find(|s| s.attr("id") == Some("out"))
            .expect("out slot")
            .slot_index;
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(out_slot2),
            "fresh:seeded"
        );
        assert_eq!(
            nav_writes,
            vec![("from_host".to_owned(), Some("updated_by_nav".to_owned()))]
        );
    }

    #[test]
    fn subresource_chunk_fetch_replay_returns_local_storage_writes_in_ack() {
        use axp_browser_ipc::HostToRenderer;

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="tok">pending</div>
            <script>
                fetch('/api/token')
                    .then(function(r) { return r.text(); })
                    .then(function(t) {
                        localStorage.setItem('async_token', t);
                        document.getElementById('tok').textContent = 'tok:' + t;
                    })
                    .catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            local_storage_writes,
            ..
        } = renderer
            .open_url(
                1,
                "https://replay.example.test/page",
                Some(html),
                Vec::new(),
            )
            .expect("open page with pending fetch")
        else {
            panic!("expected Navigated");
        };
        assert!(local_storage_writes.is_empty());

        let body = b"TOK-W15".to_vec();
        let hdr_reply = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id: 77,
            status: 200,
            headers: vec![
                ("x-axp-kind".to_owned(), "fetch".to_owned()),
                (
                    "x-axp-url".to_owned(),
                    "https://replay.example.test/api/token".to_owned(),
                ),
                ("content-type".to_owned(), "text/plain".to_owned()),
            ],
            total_len: Some(body.len() as u64),
        });
        assert!(matches!(
            hdr_reply,
            RendererToHost::SubresourceAck {
                stream_id: 77,
                ref local_storage_writes,
                ..
            } if local_storage_writes.is_empty()
        ));

        let chunk_reply = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id: 77,
            seq: 0,
            bytes: body,
            eof: true,
        });
        assert_eq!(
            chunk_reply,
            RendererToHost::SubresourceAck {
                stream_id: 77,
                credits: 0,
                local_storage_writes: vec![("async_token".to_owned(), Some("TOK-W15".to_owned()))],
            }
        );

        let tok_slot = renderer
            .dom(frame_id)
            .expect("dom after replay")
            .iter_slots()
            .find(|s| s.attr("id") == Some("tok"))
            .expect("tok slot")
            .slot_index;
        assert_eq!(
            renderer.dom(frame_id).expect("dom").text_content(tok_slot),
            "tok:TOK-W15"
        );
    }

    fn deliver_fetch_subresource(
        renderer: &mut CoreRenderer,
        stream_id: u64,
        status: u16,
        url: &str,
        extra_headers: &[(&str, &str)],
        bytes: Vec<u8>,
    ) {
        use axp_browser_ipc::HostToRenderer;

        let mut headers = vec![
            ("x-axp-kind".to_owned(), "fetch".to_owned()),
            ("x-axp-url".to_owned(), url.to_owned()),
        ];
        headers.extend(
            extra_headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceHeaders {
            stream_id,
            status,
            headers,
            total_len: Some(bytes.len() as u64),
        });
        let _ = renderer.handle_command_sync(HostToRenderer::SubresourceChunk {
            stream_id,
            seq: 0,
            bytes,
            eof: true,
        });
    }

    #[test]
    fn ingest_fetch_subresource_preserves_binary_bytes_and_timeout_header() {
        use axp_browser_ipc::{WireSubresourceHint, WireSubresourceKind};

        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="bin">init</div>
            <div id="to">init</div>
            <script>
                fetch('/api/bin', { credentials: 'include' })
                    .then(function(r) { return r.arrayBuffer(); })
                    .then(function(buf) {
                        document.getElementById('bin').textContent =
                            Array.from(new Uint8Array(buf)).join(',');
                    })
                    .catch(function() {});
                var x = new XMLHttpRequest();
                x.timeout = 250;
                x.withCredentials = true;
                x.open('GET', '/api/slow');
                x.ontimeout = function() {
                    document.getElementById('to').textContent = 'timed-out:' + x.readyState;
                };
                x.send();
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            subresources,
            ..
        } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(
            subresources,
            vec![
                WireSubresourceHint {
                    kind: WireSubresourceKind::Fetch,
                    raw_url: "https://example.test/api/bin".to_owned(),
                    method: Some("GET".to_owned()),
                    headers: Vec::new(),
                    body: None,
                    credentials: WireCredentialsMode::Include,
                    timeout_ms: None,
                },
                WireSubresourceHint {
                    kind: WireSubresourceKind::Fetch,
                    raw_url: "https://example.test/api/slow".to_owned(),
                    method: Some("GET".to_owned()),
                    headers: Vec::new(),
                    body: None,
                    credentials: WireCredentialsMode::Include,
                    timeout_ms: Some(250),
                },
            ]
        );

        deliver_fetch_subresource(
            &mut renderer,
            91,
            200,
            "https://example.test/api/bin",
            &[("x-axp-credentials", "include")],
            vec![0xFFu8, 0x00, 0xFE, 0x01],
        );
        deliver_fetch_subresource(
            &mut renderer,
            92,
            0,
            "https://example.test/api/slow",
            &[("x-axp-credentials", "include"), ("x-axp-timeout", "1")],
            Vec::new(),
        );

        let dom = renderer.dom(frame_id).expect("dom");
        let text_of = |id: &str| {
            let slot = dom
                .iter_slots()
                .find(|s| s.attr("id") == Some(id))
                .expect("slot")
                .slot_index;
            dom.text_content(slot)
        };
        assert_eq!(text_of("bin"), "255,0,254,1");
        assert_eq!(text_of("to"), "timed-out:4");
    }

    #[test]
    fn ingest_fetch_subresource_separates_omit_and_include_credentials_in_cache() {
        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html><html><body>
            <div id="omit">init</div>
            <div id="inc">init</div>
            <script>
                fetch('/api/whoami', { credentials: 'omit' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('omit').textContent = t; })
                    .catch(function() {});
                fetch('/api/whoami', { credentials: 'include' })
                    .then(function(r) { return r.text(); })
                    .then(function(t) { document.getElementById('inc').textContent = t; })
                    .catch(function() {});
            </script>
        </body></html>"#;
        let RendererToHost::Navigated {
            frame_id,
            subresources,
            ..
        } = renderer
            .open_url(1, "https://example.test/page", Some(html), Vec::new())
            .expect("open doc")
        else {
            panic!("expected Navigated");
        };
        assert_eq!(subresources.len(), 2);
        assert_eq!(subresources[0].credentials, WireCredentialsMode::Omit);
        assert_eq!(subresources[1].credentials, WireCredentialsMode::Include);

        deliver_fetch_subresource(
            &mut renderer,
            101,
            200,
            "https://example.test/api/whoami",
            &[("x-axp-credentials", "omit")],
            b"guest".to_vec(),
        );
        deliver_fetch_subresource(
            &mut renderer,
            102,
            200,
            "https://example.test/api/whoami",
            &[("x-axp-credentials", "include")],
            b"alice".to_vec(),
        );

        let dom = renderer.dom(frame_id).expect("dom");
        let text_of = |id: &str| {
            let slot = dom
                .iter_slots()
                .find(|s| s.attr("id") == Some(id))
                .expect("slot")
                .slot_index;
            dom.text_content(slot)
        };
        assert_eq!(text_of("omit"), "guest");
        assert_eq!(text_of("inc"), "alice");
    }
}
