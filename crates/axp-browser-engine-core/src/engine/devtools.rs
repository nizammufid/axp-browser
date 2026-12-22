//! Live DevTools telemetry snapshot builder for [`CoreRenderer`].

use axp_browser_ipc::RendererToHost;
use axp_browser_proto::{
    DevToolsConsoleEntry, DevToolsDomNode, DevToolsPerfMetrics, DevToolsSnapshot,
    DevToolsSourceEntry, DevToolsStorageEntry, MAX_DEVTOOLS_ROWS,
};

use crate::dom::{NodeKind, SlabDom};
use crate::error::CoreEngineError;

use super::frame_state::{FrameState, normalized_origin};
use super::renderer::CoreRenderer;

const MAX_PREVIEW_CHARS: usize = 80;
const MAX_FIELD_BYTES: usize = 1024;
const MAX_DEVTOOLS_JSON_BYTES: usize = 200 * 1024;

impl CoreRenderer {
    /// Build a bounded live [`DevToolsSnapshot`] for `frame_id`.
    pub fn query_devtools(&self, frame_id: u64) -> Result<DevToolsSnapshot, CoreEngineError> {
        let frame = self
            .frames
            .get(&frame_id)
            .ok_or(CoreEngineError::UnknownFrame(frame_id))?;
        let url = truncate_field(&frame.url);
        let mut snap = DevToolsSnapshot {
            title: extract_document_title(&frame.dom).unwrap_or_else(|| url.clone()),
            url,
            perf: DevToolsPerfMetrics {
                dom_nodes: frame.dom.iter_slots().count(),
                layout_us: frame.layout_us,
                paint_us: frame.paint_us,
                script_us: frame.script_us,
                frame_bytes: frame.last_frame_bytes,
            },
            ..DevToolsSnapshot::default()
        };

        populate_dom_and_styles(frame, &mut snap);
        populate_console(frame, &mut snap);
        populate_sources(&frame.dom, &frame.url, &mut snap);
        populate_storage(self, frame, &mut snap);
        snap.push_axp_summary(format!(
            "frame={frame_id} epoch={} seq={} cursor={} nodes={}",
            frame.document_epoch, frame.mutation_seq, frame.cursor, snap.perf.dom_nodes
        ));

        Ok(snap.capped())
    }

    /// Serialize [`Self::query_devtools`] as a `RendererToHost::DevToolsSnapshot` IPC reply.
    pub(super) fn query_devtools_json(
        &self,
        frame_id: u64,
    ) -> Result<RendererToHost, CoreEngineError> {
        let snapshot = self.query_devtools(frame_id)?;
        let json = serde_json::to_string(&snapshot)
            .map_err(|err| CoreEngineError::Ipc(format!("devtools json encode failed: {err}")))?;
        let json = if json.len() <= MAX_DEVTOOLS_JSON_BYTES {
            json
        } else {
            let compact = DevToolsSnapshot {
                url: snapshot.url,
                title: snapshot.title,
                perf: snapshot.perf,
                axp_summary: vec![format!(
                    "truncated: devtools snapshot exceeded {MAX_DEVTOOLS_JSON_BYTES} bytes ({} bytes)",
                    json.len()
                )],
                ..DevToolsSnapshot::default()
            };
            serde_json::to_string(&compact).map_err(|err| {
                CoreEngineError::Ipc(format!("devtools compact json encode failed: {err}"))
            })?
        };
        Ok(RendererToHost::DevToolsSnapshot { frame_id, json })
    }
}

fn extract_document_title(dom: &SlabDom) -> Option<String> {
    for slot in dom.iter_slots() {
        if slot.tag().is_some_and(|t| t.eq_ignore_ascii_case("title")) {
            let mut text = String::new();
            for &child_idx in &slot.children {
                if let Some(child) = dom.get(child_idx)
                    && let NodeKind::Text(t) = &child.kind
                {
                    text.push_str(t);
                }
            }
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(truncate_preview(trimmed));
            }
        }
    }
    None
}

