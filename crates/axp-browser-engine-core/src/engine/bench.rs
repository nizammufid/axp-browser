//! Benchmark-mode limits, spec-ordered external/defer/module script execution,
//! event-loop ticking, CSS-selector clicking, and text querying for [`CoreRenderer`].

use std::collections::{HashMap, HashSet};

use axp_browser_ipc::{
    MAX_BENCH_SUBRESOURCE_HINTS, MAX_SUBRESOURCE_HINTS, RendererToHost, WireSubresourceHint,
    WireSubresourceKind,
};

use crate::css::{parse_selector_list_strict, selector_list_matches};
use crate::dom::{NodeKind, SlabDom};
use crate::error::CoreEngineError;
use crate::js::{
    ImportMap, JsFetchResponse, JsLimits, JsRealmActor, TurnState, parse_static_module_imports,
};

use super::frame_state::{
    FrameState, append_pending_fetch_hints, apply_turn_side_effects, diff_local_storage,
    normalized_origin,
};
use super::renderer::CoreRenderer;
use super::subresource_ingest::{has_document_hint, resolve_url_against_base, strip_url_fragment};

/// Classification of a `<script>` element for spec-ordered execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingScriptEntry {
    /// Inline `<script type="importmap">` JSON payload.
    ImportMap(String),
    /// Inline classic JavaScript `<script>`.
    InlineClassic(String),
    /// External classic `<script src="...">` without `defer`.
    ExternalClassic {
        raw_url: String,
        resolved_url: String,
    },
    /// External classic `<script src="..." defer>`.
    ExternalDefer {
        raw_url: String,
        resolved_url: String,
    },
    /// Inline `<script type="module">`.
    InlineModule(String),
    /// External `<script type="module" src="...">`.
    ExternalModule {
        raw_url: String,
        resolved_url: String,
    },
}

/// Ordered script manifest discovered while parsing a document.
#[derive(Debug, Default)]
pub(super) struct ScriptManifest {
    pub(super) entries: Vec<PendingScriptEntry>,
    pub(super) external_urls: HashSet<String>,
    pub(super) import_map: ImportMap,
    pub(super) has_external: bool,
}

/// Collect all `<script>` elements in document tree order, separating inline,
/// external classic, `defer`, `module`, and `importmap` scripts.
pub(super) fn collect_ordered_scripts(dom: &SlabDom, base_url: &str) -> ScriptManifest {
    let mut manifest = ScriptManifest::default();
    let mut stack = vec![dom.document_slot()];
    let mut visited = 0usize;
    while let Some(idx) = stack.pop() {
        if visited >= 65_536 {
            break;
        }
        let Some(slot) = dom.get(idx) else {
            continue;
        };
        visited = visited.saturating_add(1);
        if slot.tag().is_some_and(|t| t.eq_ignore_ascii_case("script")) {
            let raw_type = slot.attr("type").map(str::trim).unwrap_or("");
            let is_module = raw_type.eq_ignore_ascii_case("module");
            let is_importmap = raw_type.eq_ignore_ascii_case("importmap");
            let is_classic = is_classic_script_type(raw_type);
            let is_defer = slot.attr("defer").is_some();
            if is_classic && slot.attr("nomodule").is_some() {
                continue;
            }

            if let Some(src) = slot.attr("src").map(str::trim).filter(|s| !s.is_empty()) {
                let resolved_url = resolve_url_against_base(base_url, src);
                if is_module {
                    manifest.has_external = true;
                    manifest.external_urls.insert(resolved_url.clone());
                    manifest.entries.push(PendingScriptEntry::ExternalModule {
                        raw_url: src.to_owned(),
                        resolved_url,
                    });
                } else if is_classic {
                    manifest.has_external = true;
                    manifest.external_urls.insert(resolved_url.clone());
                    if is_defer {
                        manifest.entries.push(PendingScriptEntry::ExternalDefer {
                            raw_url: src.to_owned(),
                            resolved_url,
                        });
                    } else {
                        manifest.entries.push(PendingScriptEntry::ExternalClassic {
                            raw_url: src.to_owned(),
                            resolved_url,
                        });
                    }
                }
                continue;
            }

            let text = dom.text_content(idx);
            if text.trim().is_empty() {
                continue;
            }
            if is_importmap {
                let _ = manifest.import_map.merge_json(&text);
                manifest.entries.push(PendingScriptEntry::ImportMap(text));
            } else if is_module {
                manifest
                    .entries
                    .push(PendingScriptEntry::InlineModule(text));
            } else if is_classic {
                manifest
                    .entries
                    .push(PendingScriptEntry::InlineClassic(text));
            }
            continue;
        }
        if matches!(slot.kind, NodeKind::Element { .. } | NodeKind::Document)
            && !slot
                .tag()
                .is_some_and(|t| t.eq_ignore_ascii_case("template"))
        {
            for &child in slot.children.iter().rev() {
                stack.push(child);
            }
        }
    }
    manifest
}

