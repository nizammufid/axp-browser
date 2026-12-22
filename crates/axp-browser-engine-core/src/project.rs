//! Bounded semantic projection and paged search over `SlabDom`.

use std::collections::{HashMap, HashSet};

use axp_browser_ipc::{
    MAX_NODES_PER_PATCH, MAX_TREE_DEPTH, NO_PARENT_SLOT, WireNodeEntry, WireNodeRef,
    WireProjectionPatch, WireRect,
};

use crate::css::{Display, StyleMap, Visibility};
use crate::dom::{NodeKind, NodeSlot, ShadowMode, SlabDom};
use crate::layout::LayoutTree;

/// Reference to a matching slot inside a `SlabDom`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeSlotRef {
    /// Slab slot index.
    pub slot_index: u32,
    /// Slab slot generation.
    pub slot_generation: u32,
    /// Projected semantic role.
    pub role: String,
    /// Projected accessible label.
    pub label: String,
    /// Optional current control value.
    pub value: Option<String>,
}

/// Paged query parameters for `find_nodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindQuery {
    /// Optional case-insensitive exact or substring role filter.
    pub role: Option<String>,
    /// Optional case-insensitive accessible-name substring filter.
    pub name: Option<String>,
    /// Optional case-insensitive descendant text substring filter.
    pub text: Option<String>,
    /// Maximum number of matches returned on this page.
    pub limit: usize,
    /// Zero-based match offset for pagination.
    pub cursor: usize,
}

/// One page of results from `find_nodes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindPage {
    /// Matching node slot references.
    pub matches: Vec<NodeSlotRef>,
    /// Cursor to request the next page, if additional matches exist.
    pub next_cursor: Option<usize>,
}

/// Project a bounded snapshot `WireProjectionPatch` directly from `SlabDom`.
///
/// Enforces `MAX_NODES_PER_PATCH` and `MAX_TREE_DEPTH` so every emitted patch
/// passes IPC `check_patch_limits`.
#[must_use]
pub fn project_snapshot(
    dom: &SlabDom,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    cursor: u64,
    mutation_seq: u64,
    max_nodes: u32,
) -> WireProjectionPatch {
    let cap = (max_nodes as usize).clamp(1, MAX_NODES_PER_PATCH);
    let label_map = build_label_for_map(dom);
    let mut nodes: Vec<WireNodeEntry> = Vec::new();
    let mut included: HashSet<u32> = HashSet::new();
    let mut uncollected = 0usize;
    let mut stack: Vec<(u32, u32, usize)> = vec![(dom.document_slot(), NO_PARENT_SLOT, 1)];

    while let Some((slot_idx, parent_slot, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            continue;
        }
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if is_inert_subtree(slot) {
            continue;
        }
        if !should_emit_slot(slot) {
            push_projected_children(dom, slot, parent_slot, depth, &mut stack);
            continue;
        }
        if nodes.len() >= MAX_NODES_PER_PATCH {
            uncollected += 1;
            push_projected_children(dom, slot, parent_slot, depth + 1, &mut stack);
            continue;
        }
        let effective_parent = if parent_slot == NO_PARENT_SLOT || included.contains(&parent_slot) {
            parent_slot
        } else {
            NO_PARENT_SLOT
        };
        let entry = crate::project_budget::build_wire_entry(
            dom,
            slot,
            effective_parent,
            nodes.len(),
            &label_map,
            None,
        );
        included.insert(slot.slot_index);
        nodes.push(entry);

        if depth < MAX_TREE_DEPTH {
            push_projected_children(
                dom,
                slot,
                slot.slot_index,
                depth.saturating_add(1),
                &mut stack,
            );
        }
    }

    let (nodes, dropped) = crate::project_budget::apply_head_tail_budget(nodes, cap);

    WireProjectionPatch {
        frame_id,
        origin_id,
        document_epoch,
        cursor,
        mutation_seq,
        is_snapshot: true,
        nodes,
        omitted_nodes: u32::try_from(dropped + uncollected).unwrap_or(u32::MAX),
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    }
}