fn populate_dom_and_styles(frame: &FrameState, snap: &mut DevToolsSnapshot) {
    let mut stack: Vec<(u32, u16)> = vec![(0, 0)];
    while let Some((slot_idx, depth)) = stack.pop() {
        if snap.dom.len() >= MAX_DEVTOOLS_ROWS {
            break;
        }
        let Some(slot) = frame.dom.get(slot_idx) else {
            continue;
        };
        let (tag, text_preview) = match &slot.kind {
            NodeKind::Document => ("#document".to_owned(), String::new()),
            NodeKind::ShadowRoot(_) => ("#shadow-root".to_owned(), String::new()),
            NodeKind::Comment(c) => ("#comment".to_owned(), truncate_preview(c)),
            NodeKind::Text(t) => {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    continue;
                }
                ("#text".to_owned(), truncate_preview(trimmed))
            }
            NodeKind::Element { tag } => {
                let preview = slot
                    .attr("id")
                    .map(|id| format!("#{id}"))
                    .or_else(|| slot.attr("class").map(|c| format!(".{c}")))
                    .or_else(|| slot.value.clone())
                    .map(|s| truncate_preview(&s))
                    .unwrap_or_default();
                if let Some(style) = frame.styles.get(&slot_idx) {
                    snap.push_css_rule(format!(
                        "{tag}[{slot_idx}] {{ display: {:?}; position: {:?}; opacity: {:.2} }}",
                        style.display, style.position, style.opacity
                    ));
                }
                (tag.clone(), preview)
            }
        };
        snap.push_dom(DevToolsDomNode {
            node_id: u64::from(slot.slot_index),
            tag,
            text_preview,
            depth,
        });
        for &child in slot.children.iter().rev() {
            stack.push((child, depth.saturating_add(1)));
        }
    }
}

fn populate_console(frame: &FrameState, snap: &mut DevToolsSnapshot) {
    let max_logs = if frame.last_script_error.is_some() {
        MAX_DEVTOOLS_ROWS.saturating_sub(1)
    } else {
        MAX_DEVTOOLS_ROWS
    };
    let start = frame.console_logs.len().saturating_sub(max_logs);
    let source = Some(truncate_field(&frame.url));
    for line in frame.console_logs.iter().skip(start) {
        snap.push_console(DevToolsConsoleEntry {
            level: "log".to_owned(),
            message: truncate_field(line),
            source: source.clone(),
        });
    }
    if let Some(err) = &frame.last_script_error {
        snap.push_console(DevToolsConsoleEntry {
            level: "error".to_owned(),
            message: truncate_field(err),
            source,
        });
    }
}

fn populate_sources(dom: &SlabDom, base_url: &str, snap: &mut DevToolsSnapshot) {
    for slot in dom.iter_slots() {
        if snap.sources.len() >= MAX_DEVTOOLS_ROWS {
            break;
        }
        let Some(tag) = slot.tag() else {
            continue;
        };
        if tag.eq_ignore_ascii_case("script") {
            let (url, bytes) = match slot.attr("src") {
                Some(src) => (truncate_field(src), 0),
                None => (
                    truncate_field(&format!("{base_url}#inline-script-{}", slot.slot_index)),
                    inline_text_len(dom, &slot.children),
                ),
            };
            snap.push_source(DevToolsSourceEntry {
                url,
                kind: "js".to_owned(),
                bytes,
            });
        } else if tag.eq_ignore_ascii_case("style") {
            snap.push_source(DevToolsSourceEntry {
                url: truncate_field(&format!("{base_url}#inline-style-{}", slot.slot_index)),
                kind: "css".to_owned(),
                bytes: inline_text_len(dom, &slot.children),
            });
        } else if tag.eq_ignore_ascii_case("link")
            && slot
                .attr("rel")
                .is_some_and(|r| r.to_ascii_lowercase().contains("stylesheet"))
            && let Some(href) = slot.attr("href")
        {
            snap.push_source(DevToolsSourceEntry {
                url: truncate_field(href),
                kind: "css".to_owned(),
                bytes: 0,
            });
        }
    }
}