fn is_classic_script_type(raw_type: &str) -> bool {
    raw_type.is_empty()
        || raw_type.eq_ignore_ascii_case("text/javascript")
        || raw_type.eq_ignore_ascii_case("application/javascript")
        || raw_type.eq_ignore_ascii_case("text/ecmascript")
        || raw_type.eq_ignore_ascii_case("application/ecmascript")
}

/// Check whether `url` (raw or resolved) is part of `frame.pending_script_order`.
pub(super) fn is_tracked_script_url(frame: &FrameState, raw_or_resolved: &str) -> bool {
    let resolved = resolve_url_against_base(&frame.url, raw_or_resolved);
    frame.pending_script_order.iter().any(|entry| match entry {
        PendingScriptEntry::ExternalClassic {
            raw_url,
            resolved_url,
        }
        | PendingScriptEntry::ExternalDefer {
            raw_url,
            resolved_url,
        }
        | PendingScriptEntry::ExternalModule {
            raw_url,
            resolved_url,
        } => raw_url == raw_or_resolved || resolved_url == &resolved,
        _ => false,
    })
}

fn should_skip_subresource_src(src: &str, is_iframe: bool) -> bool {
    let is_data = src
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"));
    let is_blob = src
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("blob:"));
    is_data || (is_iframe && (is_blob || src.eq_ignore_ascii_case("about:blank")))
}

fn collect_nested_iframe_hints(frame: &mut FrameState, newly_found: &mut Vec<WireSubresourceHint>) {
    let mut nested = Vec::new();
    for child in frame.child_frames.values() {
        for slot in child.dom.iter_slots() {
            if !slot.tag().is_some_and(|t| t.eq_ignore_ascii_case("iframe")) {
                continue;
            }
            let Some(src) = slot.attr("src").map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if should_skip_subresource_src(src, true) {
                continue;
            }
            nested.push((src.to_owned(), resolve_url_against_base(&child.url, src)));
        }
    }
    for (src, resolved) in nested {
        let no_frag = strip_url_fragment(&resolved);
        let key = format!("iframe-nested:{no_frag}");
        let loaded = frame
            .child_frames
            .values()
            .any(|c| c.loaded && strip_url_fragment(&c.url) == no_frag);
        let pending = frame
            .pending_iframes
            .values()
            .any(|p| strip_url_fragment(&p.resolved_url) == no_frag);
        let queued = has_document_hint(
            &frame.pending_tick_subresources,
            &frame.url,
            &src,
            &resolved,
        ) || has_document_hint(newly_found, &frame.url, &src, &resolved);
        if !loaded && !pending && !queued && frame.seen_subresource_urls.insert(key) {
            newly_found.push(WireSubresourceHint::get(
                WireSubresourceKind::Document,
                resolved,
            ));
        }
    }
}