/// Project a bounded snapshot `WireProjectionPatch` using resolved styles and layout geometry.
///
/// Prunes `Display::None` subtrees, omits `Visibility::Hidden` nodes, emits real
/// layout bounds, and attaches bounded `geometry_scroll_deltas`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn project_snapshot_with_layout(
    dom: &SlabDom,
    layout: &LayoutTree,
    styles: &StyleMap,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    cursor: u64,
    mutation_seq: u64,
    max_nodes: u32,
) -> WireProjectionPatch {
    project_snapshot_with_layout_and_focus(
        dom,
        layout,
        styles,
        frame_id,
        origin_id,
        document_epoch,
        cursor,
        mutation_seq,
        max_nodes,
        None,
    )
}

/// Project a bounded snapshot `WireProjectionPatch` with layout geometry and active focus state.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn project_snapshot_with_layout_and_focus(
    dom: &SlabDom,
    layout: &LayoutTree,
    styles: &StyleMap,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    cursor: u64,
    mutation_seq: u64,
    max_nodes: u32,
    focused_slot: Option<u32>,
) -> WireProjectionPatch {
    let cap = (max_nodes as usize).clamp(1, MAX_NODES_PER_PATCH);
    let label_map = build_label_for_map(dom);
    let mut nodes: Vec<WireNodeEntry> = Vec::new();
    let mut included: HashSet<u32> = HashSet::new();
    let mut uncollected = 0usize;
    let mut stack: Vec<(u32, u32, usize)> = vec![(dom.document_slot(), NO_PARENT_SLOT, 1)];

    while let Some((slot_idx, parent_slot, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            continue;
        }
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if let Some(style) = styles.get(&slot_idx)
            && style.display == Display::None
        {
            continue;
        }
        let is_hidden = styles
            .get(&slot_idx)
            .is_some_and(|s| s.visibility == Visibility::Hidden);
        if is_inert_subtree(slot) {
            continue;
        }
        if is_hidden || !should_emit_slot(slot) {
            push_projected_children(dom, slot, parent_slot, depth, &mut stack);
            continue;
        }
        if nodes.len() >= MAX_NODES_PER_PATCH {
            uncollected += 1;
            push_projected_children(dom, slot, parent_slot, depth + 1, &mut stack);
            continue;
        }
        let effective_parent = if parent_slot == NO_PARENT_SLOT || included.contains(&parent_slot) {
            parent_slot
        } else {
            NO_PARENT_SLOT
        };
        let mut entry = crate::project_budget::build_wire_entry(
            dom,
            slot,
            effective_parent,
            nodes.len(),
            &label_map,
            focused_slot,
        );
        if let Some(bounds) = layout.bounds(slot.slot_index) {
            entry.bounds = bounds;
        }
        included.insert(slot.slot_index);
        nodes.push(entry);

        if depth < MAX_TREE_DEPTH {
            push_projected_children(
                dom,
                slot,
                slot.slot_index,
                depth.saturating_add(1),
                &mut stack,
            );
        }
    }

    let (nodes, dropped) = crate::project_budget::apply_head_tail_budget(nodes, cap);
    let vp = layout.viewport();
    let geometry_scroll_deltas = layout.geometry_scroll_deltas(vp.scroll_x, vp.scroll_y);

    WireProjectionPatch {
        frame_id,
        origin_id,
        document_epoch,
        cursor,
        mutation_seq,
        is_snapshot: true,
        nodes,
        omitted_nodes: u32::try_from(dropped + uncollected).unwrap_or(u32::MAX),
        removed_slots: Vec::new(),
        geometry_scroll_deltas,
    }
}