fn populate_storage(renderer: &CoreRenderer, frame: &FrameState, snap: &mut DevToolsSnapshot) {
    let origin = normalized_origin(&frame.url);
    if let Some(local) = renderer.local_storage_by_origin.get(&origin) {
        let mut keys: Vec<&String> = local.keys().collect();
        keys.sort_unstable();
        for key in keys {
            if let Some(val) = local.get(key) {
                snap.push_storage(DevToolsStorageEntry {
                    scope: "local".to_owned(),
                    key: truncate_field(key),
                    value_preview: truncate_preview(val),
                });
            }
        }
    }
    let mut skeys: Vec<&String> = frame.session_storage.keys().collect();
    skeys.sort_unstable();
    for key in skeys {
        if let Some(val) = frame.session_storage.get(key) {
            snap.push_storage(DevToolsStorageEntry {
                scope: "session".to_owned(),
                key: truncate_field(key),
                value_preview: truncate_preview(val),
            });
        }
    }
}

fn inline_text_len(dom: &SlabDom, children: &[u32]) -> u64 {
    children
        .iter()
        .filter_map(|&idx| dom.get(idx))
        .map(|slot| match &slot.kind {
            NodeKind::Text(t) => t.len() as u64,
            _ => 0,
        })
        .sum()
}

fn truncate_preview(input: &str) -> String {
    let mut out = String::new();
    for (i, ch) in input.chars().enumerate() {
        if i >= MAX_PREVIEW_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn truncate_field(input: &str) -> String {
    if input.len() <= MAX_FIELD_BYTES {
        return input.to_owned();
    }
    let budget = MAX_FIELD_BYTES.saturating_sub('…'.len_utf8());
    let mut end = budget;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + '…'.len_utf8());
    if let Some(prefix) = input.get(..end) {
        out.push_str(prefix);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_devtools_populates_dom_sources_storage_console_and_perf() {
        let mut renderer = CoreRenderer::new();
        let html = r#"<!doctype html>
<html>
  <head>
    <title>Telemetry Test</title>
    <style>body { color: black; }</style>
    <link rel="stylesheet" href="/assets/app.css">
    <script src="/assets/app.js"></script>
    <script>
      console.log("devtools-ready");
      localStorage.setItem("theme", "dark");
      sessionStorage.setItem("tab", "main");
    </script>
  </head>
  <body>
    <main id="root"><h1>Hello DevTools</h1></main>
  </body>
</html>"#;
        let reply = renderer
            .open_url(
                1,
                "https://example.test/page",
                Some(html),
                vec![("seed_key".to_owned(), "seed_val".to_owned())],
            )
            .expect("open_url");
        let frame_id = match reply {
            RendererToHost::Navigated { frame_id, .. } => frame_id,
            other => panic!("expected Navigated, got {other:?}"),
        };

        // The external script never arrives; the next tick runs the inline script after it.
        renderer.tick_frame(frame_id, 0).expect("tick_frame");
        let snap = renderer.query_devtools(frame_id).expect("query_devtools");
        assert_eq!(snap.url, "https://example.test/page");
        assert_eq!(snap.title, "Telemetry Test");
        assert!(snap.perf.dom_nodes > 0);
        assert!(!snap.dom.is_empty());
        assert!(!snap.css_rules.is_empty());
        assert!(snap.sources.iter().any(|s| s.url == "/assets/app.css"));
        assert!(snap.sources.iter().any(|s| s.url == "/assets/app.js"));
        assert!(
            snap.sources
                .iter()
                .any(|s| s.kind == "css" && s.url.contains("#inline-style-"))
        );
        assert!(
            snap.sources
                .iter()
                .any(|s| s.kind == "js" && s.url.contains("#inline-script-"))
        );
        assert!(
            snap.storage
                .iter()
                .any(|e| e.scope == "local" && e.key == "theme" && e.value_preview == "dark")
        );
        assert!(
            snap.storage.iter().any(|e| e.scope == "local"
                && e.key == "seed_key"
                && e.value_preview == "seed_val")
        );
        assert!(
            snap.storage
                .iter()
                .any(|e| e.scope == "session" && e.key == "tab" && e.value_preview == "main")
        );
        assert!(
            snap.console
                .iter()
                .any(|c| c.level == "log" && c.message.contains("devtools-ready"))
        );
        assert!(!snap.axp_summary.is_empty());
    }
}