/// Scan the live DOM tree (skipping inert `<template>` subtrees and `<script nomodule>`)
/// for any newly added `<script src>` or `<iframe src>` elements not yet seen.
fn discover_dynamic_dom_subresources(frame: &mut FrameState, max_hints: usize) {
    let mut newly_found = Vec::new();
    let mut stack = vec![frame.dom.document_slot()];
    let mut visited = 0usize;
    while let Some(idx) = stack.pop() {
        if visited >= 200_000 {
            break;
        }
        let Some(slot) = frame.dom.get(idx) else {
            continue;
        };
        visited = visited.saturating_add(1);
        if slot
            .tag()
            .is_some_and(|t| t.eq_ignore_ascii_case("template"))
        {
            continue;
        }
        if matches!(slot.kind, NodeKind::Element { .. } | NodeKind::Document) {
            for &child in slot.children.iter().rev() {
                stack.push(child);
            }
        }
        let Some(tag) = slot.tag() else {
            continue;
        };
        let is_script = tag.eq_ignore_ascii_case("script");
        let is_iframe = tag.eq_ignore_ascii_case("iframe");
        if (!is_script && !is_iframe) || (is_script && slot.attr("nomodule").is_some()) {
            continue;
        }
        let Some(src) = slot.attr("src").map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if should_skip_subresource_src(src, is_iframe) {
            continue;
        }
        let resolved = resolve_url_against_base(&frame.url, src);
        if is_iframe {
            let no_frag = strip_url_fragment(&resolved);
            let key = format!("iframe:{}:{}:{no_frag}", slot.slot_index, slot.generation);
            let loaded = frame.child_frames.get(&slot.slot_index).is_some_and(|c| {
                c.generation == slot.generation && c.loaded && strip_url_fragment(&c.url) == no_frag
            });
            let pending = frame
                .pending_iframes
                .get(&slot.slot_index)
                .is_some_and(|p| {
                    p.generation == slot.generation
                        && strip_url_fragment(&p.resolved_url) == no_frag
                });
            let queued =
                has_document_hint(&frame.pending_tick_subresources, &frame.url, src, &resolved)
                    || has_document_hint(&newly_found, &frame.url, src, &resolved);
            if !loaded && !pending && !queued && frame.seen_subresource_urls.insert(key) {
                newly_found.push(WireSubresourceHint::get(
                    WireSubresourceKind::Document,
                    src.to_owned(),
                ));
            }
        } else if frame.seen_subresource_urls.insert(resolved) {
            newly_found.push(WireSubresourceHint::get(
                WireSubresourceKind::Script,
                src.to_owned(),
            ));
        }
    }
    collect_nested_iframe_hints(frame, &mut newly_found);
    for hint in newly_found {
        if frame.pending_tick_subresources.len() >= max_hints {
            break;
        }
        frame.pending_tick_subresources.push(hint);
    }
}

/// Extract static ES module imports from `source`, resolve against `module_url`,
/// and queue any un-fetched URLs into `frame.pending_script_urls` and
/// `frame.pending_tick_subresources`.
pub(super) fn queue_module_static_imports(
    frame: &mut FrameState,
    module_url: &str,
    source: &str,
    max_hints: usize,
) {
    let specifiers = parse_static_module_imports(source);
    for spec in specifiers {
        let Some(resolved) = frame.import_map.resolve(&spec, Some(module_url)) else {
            continue;
        };
        if frame.module_sources.contains_key(&resolved)
            || frame.pending_script_urls.contains(&resolved)
        {
            continue;
        }
        frame.pending_script_urls.insert(resolved.clone());
        frame.seen_subresource_urls.insert(resolved.clone());
        if frame.pending_tick_subresources.len() < max_hints {
            frame
                .pending_tick_subresources
                .push(WireSubresourceHint::get(
                    WireSubresourceKind::Script,
                    resolved,
                ));
        }
    }
}

impl CoreRenderer {
    /// Return the active [`JsLimits`] respecting opt-in benchmark mode and JIT policy.
    pub(super) fn active_js_limits(&self) -> JsLimits {
        let mut limits = if self.bench_mode {
            JsLimits::benchmark()
        } else {
            JsLimits::default()
        };
        limits.allow_jit = self.allow_jit;
        limits
    }

    /// Return the active per-round subresource hint cap respecting opt-in benchmark mode.
    pub(super) fn max_subresource_hints(&self) -> usize {
        if self.bench_mode {
            MAX_BENCH_SUBRESOURCE_HINTS
        } else {
            MAX_SUBRESOURCE_HINTS
        }
    }

    /// Toggle opt-in benchmark mode for subsequent script executions and subresource rounds.
    pub(super) fn set_bench_mode(&mut self, enabled: bool) -> RendererToHost {
        self.bench_mode = enabled;
        RendererToHost::BenchModeAck { enabled }
    }