/// Execute a paged search across the entire `SlabDom`.
#[must_use]
pub fn find_nodes(dom: &SlabDom, query: &FindQuery) -> FindPage {
    let limit = query.limit.max(1);
    let role_needle = query.role.as_deref().map(str::to_ascii_lowercase);
    let name_needle = query.name.as_deref().map(str::to_ascii_lowercase);
    let text_needle = query.text.as_deref().map(str::to_ascii_lowercase);
    let label_map = build_label_for_map(dom);

    let mut matched_total = 0usize;
    let mut page: Vec<NodeSlotRef> = Vec::with_capacity(limit.min(64));
    let mut has_more = false;
    let mut stack = vec![dom.document_slot()];

    while let Some(slot_idx) = stack.pop() {
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if is_inert_subtree(slot) {
            continue;
        }
        push_open_shadow_or_children(dom, slot, &mut stack);
        if !should_emit_slot(slot) {
            continue;
        }
        let role = semantic_role(slot);
        if let Some(ref want_role) = role_needle
            && !role.eq_ignore_ascii_case(want_role)
        {
            continue;
        }
        let label = accessible_label(dom, slot, &label_map);
        if let Some(ref want_name) = name_needle
            && !label.to_ascii_lowercase().contains(want_name)
        {
            continue;
        }
        if let Some(ref want_text) = text_needle {
            let haystack = match &slot.kind {
                NodeKind::Text(t) => t.to_ascii_lowercase(),
                _ => visible_text_content(dom, slot.slot_index).to_ascii_lowercase(),
            };
            if !haystack.contains(want_text) && !label.to_ascii_lowercase().contains(want_text) {
                continue;
            }
        }

        if matched_total >= query.cursor {
            if page.len() < limit {
                let value = if is_sensitive_semantic_slot(slot) {
                    slot.value.as_ref().map(|_| "[REDACTED]".to_owned())
                } else {
                    slot.value.clone()
                };
                page.push(NodeSlotRef {
                    slot_index: slot.slot_index,
                    slot_generation: slot.generation,
                    role: role.to_owned(),
                    label,
                    value,
                });
            } else {
                has_more = true;
                break;
            }
        }
        matched_total = matched_total.saturating_add(1);
    }

    let next_cursor = has_more.then_some(query.cursor.saturating_add(page.len()));
    FindPage {
        matches: page,
        next_cursor,
    }
}

/// Convert a string IPC `Find` query into bounded `WireNodeRef` matches.
#[must_use]
pub fn find_wire_refs(
    dom: &SlabDom,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    query_str: &str,
    limit: u32,
) -> Vec<WireNodeRef> {
    let trimmed = query_str.trim();
    let needle = trimmed.to_ascii_lowercase();
    let cap = (limit as usize).clamp(1, MAX_NODES_PER_PATCH);
    let mut out = Vec::new();
    let mut stack = vec![dom.document_slot()];
    while let Some(slot_idx) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if matches!(slot.kind, NodeKind::ShadowRoot(ShadowMode::Closed)) {
            continue;
        }
        if should_emit_slot(slot) && matches_wire_query(dom, slot, &needle) {
            out.push(WireNodeRef {
                frame_id,
                origin_id,
                document_epoch,
                slot_index: slot.slot_index,
                slot_generation: slot.generation,
            });
        }
        push_open_shadow_or_children(dom, slot, &mut stack);
    }
    out
}

/// Convert a string IPC `Find` query into bounded `WireNodeRef` matches, skipping
/// `Display::None` subtrees and `Visibility::Hidden` nodes.
#[must_use]
pub fn find_wire_refs_with_layout(
    dom: &SlabDom,
    styles: &StyleMap,
    frame_id: u64,
    origin_id: u64,
    document_epoch: u64,
    query_str: &str,
    limit: u32,
) -> Vec<WireNodeRef> {
    let trimmed = query_str.trim();
    let needle = trimmed.to_ascii_lowercase();
    let cap = (limit as usize).clamp(1, MAX_NODES_PER_PATCH);
    let mut out = Vec::new();
    let mut stack = vec![dom.document_slot()];

    while let Some(slot_idx) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if let Some(style) = styles.get(&slot_idx)
            && style.display == Display::None
        {
            continue;
        }
        let is_hidden = styles
            .get(&slot_idx)
            .is_some_and(|s| s.visibility == Visibility::Hidden);
        if matches!(slot.kind, NodeKind::ShadowRoot(ShadowMode::Closed)) {
            continue;
        }
        if !is_hidden && should_emit_slot(slot) && matches_wire_query(dom, slot, &needle) {
            out.push(WireNodeRef {
                frame_id,
                origin_id,
                document_epoch,
                slot_index: slot.slot_index,
                slot_generation: slot.generation,
            });
        }
        push_open_shadow_or_children(dom, slot, &mut stack);
    }
    out
}

fn matches_wire_query(dom: &SlabDom, slot: &NodeSlot, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let role = semantic_role(slot);
    if role.to_ascii_lowercase().contains(needle) {
        return true;
    }
    if slot
        .attrs
        .iter()
        .any(|(_, v)| v.to_ascii_lowercase().contains(needle))
    {
        return true;
    }
    match &slot.kind {
        NodeKind::Text(text) => text.to_ascii_lowercase().contains(needle),
        NodeKind::Element { tag } => {
            if tag.to_ascii_lowercase().contains(needle) {
                return true;
            }
            if matches!(
                tag.as_str(),
                "button" | "a" | "h1" | "h2" | "h3" | "td" | "th" | "label" | "tr"
            ) {
                return dom
                    .text_content(slot.slot_index)
                    .to_ascii_lowercase()
                    .contains(needle);
            }
            false
        }
        _ => false,
    }
}

fn push_open_shadow_or_children(dom: &SlabDom, slot: &NodeSlot, stack: &mut Vec<u32>) {
    if let Some((sr_idx, ShadowMode::Open)) = dom.shadow_root(slot.slot_index) {
        if shadow_root_has_slot(dom, sr_idx) {
            for &child in slot.children.iter().rev() {
                stack.push(child);
            }
        }
        stack.push(sr_idx);
        return;
    }
    for &child in slot.children.iter().rev() {
        stack.push(child);
    }
}

fn push_projected_children(
    dom: &SlabDom,
    slot: &NodeSlot,
    parent_slot: u32,
    depth: usize,
    stack: &mut Vec<(u32, u32, usize)>,
) {
    if let Some((sr_idx, mode)) = dom.shadow_root(slot.slot_index)
        && mode == ShadowMode::Open
    {
        if shadow_root_has_slot(dom, sr_idx) {
            for &child in slot.children.iter().rev() {
                stack.push((child, parent_slot, depth));
            }
        }
        stack.push((sr_idx, parent_slot, depth));
        return;
    }
    for &child in slot.children.iter().rev() {
        stack.push((child, parent_slot, depth));
    }
}

fn shadow_root_has_slot(dom: &SlabDom, root_idx: u32) -> bool {
    let mut stack = vec![root_idx];
    let mut visited = 0usize;
    while let Some(idx) = stack.pop() {
        if visited >= 4_096 {
            break;
        }
        let Some(node) = dom.get(idx) else {
            continue;
        };
        visited = visited.saturating_add(1);
        if node.tag().is_some_and(|t| t.eq_ignore_ascii_case("slot")) {
            return true;
        }
        for &child in node.children.iter().rev() {
            stack.push(child);
        }
    }
    false
}

fn is_inert_subtree(slot: &NodeSlot) -> bool {
    matches!(&slot.kind, NodeKind::Element { tag } if matches!(tag.as_str(), "script" | "style" | "meta"))
        || matches!(slot.kind, NodeKind::ShadowRoot(ShadowMode::Closed))
}

fn visible_text_content(dom: &SlabDom, slot_index: u32) -> String {
    let mut out = String::new();
    let mut stack = vec![slot_index];
    let mut visited = 0usize;
    while let Some(idx) = stack.pop() {
        if visited >= 65_536 {
            break;
        }
        let Some(slot) = dom.get(idx) else {
            continue;
        };
        visited = visited.saturating_add(1);
        if is_inert_subtree(slot) {
            continue;
        }
        match &slot.kind {
            NodeKind::Text(text) => out.push_str(text),
            NodeKind::Element { .. } | NodeKind::Document | NodeKind::ShadowRoot(_) => {
                for &child in slot.children.iter().rev() {
                    stack.push(child);
                }
            }
            NodeKind::Comment(_) => {}
        }
    }
    out
}