    /// Advance a frame's event loop, draining due timers and one `rAF` wave.
    pub(super) fn tick_frame(
        &mut self,
        frame_id: u64,
        advance_ms: u64,
    ) -> Result<RendererToHost, CoreEngineError> {
        let limits = self.active_js_limits();
        let max_hints = self.max_subresource_hints();
        if let Some(frame) = self.frames.get_mut(&frame_id)
            && frame.pending_tick_subresources.is_empty()
        {
            // Nothing is left to fetch, so a script still missing now has failed to load.
            frame.pending_script_urls.clear();
        }
        self.try_finalize_pending_scripts(frame_id);
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;

        let (pending_timers, pending_raf, pending_fetches) = if frame.js_actor.is_some() {
            let origin = normalized_origin(&frame.url);
            let local_storage = self.local_storage_by_origin.entry(origin).or_default();
            let turn_state = take_turn_state(frame, local_storage);
            let url = frame.url.clone();
            let raf_mode = frame.js_raf_mode;
            let farbling_seed = frame.js_farbling_seed;
            let module_sources = frame.module_sources.clone();
            let fetch_cache = self.fetch_cache.clone();
            let (returned, tick, err) = match frame.js_actor.as_mut() {
                Some(actor) => actor.tick_frame(
                    turn_state,
                    advance_ms,
                    limits,
                    Some(url),
                    fetch_cache,
                    module_sources,
                    raf_mode,
                    farbling_seed,
                ),
                None => (turn_state, Default::default(), None),
            };
            restore_turn_state(frame, local_storage, returned);
            if let Some(error) = err {
                frame.last_script_error = Some(error.to_string());
            }
            apply_turn_side_effects(frame, &tick.outcome);
            (
                tick.pending_timers,
                tick.pending_raf,
                tick.outcome.pending_fetches,
            )
        } else {
            (0, 0, Vec::new())
        };

        discover_dynamic_dom_subresources(frame, max_hints);
        let mut pending_subresources = std::mem::take(&mut frame.pending_tick_subresources);
        pending_subresources.truncate(max_hints);
        append_pending_fetch_hints(&mut pending_subresources, &pending_fetches, max_hints);

        Ok(RendererToHost::TickFrameResult {
            frame_id,
            pending_subresources,
            pending_timers,
            pending_raf,
            last_script_error: frame.last_script_error.clone(),
        })
    }

    /// Click the first element matching CSS `selector`, running inline `onclick` and `"click"`.
    pub(super) fn click_selector(
        &mut self,
        frame_id: u64,
        selector: &str,
    ) -> Result<RendererToHost, CoreEngineError> {
        let limits = self.active_js_limits();
        let max_hints = self.max_subresource_hints();
        let frame = self
            .frames
            .get_mut(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let origin = normalized_origin(&frame.url);
        let local_storage = self.local_storage_by_origin.entry(origin).or_default();
        let turn_state = take_turn_state(frame, local_storage);
        let url = frame.url.clone();
        let epoch = frame.document_epoch;
        let raf_mode = frame.js_raf_mode;
        let farbling_seed = frame.js_farbling_seed;
        let module_sources = frame.module_sources.clone();
        let fetch_cache = self.fetch_cache.clone();
        let actor = frame
            .js_actor
            .get_or_insert_with(|| JsRealmActor::new(epoch));
        let (returned, outcome, clicked, err) = actor.click_selector(
            turn_state,
            selector.to_owned(),
            limits,
            Some(url),
            fetch_cache,
            module_sources,
            raf_mode,
            farbling_seed,
        );
        restore_turn_state(frame, local_storage, returned);
        if let Some(error) = err {
            frame.last_script_error = Some(error.to_string());
        }
        apply_turn_side_effects(frame, &outcome);
        discover_dynamic_dom_subresources(frame, max_hints);
        append_pending_fetch_hints(
            &mut frame.pending_tick_subresources,
            &outcome.pending_fetches,
            max_hints,
        );
        Ok(RendererToHost::ClickSelectorResult {
            clicked,
            last_script_error: frame.last_script_error.clone(),
        })
    }

    /// Query the trimmed `textContent` of the first element matching CSS `selector`.
    pub(super) fn query_selector_text(
        &self,
        frame_id: u64,
        selector: &str,
    ) -> Result<RendererToHost, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let Ok(list) = parse_selector_list_strict(selector) else {
            return Ok(RendererToHost::QuerySelectorTextResult {
                found: false,
                text: None,
            });
        };
        let mut stack = vec![frame.dom.document_slot()];
        let mut visited = 0usize;
        while let Some(idx) = stack.pop() {
            if visited >= 65_536 {
                break;
            }
            let Some(slot) = frame.dom.get(idx) else {
                continue;
            };
            visited = visited.saturating_add(1);
            if matches!(slot.kind, NodeKind::Element { .. })
                && selector_list_matches(&frame.dom, slot.slot_index, &list)
            {
                let text = frame.dom.text_content(slot.slot_index).trim().to_owned();
                return Ok(RendererToHost::QuerySelectorTextResult {
                    found: true,
                    text: Some(text),
                });
            }
            for &child in slot.children.iter().rev() {
                stack.push(child);
            }
        }
        Ok(RendererToHost::QuerySelectorTextResult {
            found: false,
            text: None,
        })
    }