fn should_emit_slot(slot: &NodeSlot) -> bool {
    match &slot.kind {
        NodeKind::Document => true,
        NodeKind::Element { tag } => !matches!(tag.as_str(), "script" | "style" | "meta"),
        NodeKind::ShadowRoot(_) => false,
        NodeKind::Text(text) => !text.trim().is_empty(),
        NodeKind::Comment(_) => false,
    }
}

pub(super) fn semantic_role(slot: &NodeSlot) -> &'static str {
    match &slot.kind {
        NodeKind::Document => "document",
        NodeKind::ShadowRoot(_) => "shadow-root",
        NodeKind::Text(_) => "text",
        NodeKind::Comment(_) => "comment",
        NodeKind::Element { tag } => match tag.as_str() {
            "button" => "button",
            t if t.eq_ignore_ascii_case("input") => {
                if slot
                    .attr("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("password"))
                {
                    "password"
                } else {
                    "textbox"
                }
            }
            "textarea" => "textbox",
            "a" => "link",
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
            "table" => "table",
            "tr" => "row",
            "td" | "th" => "cell",
            "form" => "form",
            "iframe" => "iframe",
            "label" => "label",
            _ => "generic",
        },
    }
}

pub(super) fn is_sensitive_semantic_slot(slot: &NodeSlot) -> bool {
    if slot.attr("data-axp-sensitive").is_some() {
        return true;
    }
    if let Some(ac) = slot.attr("autocomplete")
        && ac.split_ascii_whitespace().any(|tok| {
            let lower = tok.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "current-password" | "new-password" | "one-time-code"
            ) || lower.starts_with("cc-")
        })
    {
        return true;
    }
    slot.tag().is_some_and(|t| t.eq_ignore_ascii_case("input"))
        && slot
            .attr("type")
            .is_some_and(|t| t.eq_ignore_ascii_case("password"))
}

/// Collect clamped layout pixel bounds for all visible sensitive semantic nodes.
pub(crate) fn collect_sensitive_wire_rects(
    dom: &SlabDom,
    layout: &LayoutTree,
    styles: &StyleMap,
    max_width: u32,
    max_height: u32,
) -> Vec<WireRect> {
    let mut rects = Vec::new();
    let mut stack = vec![dom.document_slot()];
    while let Some(slot_idx) = stack.pop() {
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if let Some(style) = styles.get(&slot_idx)
            && style.display == Display::None
        {
            continue;
        }
        if is_inert_subtree(slot) {
            continue;
        }
        let is_hidden = styles
            .get(&slot_idx)
            .is_some_and(|s| s.visibility == Visibility::Hidden);
        if !is_hidden
            && is_sensitive_semantic_slot(slot)
            && let Some([bx, by, bw, bh]) = layout.bounds(slot_idx)
            && let Some(rect) = clamp_bounds_to_wire_rect(bx, by, bw, bh, max_width, max_height)
        {
            rects.push(rect);
        }
        push_open_shadow_or_children(dom, slot, &mut stack);
    }
    rects
}

fn clamp_bounds_to_wire_rect(
    bx: f32,
    by: f32,
    bw: f32,
    bh: f32,
    max_width: u32,
    max_height: u32,
) -> Option<WireRect> {
    if !bx.is_finite() || !by.is_finite() || !bw.is_finite() || !bh.is_finite() {
        return None;
    }
    let mw = max_width as f32;
    let mh = max_height as f32;
    let x0 = bx.floor().clamp(0.0, mw);
    let y0 = by.floor().clamp(0.0, mh);
    let x1 = (bx + bw).ceil().clamp(0.0, mw);
    let y1 = (by + bh).ceil().clamp(0.0, mh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(WireRect {
        x: (x0 as u32).min(max_width),
        y: (y0 as u32).min(max_height),
        width: ((x1 - x0) as u32).min(max_width),
        height: ((y1 - y0) as u32).min(max_height),
    })
}

fn build_label_for_map(dom: &SlabDom) -> HashMap<&str, String> {
    let mut map: HashMap<&str, String> = HashMap::new();
    let mut stack = vec![dom.document_slot()];
    while let Some(slot_idx) = stack.pop() {
        let Some(slot) = dom.get(slot_idx) else {
            continue;
        };
        if matches!(slot.kind, NodeKind::ShadowRoot(ShadowMode::Closed)) {
            continue;
        }
        if slot.tag().is_some_and(|t| t.eq_ignore_ascii_case("label"))
            && let Some(for_id) = slot.attr("for")
            && !for_id.is_empty()
            && !map.contains_key(for_id)
        {
            let text = dom.text_content(slot.slot_index);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                map.insert(for_id, trimmed.to_owned());
            }
        }
        if let Some((sr_idx, ShadowMode::Open)) = dom.shadow_root(slot.slot_index) {
            stack.push(sr_idx);
        }
        for &child in slot.children.iter().rev() {
            stack.push(child);
        }
    }
    map
}