    /// Execute all pending scripts in spec order once every external script and static
    /// module import has finished fetching, then dispatch `DOMContentLoaded` and `load`.
    pub(super) fn try_finalize_pending_scripts(
        &mut self,
        frame_id: u64,
    ) -> Vec<(String, Option<String>)> {
        let limits = self.active_js_limits();
        let max_hints = self.max_subresource_hints();
        let Some(frame) = self.frames.get_mut(&frame_id) else {
            return Vec::new();
        };
        if frame.lifecycle_dispatched || !frame.pending_script_urls.is_empty() {
            return Vec::new();
        }
        frame.lifecycle_dispatched = true;
        let entries = std::mem::take(&mut frame.pending_script_order);
        if entries.is_empty() {
            return Vec::new();
        }
        let origin = normalized_origin(&frame.url);
        let local_storage = self.local_storage_by_origin.entry(origin).or_default();
        let before_storage = local_storage.clone();
        let fetch_cache = self.fetch_cache.clone();

        run_ordered_script_phases(
            frame,
            &entries,
            limits,
            max_hints,
            &fetch_cache,
            local_storage,
        );
        discover_dynamic_dom_subresources(frame, max_hints);
        diff_local_storage(&before_storage, local_storage)
    }
}

fn run_ordered_script_phases(
    frame: &mut FrameState,
    entries: &[PendingScriptEntry],
    limits: JsLimits,
    max_hints: usize,
    fetch_cache: &HashMap<(String, String, String, String), JsFetchResponse>,
    local_storage: &mut HashMap<String, String>,
) {
    let mut classic_phase = Vec::new();
    let mut defer_phase = Vec::new();
    let mut module_phase = Vec::new();

    for entry in entries {
        match entry {
            PendingScriptEntry::ImportMap(_) => {}
            PendingScriptEntry::InlineClassic(src) => {
                classic_phase.push(src.clone());
            }
            PendingScriptEntry::ExternalClassic {
                raw_url,
                resolved_url,
            }
            | PendingScriptEntry::ExternalDefer {
                raw_url,
                resolved_url,
            } => {
                let src = frame
                    .script_sources
                    .get(resolved_url)
                    .or_else(|| frame.script_sources.get(raw_url));
                if let Some(code) = src {
                    if matches!(entry, PendingScriptEntry::ExternalClassic { .. }) {
                        classic_phase.push(code.clone());
                    } else {
                        defer_phase.push(code.clone());
                    }
                }
            }
            PendingScriptEntry::InlineModule(src) => {
                module_phase.push((frame.url.clone(), src.clone()));
            }
            PendingScriptEntry::ExternalModule {
                raw_url,
                resolved_url,
            } => {
                let src = frame
                    .module_sources
                    .get(resolved_url)
                    .or_else(|| frame.module_sources.get(raw_url))
                    .map(|m| m.source.clone());
                if let Some(source) = src {
                    module_phase.push((resolved_url.clone(), source));
                }
            }
        }
    }

    // Run each script on its own so an error in one does not stop the others.
    for src in classic_phase.into_iter().chain(defer_phase) {
        eval_classic_step(frame, &src, limits, max_hints, fetch_cache, local_storage);
    }
    for (entry_url, source) in module_phase {
        eval_module_step(
            frame,
            &entry_url,
            &source,
            limits,
            max_hints,
            fetch_cache,
            local_storage,
        );
    }
    dispatch_lifecycle_step(frame, limits, max_hints, fetch_cache, local_storage);
}

fn eval_classic_step(
    frame: &mut FrameState,
    source: &str,
    limits: JsLimits,
    max_hints: usize,
    fetch_cache: &HashMap<(String, String, String, String), JsFetchResponse>,
    local_storage: &mut HashMap<String, String>,
) {
    let epoch = frame.document_epoch;
    let url = frame.url.clone();
    let raf_mode = frame.js_raf_mode;
    let farbling_seed = frame.js_farbling_seed;
    let module_sources = frame.module_sources.clone();
    let turn_state = take_turn_state(frame, local_storage);
    let actor = frame
        .js_actor
        .get_or_insert_with(|| JsRealmActor::new(epoch));
    let (returned, result) = actor.eval_script(
        turn_state,
        source.to_owned(),
        limits,
        Some(url),
        fetch_cache.clone(),
        module_sources,
        raf_mode,
        farbling_seed,
    );
    restore_turn_state(frame, local_storage, returned);
    match result {
        Ok(outcome) => finish_turn_outcome(frame, &outcome, max_hints),
        Err(err) => frame.last_script_error = Some(err.to_string()),
    }
}

fn eval_module_step(
    frame: &mut FrameState,
    entry_url: &str,
    source: &str,
    limits: JsLimits,
    max_hints: usize,
    fetch_cache: &HashMap<(String, String, String, String), JsFetchResponse>,
    local_storage: &mut HashMap<String, String>,
) {
    let epoch = frame.document_epoch;
    let url = frame.url.clone();
    let raf_mode = frame.js_raf_mode;
    let farbling_seed = frame.js_farbling_seed;
    let module_sources = frame.module_sources.clone();
    let turn_state = take_turn_state(frame, local_storage);
    let actor = frame
        .js_actor
        .get_or_insert_with(|| JsRealmActor::new(epoch));
    let (returned, outcome, err) = actor.eval_module_graph(
        turn_state,
        entry_url.to_owned(),
        source.to_owned(),
        limits,
        Some(url),
        fetch_cache.clone(),
        module_sources,
        raf_mode,
        farbling_seed,
    );
    restore_turn_state(frame, local_storage, returned);
    if let Some(error) = err {
        frame.last_script_error = Some(error.to_string());
    }
    finish_turn_outcome(frame, &outcome, max_hints);
}

fn dispatch_lifecycle_step(
    frame: &mut FrameState,
    limits: JsLimits,
    max_hints: usize,
    fetch_cache: &HashMap<(String, String, String, String), JsFetchResponse>,
    local_storage: &mut HashMap<String, String>,
) {
    let url = frame.url.clone();
    let raf_mode = frame.js_raf_mode;
    let farbling_seed = frame.js_farbling_seed;
    let module_sources = frame.module_sources.clone();
    if frame.js_actor.is_none() {
        return;
    }
    let turn_state = take_turn_state(frame, local_storage);
    let Some(actor) = frame.js_actor.as_mut() else {
        return;
    };
    let (returned, outcome, err) = actor.dispatch_lifecycle(
        turn_state,
        limits,
        Some(url),
        fetch_cache.clone(),
        module_sources,
        raf_mode,
        farbling_seed,
    );
    restore_turn_state(frame, local_storage, returned);
    if let Some(error) = err {
        frame.last_script_error = Some(error.to_string());
    }
    finish_turn_outcome(frame, &outcome, max_hints);
}

fn take_turn_state(
    frame: &mut FrameState,
    local_storage: &mut HashMap<String, String>,
) -> TurnState {
    TurnState {
        dom: std::mem::take(&mut frame.dom),
        local_storage: std::mem::take(local_storage),
        session_storage: std::mem::take(&mut frame.session_storage),
        child_frames: std::mem::take(&mut frame.child_frames),
    }
}

fn restore_turn_state(
    frame: &mut FrameState,
    local_storage: &mut HashMap<String, String>,
    returned: TurnState,
) {
    frame.dom = returned.dom;
    *local_storage = returned.local_storage;
    frame.session_storage = returned.session_storage;
    frame.child_frames = returned.child_frames;
}

fn finish_turn_outcome(
    frame: &mut FrameState,
    outcome: &crate::js::JsRunOutcome,
    max_hints: usize,
) {
    apply_turn_side_effects(frame, outcome);
    append_pending_fetch_hints(
        &mut frame.pending_tick_subresources,
        &outcome.pending_fetches,
        max_hints,
    );
}