pub(super) fn accessible_label(
    dom: &SlabDom,
    slot: &NodeSlot,
    label_map: &HashMap<&str, String>,
) -> String {
    if let Some(label) = slot.attr("aria-label") {
        return label.to_owned();
    }
    if let Some(sku) = slot.attr("data-sku") {
        return sku.to_owned();
    }
    if let Some(record_id) = slot.attr("data-record-id") {
        return record_id.to_owned();
    }
    match &slot.kind {
        NodeKind::Document => document_title(dom).unwrap_or_else(|| "document".to_owned()),
        NodeKind::ShadowRoot(_) => String::new(),
        NodeKind::Text(text) => truncate_label(text.trim()),
        NodeKind::Comment(_) => String::new(),
        NodeKind::Element { tag } => {
            if matches!(tag.as_str(), "input" | "textarea" | "select" | "button")
                && let Some(id) = slot.attr("id")
                && let Some(label_text) = label_map.get(id)
            {
                return truncate_label(label_text);
            }
            if matches!(
                tag.as_str(),
                "button" | "a" | "h1" | "h2" | "h3" | "td" | "th" | "label"
            ) {
                let text = dom.text_content(slot.slot_index);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return truncate_label(trimmed);
                }
            }
            if let Some(name) = slot.attr("name") {
                return name.to_owned();
            }
            if let Some(id) = slot.attr("id") {
                return id.to_owned();
            }
            tag.clone()
        }
    }
}

fn find_child_element(dom: &SlabDom, parent_idx: u32, tag: &str) -> Option<u32> {
    dom.get(parent_idx)?.children.iter().copied().find(|&c| {
        dom.get(c)
            .and_then(NodeSlot::tag)
            .is_some_and(|t| t.eq_ignore_ascii_case(tag))
    })
}

fn document_title(dom: &SlabDom) -> Option<String> {
    let html = find_child_element(dom, dom.document_slot(), "html")?;
    let head = find_child_element(dom, html, "head")?;
    for &child in &dom.get(head)?.children {
        if dom
            .get(child)
            .and_then(NodeSlot::tag)
            .is_some_and(|t| t.eq_ignore_ascii_case("title"))
        {
            let text = dom.text_content(child);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(truncate_label(trimmed));
            }
        }
    }
    None
}

fn truncate_label(text: &str) -> String {
    const MAX_LABEL_CHARS: usize = 160;
    if text.chars().count() <= MAX_LABEL_CHARS {
        return text.to_owned();
    }
    text.chars().take(MAX_LABEL_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::parse_html_chunked;

    #[test]
    fn document_title_scopes_to_head_skips_empty_and_ignores_svg_title() {
        let svg_only = parse_html_chunked(
            "<!doctype html><html><head></head><body><svg><title>SVG Icon</title></svg></body></html>",
        );
        assert_eq!(document_title(&svg_only), None);

        let empty_then_real = parse_html_chunked(
            "<!doctype html><html><head><title>   </title><title>Real Page Title</title></head><body><svg><title>Icon</title></svg></body></html>",
        );
        assert_eq!(
            document_title(&empty_then_real).as_deref(),
            Some("Real Page Title")
        );
    }
}
