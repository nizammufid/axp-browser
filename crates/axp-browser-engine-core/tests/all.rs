//! Consolidated integration test suite for `axp-browser-engine-core`.

mod web_parity;
mod wpt_subset;

use std::fmt::Write as _;

use axp_browser_engine_core::{
    Color, ColorScheme, CoreEngineError, CoreRenderer, Display, FindQuery, HTML_CHUNK_BYTES,
    HitTestOutcome, JsLimits, MediaEnv, NO_NODE, NodeKind, SlabDom, Viewport, compute_layout,
    compute_styles, compute_styles_with_media, execute_document_scripts, find_nodes,
    find_wire_refs_with_layout, parse_html_chunked, project_snapshot, project_snapshot_with_layout,
    utf8_to_utf16_offset, utf16_to_utf8_offset,
};
use axp_browser_ipc::{
    FramedTransport, HostToRenderer, MAX_NODES_PER_PATCH, MAX_TREE_DEPTH, RendererToHost,
    WireActionOp, WireObservation, WireRequest, check_patch_limits,
};

fn build_b01_html(rows: usize) -> String {
    let mut html = String::with_capacity(rows * 96);
    html.push_str("<!doctype html><html><body><table id=\"catalog\"><tbody>");
    for idx in 0..rows {
        let sku = if idx == 9_750 {
            "P-104".to_owned()
        } else {
            format!("SKU-{idx:05}")
        };
        let _ = write!(
            html,
            "<tr data-row=\"{idx}\" data-sku=\"{sku}\"><td>{idx}</td><td>{sku}</td><td>Part {idx}</td><td>$123.45</td></tr>"
        );
    }
    html.push_str("</tbody></table></body></html>");
    html
}

#[test]
fn chunked_parse_handles_10000_row_catalog_and_bounded_projection() {
    let html = build_b01_html(10_000);
    assert!(html.len() > HTML_CHUNK_BYTES * 8);

    let dom = parse_html_chunked(&html);
    assert!(dom.len() > 50_000);

    let patch = project_snapshot(&dom, 1, 1, 1, 1, 1, 10_000);
    assert_eq!(patch.nodes.len(), MAX_NODES_PER_PATCH);
    assert!(check_patch_limits(&patch).is_ok());

    let page = find_nodes(
        &dom,
        &FindQuery {
            role: Some("row".to_owned()),
            name: Some("P-104".to_owned()),
            text: None,
            limit: 10,
            cursor: 0,
        },
    );
    assert_eq!(page.matches.len(), 1);
    assert_eq!(page.matches[0].label, "P-104");
    assert_eq!(page.next_cursor, None);
}

#[test]
fn projection_respects_max_tree_depth() {
    let mut html = String::from("<!doctype html><html><body>");
    for _ in 0..(MAX_TREE_DEPTH + 40) {
        html.push_str("<div>");
    }
    html.push_str("leaf");
    for _ in 0..(MAX_TREE_DEPTH + 40) {
        html.push_str("</div>");
    }
    html.push_str("</body></html>");

    let dom = parse_html_chunked(&html);
    let patch = project_snapshot(&dom, 1, 1, 1, 1, 1, 4_096);
    assert!(check_patch_limits(&patch).is_ok());
}

#[test]
fn paged_find_iterates_cleanly() {
    let html = "<!doctype html><html><body>\
        <button>Download STEP</button>\
        <button>Download STEP</button>\
        <button>Download STEP</button>\
        </body></html>";
    let dom = parse_html_chunked(html);

    let page1 = find_nodes(
        &dom,
        &FindQuery {
            role: Some("button".to_owned()),
            name: Some("download step".to_owned()),
            text: None,
            limit: 2,
            cursor: 0,
        },
    );
    assert_eq!(page1.matches.len(), 2);
    assert_eq!(page1.next_cursor, Some(2));

    let page2 = find_nodes(
        &dom,
        &FindQuery {
            role: Some("button".to_owned()),
            name: Some("download step".to_owned()),
            text: None,
            limit: 2,
            cursor: 2,
        },
    );
    assert_eq!(page2.matches.len(), 1);
    assert_eq!(page2.next_cursor, None);
}

#[test]
fn generational_slot_reuse_rejects_stale_generation() {
    let mut dom = SlabDom::new();
    let doc = dom.document_slot();
    let first = dom.alloc_slot(
        NodeKind::Element {
            tag: "div".to_owned(),
        },
        Vec::new(),
    );
    dom.append_child(doc, first);
    let first_gen = dom.get(first).map_or(0, |s| s.generation);
    assert_eq!(first_gen, 1);

    let removed = dom.remove_subtree(first);
    assert_eq!(removed, 1);
    assert!(dom.get_checked(first, first_gen).is_none());

    let reused = dom.alloc_slot(
        NodeKind::Element {
            tag: "span".to_owned(),
        },
        Vec::new(),
    );
    assert_eq!(reused, first);
    let second_gen = dom.get(reused).map_or(0, |s| s.generation);
    assert_eq!(second_gen, 2);
    assert!(dom.get_checked(first, first_gen).is_none());
    assert!(dom.get_checked(reused, second_gen).is_some());
}

#[test]
fn utf16_utf8_offset_mapping_handles_multibyte_and_surrogates() {
    let text = "Pembekal — 😀 lulus";
    assert_eq!(utf16_to_utf8_offset(text, 0), Some(0));
    assert_eq!(utf8_to_utf16_offset(text, 0), Some(0));

    let em_dash_byte = text.find('—').unwrap_or(0);
    let em_dash_u16 = utf8_to_utf16_offset(text, em_dash_byte);
    assert_eq!(em_dash_u16, Some(9));
    assert_eq!(utf16_to_utf8_offset(text, 9), Some(em_dash_byte));

    let emoji_byte = text.find('😀').unwrap_or(0);
    let emoji_u16 = utf8_to_utf16_offset(text, emoji_byte).unwrap_or(0);
    assert_eq!(utf16_to_utf8_offset(text, emoji_u16), Some(emoji_byte));
    // Splitting the surrogate pair must return None.
    assert_eq!(utf16_to_utf8_offset(text, emoji_u16 + 1), None);
    assert_eq!(
        utf16_to_utf8_offset(text, emoji_u16 + 2),
        Some(emoji_byte + 4)
    );
    // Splitting a UTF-8 byte sequence must return None.
    assert_eq!(utf8_to_utf16_offset(text, em_dash_byte + 1), None);
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const B03_TEST_HTML: &str = "<!doctype html><html><body>\
    <form id=\"supplier-form\">\
    <input id=\"supplier-name\" name=\"supplier_name\" type=\"text\">\
    <button type=\"submit\">Submit</button>\
    </form></body></html>";

async fn setup_renderer_with_form() -> TestResult<(
    FramedTransport,
    tokio::task::JoinHandle<(
        Result<(), axp_browser_engine_core::CoreEngineError>,
        CoreRenderer,
    )>,
    axp_browser_ipc::WireNodeRef,
)> {
    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task = tokio::spawn(async move {
        let res = renderer.serve_loop(renderer_tx, "test-build").await;
        (res, renderer)
    });

    host_tx.handshake_host("test-build").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "http://127.0.0.1/b03".to_owned(),
                html: Some(B03_TEST_HTML.to_owned()),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Find {
                frame_id,
                query: "supplier_name".to_owned(),
                limit: 4,
            },
        })
        .await?;
    let target = match host_tx.recv_response().await?.reply {
        RendererToHost::FindResult { matches, .. } => matches
            .first()
            .copied()
            .ok_or("supplier_name input not found")?,
        other => return Err(format!("unexpected Find reply: {other:?}").into()),
    };

    Ok((host_tx, renderer_task, target))
}

#[tokio::test]
async fn core_renderer_serve_loop_enforces_b11_fence() -> TestResult {
    let (mut host_tx, renderer_task, target) = setup_renderer_with_form().await?;

    host_tx
        .send_request(&WireRequest {
            request_id: 3,
            command: HostToRenderer::PushControlGeneration {
                control_generation: 5,
            },
        })
        .await?;
    assert_eq!(
        host_tx.recv_response().await?.reply,
        RendererToHost::ControlGenAck {
            control_generation: 5
        }
    );

    host_tx
        .send_request(&WireRequest {
            request_id: 4,
            command: HostToRenderer::Act {
                frame_id: target.frame_id,
                origin_id: target.origin_id,
                document_epoch: target.document_epoch,
                control_generation: 4,
                slot_index: target.slot_index,
                slot_generation: target.slot_generation,
                op: WireActionOp::InputText {
                    text: "stale".to_owned(),
                },
            },
        })
        .await?;
    assert!(matches!(
        host_tx.recv_response().await?.reply,
        RendererToHost::Error { code: 1, .. }
    ));

    drop(host_tx);
    let (serve_res, _renderer) = renderer_task.await?;
    assert!(serve_res.is_ok());
    Ok(())
}

#[tokio::test]
async fn core_renderer_serve_loop_records_ime_sequence() -> TestResult {
    let (mut host_tx, renderer_task, target) = setup_renderer_with_form().await?;

    host_tx
        .send_request(&WireRequest {
            request_id: 3,
            command: HostToRenderer::Act {
                frame_id: target.frame_id,
                origin_id: target.origin_id,
                document_epoch: target.document_epoch,
                control_generation: 0,
                slot_index: target.slot_index,
                slot_generation: target.slot_generation,
                op: WireActionOp::InputText {
                    text: "Pembekal Ketepatan".to_owned(),
                },
            },
        })
        .await?;
    assert!(matches!(
        host_tx.recv_response().await?.reply,
        RendererToHost::ActionOutcome { applied: true, .. }
    ));

    drop(host_tx);
    let (serve_res, renderer) = renderer_task.await?;
    assert!(serve_res.is_ok());

    let events = renderer
        .ime_events(target.frame_id)
        .ok_or("missing IME events")?;
    let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        types,
        vec![
            "compositionstart",
            "beforeinput",
            "compositionupdate",
            "input",
            "compositionend",
        ]
    );

    Ok(())
}

fn find_slot_by_id(dom: &SlabDom, target_id: &str) -> Option<u32> {
    dom.iter_slots()
        .find(|slot| slot.attr("id") == Some(target_id))
        .map(|slot| slot.slot_index)
}

#[test]
fn css_cascade_specificity_inline_override_and_display_none_pruning() {
    let html = r#"<!doctype html><html><head><style>
        div { background: red; display: block; }
        .card { background: green; }
        #hero { background: blue; width: 240px; height: 80px; }
        .hidden-box { display: none; }
        .parent .child { opacity: 0.5; }
    </style></head><body>
        <div id="hero" class="card" style="background: yellow;">Hero</div>
        <div id="plain" class="card">Plain</div>
        <div id="gone" class="hidden-box"><button id="secret-btn">Hidden</button></div>
        <div class="parent"><span id="nested" class="child">Nested</span></div>
    </body></html>"#;

    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let layout = compute_layout(&dom, &styles, Viewport::default());

    let hero = find_slot_by_id(&dom, "hero").unwrap_or(0);
    let plain = find_slot_by_id(&dom, "plain").unwrap_or(0);
    let gone = find_slot_by_id(&dom, "gone").unwrap_or(0);
    let secret_btn = find_slot_by_id(&dom, "secret-btn").unwrap_or(0);
    let nested = find_slot_by_id(&dom, "nested").unwrap_or(0);

    // Inline style overrides #id > .class > tag.
    assert_eq!(
        styles.get(&hero).and_then(|s| s.background),
        Some(Color {
            r: 255,
            g: 255,
            b: 0,
            a: 255
        })
    );
    assert_eq!(
        styles.get(&plain).and_then(|s| s.background),
        Some(Color {
            r: 0,
            g: 128,
            b: 0,
            a: 255
        })
    );
    assert_eq!(styles.get(&nested).map(|s| s.opacity), Some(0.5));
    assert_eq!(styles.get(&gone).map(|s| s.display), Some(Display::None));
    assert!(!layout.is_rendered(gone));
    assert!(!layout.is_rendered(secret_btn));

    let patch = project_snapshot_with_layout(&dom, &layout, &styles, 1, 1, 1, 1, 1, 100);
    assert!(!patch.nodes.iter().any(|n| n.slot_index == gone));
    assert!(!patch.nodes.iter().any(|n| n.slot_index == secret_btn));
    assert!(find_wire_refs_with_layout(&dom, &styles, 1, 1, 1, "Hidden", 10).is_empty());
}

#[test]
fn sticky_header_clamps_on_scroll_and_emits_bounded_geometry_deltas() {
    let html = r#"<!doctype html><html><head><style>
        #spacer { height: 120px; }
        #bar { position: sticky; top: 10px; height: 40px; }
    </style></head><body>
        <div id="spacer"></div>
        <div id="bar">Header</div>
    </body></html>"#;

    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let bar = find_slot_by_id(&dom, "bar").unwrap_or(0);

    let layout_top = compute_layout(&dom, &styles, Viewport::default());
    let y0 = layout_top.bounds(bar).map_or(0.0, |b| b[1]);
    assert!((y0 - 120.0).abs() < 0.01);

    let scrolled_vp = Viewport {
        width: 1280.0,
        height: 720.0,
        scroll_x: 0.0,
        scroll_y: 300.0,
    };
    let layout_scrolled = compute_layout(&dom, &styles, scrolled_vp);
    let y1 = layout_scrolled.bounds(bar).map_or(0.0, |b| b[1]);
    assert!((y1 - 310.0).abs() < 0.01);

    let deltas = layout_scrolled.geometry_scroll_deltas(0.0, 300.0);
    assert!(!deltas.is_empty());
    assert!(deltas.len() <= MAX_NODES_PER_PATCH);
    assert!(
        deltas
            .iter()
            .any(|d| d.slot_index == bar && (d.scroll_y - 300.0).abs() < 0.01)
    );
}

#[test]
fn render_rgba_redacts_password_and_text_security_fields() {
    let html = r#"<!doctype html><html><head><style>
        #pw { position: absolute; left: 0px; top: 0px; width: 100px; height: 40px; background: red; }
        #pin { position: absolute; left: 0px; top: 60px; width: 100px; height: 40px; background: green; -webkit-text-security: disc; }
        #plain { position: absolute; left: 0px; top: 120px; width: 100px; height: 40px; background: blue; }
    </style></head><body>
        <input id="pw" type="password">
        <input id="pin" type="text">
        <div id="plain"></div>
    </body></html>"#;

    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let layout = compute_layout(&dom, &styles, Viewport::default());

    let (w, h, rgba) = layout.render_rgba(128, 72);
    assert_eq!((w, h), (128, 72));

    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * w + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    };
    // y=20 -> doc y~200; scale is 0.1 so doc (50,20)->px (5,2), (50,80)->px (5,8), (50,140)->px (5,14).
    assert_eq!(pixel(5, 2), [0x18, 0x18, 0x18, 0xFF]);
    assert_eq!(pixel(5, 8), [0x18, 0x18, 0x18, 0xFF]);
    assert_eq!(pixel(5, 14), [0, 0, 255, 255]);
}

#[test]
fn inert_subtree_blocks_hit_test_point() {
    let html = r#"<!doctype html><html><head><style>
        #btn { position: absolute; left: 10px; top: 10px; width: 100px; height: 40px; }
    </style></head><body>
        <div inert><button id="btn">Blocked</button></div>
    </body></html>"#;
    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let layout = compute_layout(&dom, &styles, Viewport::default());
    let btn = find_slot_by_id(&dom, "btn").unwrap_or(0);
    assert!(matches!(
        layout.hit_test_point(20.0, 20.0),
        HitTestOutcome::BlockedByInert { slot_index } if slot_index == btn
    ));
}

#[tokio::test]
async fn core_renderer_blocks_b07_modal_and_overlay_click_through() -> TestResult {
    let html = r#"<!doctype html><html><head><style>
        #under-btn { position: absolute; left: 0px; top: 0px; width: 200px; height: 60px; }
        #overlay { position: absolute; left: 0px; top: 0px; width: 200px; height: 60px; z-index: 50; background: black; }
    </style></head><body>
        <button id="under-btn">Pay</button>
        <div id="overlay"></div>
    </body></html>"#;
    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task = tokio::spawn(async move {
        let res = renderer.serve_loop(renderer_tx, "test-build").await;
        (res, renderer)
    });

    host_tx.handshake_host("test-build").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "http://127.0.0.1/overlay".to_owned(),
                html: Some(html.to_owned()),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Find {
                frame_id,
                query: "under-btn".to_owned(),
                limit: 2,
            },
        })
        .await?;
    let target = match host_tx.recv_response().await?.reply {
        RendererToHost::FindResult { matches, .. } => {
            matches.first().copied().ok_or("under-btn not found")?
        }
        other => return Err(format!("unexpected Find reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 3,
            command: HostToRenderer::Act {
                frame_id: target.frame_id,
                origin_id: target.origin_id,
                document_epoch: target.document_epoch,
                control_generation: 0,
                slot_index: target.slot_index,
                slot_generation: target.slot_generation,
                op: WireActionOp::Activate,
            },
        })
        .await?;
    assert!(matches!(
        host_tx.recv_response().await?.reply,
        RendererToHost::ActionOutcome { applied: false, .. }
    ));

    // Verify Observe emits geometry_scroll_deltas.
    host_tx
        .send_request(&WireRequest {
            request_id: 4,
            command: HostToRenderer::Observe {
                frame_id,
                since_cursor: None,
                max_nodes: 64,
            },
        })
        .await?;
    match host_tx.recv_response().await?.reply {
        RendererToHost::Observation(WireObservation::Patch(patch)) => {
            assert!(!patch.geometry_scroll_deltas.is_empty());
            assert!(check_patch_limits(&patch).is_ok());
        }
        other => return Err(format!("unexpected Observe reply: {other:?}").into()),
    }

    drop(host_tx);
    let (serve_res, _) = renderer_task.await?;
    assert!(serve_res.is_ok());
    Ok(())
}

#[tokio::test]
async fn core_renderer_blocks_activation_behind_open_dialog() -> TestResult {
    let html = r#"<!doctype html><html><head><style>
        #behind { position: absolute; left: 20px; top: 20px; width: 120px; height: 40px; }
    </style></head><body>
        <button id="behind">Behind</button>
        <dialog open><p>Confirm</p></dialog>
    </body></html>"#;
    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task = tokio::spawn(async move {
        let res = renderer.serve_loop(renderer_tx, "test-build").await;
        (res, renderer)
    });

    host_tx.handshake_host("test-build").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "http://127.0.0.1/dialog".to_owned(),
                html: Some(html.to_owned()),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Find {
                frame_id,
                query: "behind".to_owned(),
                limit: 2,
            },
        })
        .await?;
    let target = match host_tx.recv_response().await?.reply {
        RendererToHost::FindResult { matches, .. } => {
            matches.first().copied().ok_or("behind button not found")?
        }
        other => return Err(format!("unexpected Find reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 3,
            command: HostToRenderer::Act {
                frame_id: target.frame_id,
                origin_id: target.origin_id,
                document_epoch: target.document_epoch,
                control_generation: 0,
                slot_index: target.slot_index,
                slot_generation: target.slot_generation,
                op: WireActionOp::Activate,
            },
        })
        .await?;
    assert!(matches!(
        host_tx.recv_response().await?.reply,
        RendererToHost::ActionOutcome { applied: false, .. }
    ));

    drop(host_tx);
    let (serve_res, _) = renderer_task.await?;
    assert!(serve_res.is_ok());
    Ok(())
}

#[tokio::test]
async fn inline_script_mutates_dom_and_scroll_in_observe_and_layout() -> TestResult {
    let html = r#"<!doctype html><html><head><title>Initial</title></head><body>
        <div id="status">pending</div>
        <script type="application/json">{"ignored": true}</script>
        <script src="/external.js"></script>
        <script>
            const el = document.getElementById("status");
            el.setText("ready");
            el.setAttribute("data-state", "ok");
            window.scrollTo(0, 240);
            console.log("script done");
            const badge = document.createElement("span");
            badge.setAttribute("id", "badge");
            badge.textContent = "live";
            document.body.appendChild(badge);
        </script>
    </body></html>"#;

    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task = tokio::spawn(async move {
        let res = renderer.serve_loop(renderer_tx, "test-build").await;
        (res, renderer)
    });

    host_tx.handshake_host("test-build").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "http://127.0.0.1/scripted".to_owned(),
                html: Some(html.to_owned()),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    // The external script never arrives; the next tick runs the inline script after it.
    host_tx
        .send_request(&WireRequest {
            request_id: 20,
            command: HostToRenderer::TickFrame {
                frame_id,
                advance_ms: 0,
            },
        })
        .await?;
    host_tx.recv_response().await?;

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Observe {
                frame_id,
                since_cursor: None,
                max_nodes: 64,
            },
        })
        .await?;
    match host_tx.recv_response().await?.reply {
        RendererToHost::Observation(WireObservation::Patch(patch)) => {
            assert!(patch.nodes.iter().any(|n| n.label.contains("ready")));
            assert!(
                patch
                    .geometry_scroll_deltas
                    .iter()
                    .any(|d| (d.scroll_y - 240.0).abs() < 0.01)
            );
        }
        other => return Err(format!("unexpected Observe reply: {other:?}").into()),
    }

    drop(host_tx);
    let (serve_res, mut renderer) = renderer_task.await?;
    assert!(serve_res.is_ok());

    let dom = renderer.dom(frame_id).ok_or("missing DOM")?;
    let status = find_slot_by_id(dom, "status").ok_or("missing status node")?;
    assert_eq!(dom.text_content(status), "ready");
    assert_eq!(dom.attr(status, "data-state"), Some("ok"));
    let badge = find_slot_by_id(dom, "badge").ok_or("missing dynamically appended badge")?;
    assert_eq!(dom.text_content(badge), "live");
    assert!(
        renderer
            .layout(frame_id)
            .is_some_and(|l| l.is_rendered(badge))
    );
    assert_eq!(renderer.last_script_error(frame_id), None);

    let eval_out = renderer.eval_script(
        frame_id,
        "document.querySelector('#status').setText('updated'); console.log('ok');",
    )?;
    assert_eq!(eval_out.scripts_executed, 1);
    assert!(eval_out.dom_mutated);
    assert_eq!(eval_out.console_logs, vec!["ok".to_owned()]);
    let dom_after = renderer.dom(frame_id).ok_or("missing DOM after eval")?;
    assert_eq!(dom_after.text_content(status), "updated");

    Ok(())
}

#[test]
fn hostile_infinite_loop_aborts_cleanly_at_iteration_limit() {
    let html = "<!doctype html><html><body><script>while (true) {}</script></body></html>";
    let mut dom = parse_html_chunked(html);
    let err = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(matches!(err, Err(CoreEngineError::Script(_))));
}

#[test]
fn hostile_recursion_aborts_cleanly_at_recursion_limit() {
    let html = "<!doctype html><html><body><script>function f() { return f() + 1; } f();</script></body></html>";
    let mut dom = parse_html_chunked(html);
    let err = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(matches!(err, Err(CoreEngineError::Script(_))));
}

#[test]
fn dom_bridge_rejects_forged_stale_and_cyclic_handles() {
    let html = "<!doctype html><html><body><div id=\"parent\"><span id=\"child\">hi</span></div></body></html>";
    let mut dom = parse_html_chunked(html);

    let forged = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><script>\
            const real = document.getElementById('child');\
            real.setText.call({ _slot: 0 }, 'pwn');\
            </script><span id=\"child\">hi</span></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(forged, Err(CoreEngineError::Script(_))));

    let detached = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><div id=\"d\">x</div><script>\
            const el = document.getElementById('d');\
            el.remove();\
            el.setText('after-remove');\
            console.log(el.parentNode === null, document.getElementById('d') === null, el.textContent);\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(detached.is_ok());
    assert_eq!(
        detached.unwrap_or_default().console_logs,
        vec!["true true after-remove".to_owned()]
    );

    let self_cycle = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><div id=\"p\"></div><script>\
            const p = document.getElementById('p');\
            p.appendChild(p);\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(self_cycle, Err(CoreEngineError::Script(_))));

    let ancestor_cycle = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><div id=\"p\"><span id=\"c\"></span></div><script>\
            const p = document.getElementById('p');\
            const c = document.getElementById('c');\
            c.appendChild(p);\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(ancestor_cycle, Err(CoreEngineError::Script(_))));

    let _ = &mut dom;
}

#[test]
fn add_event_listener_and_click_mutate_dom_without_reentrancy_error() {
    let html = "<!doctype html><html><body>\
        <button id=\"btn\">go</button><div id=\"out\">idle</div>\
        <script>\
            const btn = document.getElementById('btn');\
            const out = document.getElementById('out');\
            btn.addEventListener('click', function () { out.setText('clicked'); });\
            btn.click();\
        </script></body></html>";
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let out = find_slot_by_id(&dom, "out").unwrap_or(0);
    assert_eq!(dom.text_content(out), "clicked");
}

#[tokio::test]
async fn core_renderer_recovers_from_partial_script_error_and_refreshes_layout() -> TestResult {
    let html = r#"<!doctype html><html><body>
        <div id="status">initial</div>
        <script>
            document.getElementById('status').setText('partial-ok');
            window.scrollTo(0, 120);
            throw new Error('boom');
        </script>
    </body></html>"#;

    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task = tokio::spawn(async move {
        let res = renderer.serve_loop(renderer_tx, "test-build").await;
        (res, renderer)
    });

    host_tx.handshake_host("test-build").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "http://127.0.0.1/partial-err".to_owned(),
                html: Some(html.to_owned()),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Observe {
                frame_id,
                since_cursor: None,
                max_nodes: 64,
            },
        })
        .await?;
    match host_tx.recv_response().await?.reply {
        RendererToHost::Observation(WireObservation::Patch(patch)) => {
            assert!(patch.nodes.iter().any(|n| n.label.contains("partial-ok")));
            assert!(
                patch
                    .geometry_scroll_deltas
                    .iter()
                    .any(|d| (d.scroll_y - 120.0).abs() < 0.01)
            );
        }
        other => return Err(format!("unexpected Observe reply: {other:?}").into()),
    }

    drop(host_tx);
    let (serve_res, mut renderer) = renderer_task.await?;
    assert!(serve_res.is_ok());
    assert!(
        renderer
            .last_script_error(frame_id)
            .is_some_and(|e| e.contains("boom"))
    );

    let eval_res = renderer.eval_script(
        frame_id,
        "document.getElementById('status').setText('recovered'); throw new Error('second');",
    );
    assert!(matches!(eval_res, Err(CoreEngineError::Script(_))));
    let dom = renderer.dom(frame_id).ok_or("missing DOM")?;
    let status = find_slot_by_id(dom, "status").ok_or("missing status node")?;
    assert_eq!(dom.text_content(status), "recovered");

    Ok(())
}

fn build_m6_cycle_html(rows: usize) -> String {
    let mut html = String::with_capacity(rows * 96 + 512);
    html.push_str(
        "<!doctype html><html><head><style>\
        table { width: 100%; border-collapse: collapse; }\
        tr { display: block; height: 24px; }\
        .alt { background: #f0f0f0; }\
        </style></head><body><table id=\"t\"><tbody>",
    );
    for idx in 0..rows {
        let cls = if idx % 2 == 0 { "alt" } else { "row" };
        let _ = write!(
            html,
            "<tr class=\"{cls}\"><td>{idx}</td><td>Item-{idx}</td></tr>"
        );
    }
    html.push_str(
        "</tbody></table>\
        <script>\
        const t = document.getElementById('t');\
        if (t) { t.setAttribute('data-ready', '1'); }\
        </script></body></html>",
    );
    html
}

#[cfg(target_os = "linux")]
fn read_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

#[tokio::test]
async fn m6_100_cycle_open_observe_close_reclaims_memory() -> TestResult {
    let html = build_m6_cycle_html(1_000);
    let mut renderer = CoreRenderer::new();

    #[cfg(target_os = "linux")]
    let mut rss_at_15: Option<u64> = None;
    #[cfg(target_os = "linux")]
    let mut rss_at_100: Option<u64> = None;

    for cycle in 1..=100u64 {
        let frame_id = match renderer
            .handle_command(HostToRenderer::OpenUrl {
                tab_id: cycle,
                url: format!("http://127.0.0.1/cycle/{cycle}"),
                html: Some(html.clone()),
                local_storage_seed: Vec::new(),
            })
            .await
        {
            RendererToHost::Navigated { frame_id, .. } => frame_id,
            other => {
                return Err(format!("cycle {cycle} unexpected OpenUrl reply: {other:?}").into());
            }
        };

        assert_eq!(renderer.active_frame_count(), 1);

        match renderer
            .handle_command(HostToRenderer::Observe {
                frame_id,
                since_cursor: None,
                max_nodes: 256,
            })
            .await
        {
            RendererToHost::Observation(WireObservation::Patch(patch)) => {
                assert!(!patch.nodes.is_empty());
                assert!(check_patch_limits(&patch).is_ok());
            }
            other => {
                return Err(format!("cycle {cycle} unexpected Observe reply: {other:?}").into());
            }
        }

        match renderer
            .handle_command(HostToRenderer::Close { tab_id: cycle })
            .await
        {
            RendererToHost::Closed { tab_id } => assert_eq!(tab_id, cycle),
            other => return Err(format!("cycle {cycle} unexpected Close reply: {other:?}").into()),
        }

        assert_eq!(
            renderer.active_frame_count(),
            0,
            "active frames leaked after close at cycle {cycle}"
        );

        #[cfg(target_os = "linux")]
        {
            if cycle == 15 {
                rss_at_15 = read_rss_bytes();
            } else if cycle == 100 {
                rss_at_100 = read_rss_bytes();
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let start = rss_at_15.ok_or("failed to read /proc/self/status VmRSS at cycle 15")?;
        let end = rss_at_100.ok_or("failed to read /proc/self/status VmRSS at cycle 100")?;
        let delta = end.saturating_sub(start);
        const MAX_RSS_DELTA_BYTES: u64 = 32 * 1024 * 1024;
        assert!(
            delta < MAX_RSS_DELTA_BYTES,
            "RSS grew by {delta} bytes between cycle 15 ({start}) and cycle 100 ({end})"
        );
    }

    Ok(())
}

#[test]
fn query_selector_all_matches_id_class_tag_and_attr() {
    let html = r#"<!doctype html><html><body>
        <div id="hero" class="card featured" data-part="P-104">Hero</div>
        <div class="card" data-part="P-200">Other</div>
        <span class="badge">B1</span>
        <span class="badge">B2</span>
        <script>
            const byId = document.querySelectorAll('#hero');
            const byClass = document.querySelectorAll('.card');
            const byTag = document.querySelectorAll('span');
            const byAttr = document.querySelectorAll('[data-part="P-104"]');
            const byAttrName = document.querySelectorAll('[data-part]');
            console.log(byId.length, byClass.length, byTag.length, byAttr.length, byAttrName.length);
            byAttr[0].setAttribute('data-hit', 'yes');
            const q = document.querySelector('[data-part="P-104"]');
            q.setAttribute('data-q', 'ok');
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(outcome.console_logs, vec!["1 2 2 1 2".to_owned()]);
    let hero = find_slot_by_id(&dom, "hero").unwrap_or(0);
    assert_eq!(dom.attr(hero, "data-hit"), Some("yes"));
    assert_eq!(dom.attr(hero, "data-q"), Some("ok"));
}

#[test]
fn class_list_remove_attribute_and_remove_enforce_live_handles() {
    let html = r#"<!doctype html><html><body>
        <div id="box" class="alpha beta" data-temp="1">Box</div>
        <div id="victim">Gone</div>
        <script>
            const box = document.getElementById('box');
            box.classList.add('gamma');
            box.classList.add('alpha');
            box.classList.remove('beta');
            const t1 = box.classList.toggle('delta');
            const t2 = box.classList.toggle('delta');
            const c1 = box.classList.contains('gamma');
            const c2 = box.classList.contains('beta');
            box.removeAttribute('data-temp');
            console.log(t1, t2, c1, c2);
            const victim = document.getElementById('victim');
            victim.remove();
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert!(outcome.dom_mutated);
    assert_eq!(
        outcome.console_logs,
        vec!["true false true false".to_owned()]
    );
    let box_slot = find_slot_by_id(&dom, "box").unwrap_or(0);
    assert_eq!(dom.attr(box_slot, "class"), Some("alpha gamma"));
    assert_eq!(dom.attr(box_slot, "data-temp"), None);
    let victim_slot = find_slot_by_id(&dom, "victim").unwrap_or(0);
    assert_eq!(dom.get(victim_slot).map(|s| s.parent), Some(NO_NODE));

    let detached_class_list = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><div id=\"x\">x</div><script>\
            const x = document.getElementById('x');\
            const cl = x.classList;\
            x.remove();\
            cl.add('kept');\
            console.log(x.parentNode === null, cl.contains('kept'));\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(detached_class_list.is_ok());
    assert_eq!(
        detached_class_list.unwrap_or_default().console_logs,
        vec!["true true".to_owned()]
    );
}

#[test]
fn history_push_replace_state_and_cross_origin_rejection() {
    let html = r#"<!doctype html><html><body><script>
        window.history.pushState(null, '', '/items/10');
        history.pushState(null, '', '/items/20?tab=spec');
        console.log(location.pathname);
        history.replaceState(null, '', '/items/20/edit');
        console.log(window.location.pathname);
    </script></body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(outcome.last_url.as_deref(), Some("/items/20/edit"));
    assert_eq!(
        outcome.history_entries,
        vec!["/items/10".to_owned(), "/items/20/edit".to_owned()]
    );
    assert_eq!(
        outcome.console_logs,
        vec!["/items/20".to_owned(), "/items/20/edit".to_owned()]
    );

    let cross_origin = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><script>\
            history.pushState(null, '', 'https://evil.example/steal');\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(cross_origin, Err(CoreEngineError::Script(_))));

    let rejected_urls = [
        "//evil.example/x",
        " //evil.example/x",
        r"/\\evil.example/x",
        "javascript:alert(1)",
    ];
    for bad in rejected_urls {
        let html = format!(
            "<!doctype html><html><body><script>history.pushState(null, '', '{bad}');</script></body></html>"
        );
        let res = execute_document_scripts(&mut parse_html_chunked(&html), JsLimits::default());
        assert!(
            matches!(res, Err(CoreEngineError::Script(_))),
            "expected history.pushState to reject {bad:?}"
        );
    }

    let oversized = format!("/{}", "a".repeat(2_050));
    let oversized_html = format!(
        "<!doctype html><html><body><script>history.pushState(null, '', '{oversized}');</script></body></html>"
    );
    let oversized_res = execute_document_scripts(
        &mut parse_html_chunked(&oversized_html),
        JsLimits::default(),
    );
    assert!(matches!(oversized_res, Err(CoreEngineError::Script(_))));
}

#[test]
fn set_timeout_clear_timeout_drains_in_order_and_respects_cap() {
    let html = r#"<!doctype html><html><body><div id="out">init</div><script>
        const out = document.getElementById('out');
        const log = [];
        setTimeout(function () {
            log.push('slow');
            out.setText(log.join(','));
        }, 50);
        const cancelled = setTimeout(function () {
            log.push('cancelled');
        }, 1);
        setTimeout(function () {
            log.push('fast-1');
        }, 10);
        setTimeout(function () {
            log.push('fast-2');
        }, 10);
        clearTimeout(cancelled);
    </script></body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let out = find_slot_by_id(&dom, "out").unwrap_or(0);
    assert_eq!(dom.text_content(out), "fast-1,fast-2,slow");

    let limits = JsLimits {
        max_timers: 2,
        ..JsLimits::default()
    };
    let capped = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body><script>\
            setTimeout(function () {}, 1);\
            setTimeout(function () {}, 2);\
            setTimeout(function () {}, 3);\
            </script></body></html>",
        ),
        limits,
    );
    assert!(matches!(capped, Err(CoreEngineError::Script(_))));
}

#[test]
fn create_text_node_traversal_and_id_reflection() {
    let html = r#"<!doctype html><html><body>
        <div id="wrap"><span id="first">A</span><p>B</p></div>
        <script>
            const wrap = document.getElementById('wrap');
            const txt = document.createTextNode('hello');
            wrap.appendChild(txt);
            const first = wrap.firstElementChild;
            console.log(wrap.tagName, first.tagName, txt.tagName, first.id);
            console.log(first.parentNode.id, wrap.children.length);
            first.id = 'renamed';
            console.log(first.id, document.getElementById('renamed').tagName);
            console.log(document.body.parentNode.tagName);
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(
        outcome.console_logs,
        vec![
            "DIV SPAN  first".to_owned(),
            "wrap 2".to_owned(),
            "renamed SPAN".to_owned(),
            "HTML".to_owned(),
        ]
    );
    let wrap = find_slot_by_id(&dom, "wrap").unwrap_or(0);
    assert_eq!(dom.text_content(wrap), "ABhello");
    assert!(find_slot_by_id(&dom, "renamed").is_some());
}

#[test]
fn insert_before_orders_appends_on_null_and_rejects_invalid_targets() {
    let html = r#"<!doctype html><html><body>
        <div id="list"><span id="b">B</span></div>
        <script>
            const list = document.getElementById('list');
            const b = document.getElementById('b');
            const a = document.createElement('span');
            a.setText('A');
            list.insertBefore(a, b);
            const c = document.createElement('span');
            c.setText('C');
            list.insertBefore(c, null);
            const tags = list.children.map(function (el) { return el.getText(); });
            console.log(tags.join(','));
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(outcome.console_logs, vec!["A,B,C".to_owned()]);

    let non_child = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body>\
            <div id=\"p1\"></div><div id=\"p2\"><span id=\"other\"></span></div>\
            <script>\
            const p1 = document.getElementById('p1');\
            const other = document.getElementById('other');\
            const n = document.createElement('span');\
            p1.insertBefore(n, other);\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(non_child, Err(CoreEngineError::Script(_))));

    let cycle = execute_document_scripts(
        &mut parse_html_chunked(
            "<!doctype html><html><body>\
            <div id=\"p\"><span id=\"c\"></span></div>\
            <script>\
            const p = document.getElementById('p');\
            const c = document.getElementById('c');\
            c.insertBefore(p, null);\
            </script></body></html>",
        ),
        JsLimits::default(),
    );
    assert!(matches!(cycle, Err(CoreEngineError::Script(_))));
}

#[test]
fn form_submit_dispatches_listener_and_records_submitted_forms() {
    let html = r#"<!doctype html><html><body>
        <form id="checkout"><button type="submit">Buy</button></form>
        <div id="status">idle</div>
        <script>
            const form = document.getElementById('checkout');
            const status = document.getElementById('status');
            form.addEventListener('submit', function (ev) {
                status.setText('submitted:' + ev.type);
            });
            form.submit();
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(outcome.submitted_forms, vec!["checkout".to_owned()]);
    let status = find_slot_by_id(&dom, "status").unwrap_or(0);
    assert_eq!(dom.text_content(status), "submitted:submit");
}

#[test]
fn mutation_observer_delivers_child_and_attr_records_and_stops_on_disconnect() {
    let html = r#"<!doctype html><html><body>
        <div id="root"><span id="child">hi</span></div>
        <script>
            const root = document.getElementById('root');
            const child = document.getElementById('child');
            const seen = [];
            const observer = new MutationObserver(function (records) {
                for (let i = 0; i < records.length; i++) {
                    const r = records[i];
                    seen.push(r.type + ':' + (r.attributeName || ''));
                }
                console.log(seen.join(','));
                observer.disconnect();
                root.setAttribute('data-after', 'ignored');
            });
            observer.observe(root, { childList: true, attributes: true, subtree: true });
            const added = document.createElement('em');
            root.appendChild(added);
            root.setAttribute('data-a', '1');
            child.classList.add('hot');
            child.id = 'child-2';
            child.removeAttribute('data-missing');
            added.remove();
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default());
    assert!(outcome.is_ok());
    let outcome = outcome.unwrap_or_default();
    assert_eq!(
        outcome.console_logs,
        vec!["childList:,attributes:data-a,attributes:class,attributes:id,childList:".to_owned()]
    );
}

fn encode_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> TestResult<Vec<u8>> {
    use std::io::Cursor;

    let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)?;
    Ok(out)
}

#[test]
fn image_header_probe_and_lru_cache_decode_png_and_evict_under_budget() -> TestResult {
    use axp_browser_engine_core::{
        DecodedImageCache, ImageDimensions, MAX_IMAGE_DIM, decode_image_rgba,
        probe_image_dimensions,
    };

    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    let blue = [0, 0, 255, 255];
    let png_a = encode_solid_png(2, 2, red)?;
    let png_b = encode_solid_png(2, 2, green)?;
    let png_c = encode_solid_png(2, 2, blue)?;
    let png_big = encode_solid_png(4, 4, red)?;

    // Header-only probe reads exact dimensions.
    assert_eq!(
        probe_image_dimensions(&png_a)?,
        ImageDimensions {
            width: 2,
            height: 2
        }
    );

    // Full decode matches expected dimensions and RGBA pixels.
    let decoded_a = decode_image_rgba(&png_a)?;
    assert_eq!((decoded_a.width, decoded_a.height), (2, 2));
    assert_eq!(decoded_a.rgba.len(), 16);
    assert_eq!(&decoded_a.rgba[0..4], &red);

    // Oversized PNG header (width > MAX_IMAGE_DIM) must fail closed during probe.
    let too_wide = encode_solid_png(MAX_IMAGE_DIM + 1, 1, red)?;
    assert!(matches!(
        probe_image_dimensions(&too_wide),
        Err(CoreEngineError::Image(_))
    ));
    assert!(matches!(
        decode_image_rgba(&too_wide),
        Err(CoreEngineError::Image(_))
    ));

    // Tight budget holds at most two 2x2 RGBA images (32 bytes).
    let mut cache = DecodedImageCache::new(32);
    assert!(cache.is_empty());
    let _ = cache.insert_or_decode("a", &png_a)?;
    let _ = cache.insert_or_decode("b", &png_b)?;
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.used_bytes(), 32);

    // Touch "a" so "b" becomes least recently used.
    let hit_a = cache.get("a");
    assert!(hit_a.is_some());
    assert_eq!(hit_a.map(|img| img.rgba[0..4].to_vec()), Some(red.to_vec()));

    // Inserting "c" must evict "b", keeping "a" and "c" within 32 bytes.
    let _ = cache.insert_or_decode("c", &png_c)?;
    assert_eq!(cache.len(), 2);
    assert!(cache.used_bytes() <= 32);
    assert!(cache.get("b").is_none());
    assert!(cache.get("a").is_some());
    assert!(cache.get("c").is_some());

    // Single image larger than cache budget (64 > 32) is rejected without eviction.
    assert!(matches!(
        cache.insert_or_decode("big", &png_big),
        Err(CoreEngineError::Image(_))
    ));
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.used_bytes(), 32);

    cache.evict_all();
    assert!(cache.is_empty());
    assert_eq!(cache.used_bytes(), 0);
    Ok(())
}

#[test]
fn render_rgba_with_resources_paints_rounded_box_border_and_image_pixels() -> TestResult {
    use axp_browser_engine_core::{DecodedImageCache, PaintContext, render_rgba_with_resources};

    let img_color = [200, 50, 100, 255];
    let png = encode_solid_png(4, 4, img_color)?;
    let mut cache = DecodedImageCache::new(1024);
    let _ = cache.insert_or_decode("https://example.test/img.png", &png)?;

    let html = r#"<!doctype html><html><head><style>
        #card { position: absolute; left: 10px; top: 10px; width: 100px; height: 60px; background: rgb(0, 120, 240); border: 4px solid rgb(20, 20, 20); border-radius: 16px; }
        #pic { position: absolute; left: 140px; top: 10px; width: 40px; height: 40px; }
    </style></head><body>
        <div id="card"></div>
        <img id="pic" src="https://example.test/img.png">
    </body></html>"#;

    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let vp = Viewport {
        width: 200.0,
        height: 100.0,
        scroll_x: 0.0,
        scroll_y: 0.0,
    };
    let layout = compute_layout(&dom, &styles, vp);
    let ctx = PaintContext {
        font_bytes: None,
        images: Some(&cache),
        video_frames: None,
        canvas_frames: None,
    };
    let frame = render_rgba_with_resources(&dom, &layout, &styles, &ctx, 200, 100)?;
    assert_eq!((frame.width, frame.height), (200, 100));

    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * frame.width + x) * 4) as usize;
        [
            frame.rgba[idx],
            frame.rgba[idx + 1],
            frame.rgba[idx + 2],
            frame.rgba[idx + 3],
        ]
    };

    // Exterior rounded corner stays white.
    assert_eq!(pixel(11, 11), [255, 255, 255, 255]);
    // Interior of rounded box matches fill color.
    assert_eq!(pixel(60, 40), [0, 120, 240, 255]);
    // Top border edge matches border color.
    assert_eq!(pixel(60, 12), [20, 20, 20, 255]);
    // Composited PNG image pixel inside <img> matches source RGBA.
    assert_eq!(pixel(160, 30), img_color);
    Ok(())
}

#[test]
fn render_rgba_with_resources_renders_glyphs_and_redacts_sensitive_fields() -> TestResult {
    use axp_browser_engine_core::{PaintContext, render_rgba_with_resources};

    let font_path = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
    let font_bytes = std::fs::read(font_path).ok();

    let html = r#"<!doctype html><html><head><style>
        #label { position: absolute; left: 10px; top: 10px; width: 140px; height: 40px; color: rgb(0, 0, 0); font-size: 24px; }
        #pw { position: absolute; left: 10px; top: 60px; width: 100px; height: 30px; background: red; }
        #cc { position: absolute; left: 10px; top: 100px; width: 100px; height: 30px; background: green; }
        #sec { position: absolute; left: 10px; top: 140px; width: 100px; height: 30px; background: blue; color: yellow; }
    </style></head><body>
        <div id="label">AXP</div>
        <input id="pw" type="password" value="secret">
        <input id="cc" type="text" autocomplete="cc-number" value="4242">
        <div id="sec" data-axp-sensitive="1">PRIVATE</div>
    </body></html>"#;

    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let vp = Viewport {
        width: 200.0,
        height: 200.0,
        scroll_x: 0.0,
        scroll_y: 0.0,
    };
    let layout = compute_layout(&dom, &styles, vp);
    let ctx = PaintContext {
        font_bytes: font_bytes.as_deref(),
        images: None,
        video_frames: None,
        canvas_frames: None,
    };
    let frame = render_rgba_with_resources(&dom, &layout, &styles, &ctx, 200, 200)?;

    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * frame.width + x) * 4) as usize;
        [
            frame.rgba[idx],
            frame.rgba[idx + 1],
            frame.rgba[idx + 2],
            frame.rgba[idx + 3],
        ]
    };

    // Sensitive controls are always overpainted with opaque redaction pixels.
    assert_eq!(pixel(50, 75), [0x18, 0x18, 0x18, 0xFF]);
    assert_eq!(pixel(50, 115), [0x18, 0x18, 0x18, 0xFF]);
    assert_eq!(pixel(50, 155), [0x18, 0x18, 0x18, 0xFF]);

    if font_bytes.is_some() {
        let mut dark_glyph_pixels = 0usize;
        for y in 10..50 {
            for x in 10..150 {
                let px = pixel(x, y);
                if px[0] < 200 && px[1] < 200 && px[2] < 200 {
                    dark_glyph_pixels += 1;
                }
            }
        }
        assert!(
            dark_glyph_pixels > 0,
            "expected glyph pixels inside text box when TTF font bytes are provided"
        );
    }
    Ok(())
}

#[tokio::test]
async fn canvas2d_typed_array_total_budget_and_taint_origin_rules() -> TestResult {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <canvas id="c1" width="16" height="16"></canvas>
        <canvas id="c2" width="16" height="16"></canvas>
        <canvas id="c3" width="16" height="16"></canvas>
        <canvas id="b1" width="2048" height="2048"></canvas>
        <canvas id="b2" width="2048" height="2048"></canvas>
        <canvas id="b3" width="2048" height="2048"></canvas>
        <canvas id="b4" width="2048" height="2048"></canvas>
        <canvas id="b5" width="2048" height="2048"></canvas>
        <img id="same" src="/assets/logo.png">
        <img id="cors" src="https://evil.example/a.png" crossorigin="anonymous">
        <img id="schemerel" src="//evil.example/b.png">
    </body></html>"#;
    let nav = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "https://app.example/dashboard".to_owned(),
            html: Some(html.to_owned()),
            local_storage_seed: Vec::new(),
        })
        .await;
    let RendererToHost::Navigated { frame_id, .. } = nav else {
        return Err("expected Navigated".into());
    };

    let outcome = renderer.eval_script(
        frame_id,
        r#"
        const ctx1 = document.getElementById('c1').getContext('2d');
        ctx1.fillStyle = '#00ff00';
        ctx1.fillRect(0, 0, 4, 4);
        ctx1.drawImage(document.getElementById('same'), 0, 0);
        const img = ctx1.getImageData(0, 0, 1, 1);
        console.log('is_typed:' + (img.data instanceof Uint8ClampedArray));

        const ctx2 = document.getElementById('c2').getContext('2d');
        ctx2.drawImage(document.getElementById('cors'), 0, 0);
        let corsBlocked = false;
        try { ctx2.getImageData(0, 0, 1, 1); } catch (e) { corsBlocked = String(e).indexOf('SecurityError') !== -1; }
        console.log('cors_blocked:' + corsBlocked);

        const ctx3 = document.getElementById('c3').getContext('2d');
        ctx3.drawImage(document.getElementById('schemerel'), 0, 0);
        let schemeRelBlocked = false;
        try { ctx3.getImageData(0, 0, 1, 1); } catch (e) { schemeRelBlocked = String(e).indexOf('SecurityError') !== -1; }
        console.log('schemerel_blocked:' + schemeRelBlocked);
        "#,
    )?;
    assert_eq!(
        outcome.console_logs,
        vec![
            "is_typed:true".to_owned(),
            "cors_blocked:true".to_owned(),
            "schemerel_blocked:true".to_owned(),
        ]
    );

    let budget_nav = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 2,
            url: "https://app.example/budget".to_owned(),
            html: Some(html.to_owned()),
            local_storage_seed: Vec::new(),
        })
        .await;
    let RendererToHost::Navigated {
        frame_id: budget_frame_id,
        ..
    } = budget_nav
    else {
        return Err("expected Navigated".into());
    };
    let budget_outcome = renderer.eval_script(
        budget_frame_id,
        r#"
        document.getElementById('b1').getContext('2d');
        document.getElementById('b2').getContext('2d');
        document.getElementById('b3').getContext('2d');
        document.getElementById('b4').getContext('2d');
        let capBlocked = false;
        try { document.getElementById('b5').getContext('2d'); } catch (e) { capBlocked = true; }
        console.log('cap_blocked:' + capBlocked);
        "#,
    )?;
    assert_eq!(
        budget_outcome.console_logs,
        vec!["cap_blocked:true".to_owned()]
    );
    Ok(())
}

#[test]
fn shadow_inner_html_serializes_markup_sanitizes_and_bounds_depth() -> TestResult {
    let html = r#"<!doctype html><html><body>
        <div id="host"></div>
        <script>
            const sr = document.getElementById('host').attachShadow({ mode: 'open' });
            sr.innerHTML = '<div id="box" data-q="a&quot;b" onclick="evil()" ONLOAD="bad()"><script>boom()<' + '/script><span>hi &amp; bye</span></div>';
            console.log(sr.innerHTML);

            let deep = 'x';
            for (let i = 0; i < 70; i++) {
                deep = '<div>' + deep + '</div>';
            }
            let depthBlocked = false;
            try {
                sr.innerHTML = deep;
            } catch (e) {
                depthBlocked = true;
            }
            console.log('depth_blocked:' + depthBlocked);
        </script>
    </body></html>"#;
    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default())?;
    assert_eq!(
        outcome.console_logs,
        vec![
            "<div id=\"box\" data-q=\"a&quot;b\"><span>hi &amp; bye</span></div>".to_owned(),
            "depth_blocked:true".to_owned(),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn ime_cancel_tracks_cancelled_flag_and_w3c_events() -> TestResult {
    let mut renderer = CoreRenderer::new();
    let nav = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "https://app.example/form".to_owned(),
            html: Some("<!doctype html><html><body><input id=\"q\"></body></html>".to_owned()),
            local_storage_seed: Vec::new(),
        })
        .await;
    let RendererToHost::Navigated { frame_id, .. } = nav else {
        return Err("expected Navigated".into());
    };
    assert_eq!(renderer.ime_cancelled(frame_id), Some(false));
    renderer.cancel_ime(frame_id)?;
    assert_eq!(renderer.ime_cancelled(frame_id), Some(true));
    let events = renderer.ime_events(frame_id).ok_or("missing IME events")?;
    let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(types, vec!["compositionstart", "compositionend"]);
    Ok(())
}

async fn send_png_subresource(renderer: &mut CoreRenderer, stream_id: u64, url: &str, png: &[u8]) {
    let split = png.len() / 2;
    let hdr = renderer
        .handle_command(HostToRenderer::SubresourceHeaders {
            stream_id,
            status: 200,
            headers: vec![
                ("content-type".to_owned(), "image/png".to_owned()),
                ("x-axp-url".to_owned(), url.to_owned()),
            ],
            total_len: Some(png.len() as u64),
        })
        .await;
    assert!(matches!(
        hdr,
        RendererToHost::SubresourceAck { stream_id: s, .. } if s == stream_id
    ));
    let c0 = renderer
        .handle_command(HostToRenderer::SubresourceChunk {
            stream_id,
            seq: 0,
            bytes: png[..split].to_vec(),
            eof: false,
        })
        .await;
    assert!(matches!(
        c0,
        RendererToHost::SubresourceAck { stream_id: s, .. } if s == stream_id
    ));
    let c1 = renderer
        .handle_command(HostToRenderer::SubresourceChunk {
            stream_id,
            seq: 1,
            bytes: png[split..].to_vec(),
            eof: true,
        })
        .await;
    assert!(matches!(
        c1,
        RendererToHost::SubresourceAck { stream_id: s, .. } if s == stream_id
    ));
}

#[tokio::test]
async fn core_renderer_subresource_png_and_font_paint_via_capture() -> TestResult {
    let img_color = [200, 40, 90, 255];
    let png = encode_solid_png(4, 4, img_color)?;
    let img_url = "https://cdn.example/banner.png";

    let mut renderer = CoreRenderer::new();
    let font_bytes = std::fs::read("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf").ok();
    let has_font = font_bytes.is_some();
    if let Some(bytes) = font_bytes {
        renderer.set_font_bytes(bytes);
    }

    let html = format!(
        r#"<!doctype html><html><head><style>
            #heading {{ position: absolute; left: 20px; top: 20px; width: 160px; height: 60px; font-size: 32px; color: rgb(0, 0, 0); }}
            #pic {{ position: absolute; left: 200px; top: 20px; width: 120px; height: 120px; }}
        </style></head><body>
            <div id="heading">HELLO</div>
            <img id="pic" src="{img_url}">
        </body></html>"#
    );
    let nav = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "https://app.example/".to_owned(),
            html: Some(html),
            local_storage_seed: Vec::new(),
        })
        .await;
    let RendererToHost::Navigated { frame_id, .. } = nav else {
        return Err("expected Navigated".into());
    };

    send_png_subresource(&mut renderer, 7, img_url, &png).await;
    assert!(renderer.image_cache().peek(img_url).is_some());

    let cap = renderer
        .handle_command(HostToRenderer::Capture {
            frame_id,
            max_width: 640,
            max_height: 360,
        })
        .await;
    let RendererToHost::CaptureFrame {
        width,
        height,
        rgba,
        ..
    } = cap
    else {
        return Err("expected CaptureFrame".into());
    };
    assert_eq!((width, height), (640, 360));
    let pixel = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    };
    assert_eq!(pixel(130, 40), img_color);
    if has_font {
        let dark = (10..40)
            .flat_map(|y| (10..90).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let p = pixel(x, y);
                p[0] < 200 && p[1] < 200 && p[2] < 200
            })
            .count();
        assert!(dark > 0, "expected painted glyph pixels in capture");
    }

    let closed = renderer
        .handle_command(HostToRenderer::Close { tab_id: 1 })
        .await;
    assert!(matches!(closed, RendererToHost::Closed { tab_id: 1 }));
    assert!(renderer.image_cache().is_empty());
    Ok(())
}

#[test]
fn complex_selectors_var_media_and_layer_end_to_end() {
    let html = r#"<!doctype html><html><head><style>
        @layer base, theme;
        @layer base {
            ul.nav > li { color: var(--base-color, #111111); }
            ul.nav > li:nth-child(odd) { padding-left: 10px; }
        }
        @layer theme {
            ul.nav > li:not(.skip) { color: var(--accent); }
        }
        :root, body { --accent: #0055ff; }
        ul.nav > li.lead + li { padding-right: 16px; }
        @media (prefers-color-scheme: dark) and (max-width: 800px) {
            body { --accent: #ffcc00; }
        }
    </style></head><body>
        <div id="wrap">
            <ul class="nav">
                <li id="a" class="lead" data-kind="primary-nav">A</li>
                <li id="b" class="skip">B</li>
                <li id="c" data-role="item link">C</li>
            </ul>
        </div>
        <script>
            const first = document.querySelector("ul.nav > li:first-child");
            const second = document.querySelector("li.lead + li");
            const active = document.querySelectorAll("ul.nav > li:not(.skip)");
            const roleItem = document.querySelector('[data-role~="link"]');
            const closestWrap = roleItem.closest("div#wrap");
            console.log(first.id);
            console.log(second.id);
            console.log(active.length);
            console.log(roleItem.matches("li:last-child"));
            console.log(roleItem.matches(":is(.skip, #c)"));
            console.log(closestWrap ? closestWrap.id : "none");
        </script>
    </body></html>"#;

    let mut dom = parse_html_chunked(html);
    let outcome =
        execute_document_scripts(&mut dom, JsLimits::default()).expect("execute document scripts");
    assert_eq!(
        outcome.console_logs,
        vec!["a", "b", "2", "true", "true", "wrap"]
    );

    fn style_of<'a>(
        dom: &SlabDom,
        s: &'a axp_browser_engine_core::StyleMap,
        id: &str,
    ) -> &'a axp_browser_engine_core::ComputedStyle {
        let slot = (0..dom.len() as u32)
            .find(|&idx| dom.get(idx).is_some_and(|n| n.attr("id") == Some(id)))
            .expect("slot exists");
        s.get(&slot).expect("style missing")
    }

    let light_styles = compute_styles(&dom);
    assert_eq!(
        style_of(&dom, &light_styles, "a").color,
        Some(Color {
            r: 0x00,
            g: 0x55,
            b: 0xff,
            a: 255
        })
    );
    assert_eq!(style_of(&dom, &light_styles, "a").padding.left, 10.0);
    assert_eq!(style_of(&dom, &light_styles, "b").padding.right, 16.0);
    assert_eq!(
        style_of(&dom, &light_styles, "b").color,
        Some(Color {
            r: 0x11,
            g: 0x11,
            b: 0x11,
            a: 255
        })
    );

    let dark_env = MediaEnv {
        viewport_width: 640.0,
        viewport_height: 480.0,
        color_scheme: ColorScheme::Dark,
    };
    let dark_styles = compute_styles_with_media(&dom, &dark_env);
    assert_eq!(
        style_of(&dom, &dark_styles, "c").color,
        Some(Color {
            r: 0xff,
            g: 0xcc,
            b: 0x00,
            a: 255
        })
    );
}

#[test]
fn unit16_importmap_module_webcrypto_three_phase_events_and_content_editable() {
    let html = r#"<!doctype html><html><body>
        <div id="outer" contenteditable="true">
            <span id="inner"><button id="target">Run</button></span>
        </div>
        <div id="digest-out">pending</div>
        <div id="event-out">pending</div>
        <div id="edit-out">pending</div>
        <script type="importmap">
            { "imports": { "app/util": "https://example.test/util.js" } }
        </script>
        <script type="module">
            const log = [];
            const outer = document.getElementById("outer");
            const inner = document.getElementById("inner");
            const target = document.getElementById("target");

            outer.addEventListener("ping", function(e) { log.push("outer-cap:" + e.eventPhase); }, true);
            inner.addEventListener("ping", function(e) { log.push("inner-cap:" + e.eventPhase); }, { capture: true });
            target.addEventListener("ping", function(e) { log.push("target:" + e.eventPhase); e.stopPropagation(); });
            outer.addEventListener("ping", function() { log.push("outer-bub-skip"); });
            target.dispatchEvent({ type: "ping", bubbles: true, cancelable: true });
            document.getElementById("event-out").textContent = log.join("|");

            document.getElementById("edit-out").textContent =
                outer.contentEditable + ":" + String(inner.isContentEditable) + ":" + String(target.isContentEditable);

            const data = new Uint8Array([97, 98, 99]);
            crypto.subtle.digest("SHA-256", data).then(function(buf) {
                const bytes = new Uint8Array(buf);
                let hex = "";
                for (let i = 0; i < bytes.length; i++) {
                    hex += bytes[i].toString(16).padStart(2, "0");
                }
                document.getElementById("digest-out").textContent = hex;
            });
        </script>
    </body></html>"#;

    let mut dom = parse_html_chunked(html);
    let outcome = execute_document_scripts(&mut dom, JsLimits::default())
        .expect("execute unit16 document scripts");
    assert!(outcome.dom_mutated);

    let text_of = |id: &str| {
        let slot = find_slot_by_id(&dom, id).expect("element present");
        dom.text_content(slot)
    };
    assert_eq!(text_of("event-out"), "outer-cap:1|inner-cap:1|target:2");
    assert_eq!(text_of("edit-out"), "true:true:true");
    assert_eq!(
        text_of("digest-out"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn cosmetic_adblock_collapses_ads_to_zero_height_and_preserves_content() {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><head><style>
        .ad-slot { width: 320px; height: 120px; background: #ff0000; display: block !important; }
        .article { width: 320px; height: 60px; background: #00aa44; display: block; }
    </style></head><body>
        <div id="ad" class="ad-slot" style="display: block !important;">Sponsored Ad</div>
        <div id="content" class="article">Real article content</div>
    </body></html>"#;

    let nav = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://news.example/story".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("expected Navigated, got {other:?}"),
    };

    let ad_slot = find_slot_by_id(renderer.dom(frame_id).expect("dom"), "ad").expect("ad slot");
    let content_slot =
        find_slot_by_id(renderer.dom(frame_id).expect("dom"), "content").expect("content slot");

    let before_ad_h = renderer
        .layout(frame_id)
        .expect("layout")
        .get(ad_slot)
        .map_or(0.0, |b| b.bounds.height);
    assert!(
        before_ad_h > 0.0,
        "ad should have height before cosmetic blocking"
    );

    let ack = renderer.handle_command_sync(HostToRenderer::SetCosmeticRules {
        frame_id,
        selectors: vec![".ad-slot".to_owned()],
    });
    assert_eq!(
        ack,
        RendererToHost::CosmeticRulesAck {
            frame_id,
            rule_count: 1,
        }
    );

    let after_ad_h = renderer
        .layout(frame_id)
        .expect("layout")
        .get(ad_slot)
        .map_or(0.0, |b| b.bounds.height);
    assert_eq!(
        after_ad_h, 0.0,
        "cosmetic rule must collapse ad height to 0"
    );

    let after_content_h = renderer
        .layout(frame_id)
        .expect("layout")
        .get(content_slot)
        .map_or(0.0, |b| b.bounds.height);
    assert!(after_content_h > 0.0, "non-ad content must remain visible");

    // Verify captured RGBA frame contains zero pure-red ad pixels.
    let capture = renderer.handle_command_sync(HostToRenderer::Capture {
        frame_id,
        max_width: 400,
        max_height: 300,
    });
    let RendererToHost::CaptureFrame { rgba, .. } = capture else {
        panic!("expected CaptureFrame");
    };
    let red_ad_pixels = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] > 230 && px[1] < 20 && px[2] < 20)
        .count();
    assert_eq!(
        red_ad_pixels, 0,
        "cosmetic-blocked ad must paint zero pixels"
    );
}

#[test]
fn find_in_page_matches_cycles_and_reports_highlight_rects() {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <p>Alpha beta ALPHA gamma</p>
        <p style="display:none">Hidden alpha</p>
        <p>Delta alpha</p>
    </body></html>"#;
    let nav = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 2,
        url: "https://docs.example/page".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("expected Navigated, got {other:?}"),
    };

    let res = renderer
        .find_in_page(frame_id, "alpha", 4)
        .expect("find_in_page succeeds");
    assert_eq!(res.match_count, 3);
    assert_eq!(res.active_index, 1, "active_index wraps modulo match_count");
    assert_eq!(res.highlight_rects.len(), 3);
    assert!(
        res.highlight_rects
            .iter()
            .all(|r| r.width > 0 && r.height > 0)
    );

    let empty = renderer
        .find_in_page(frame_id, "", 0)
        .expect("empty query succeeds");
    assert_eq!(empty.match_count, 0);
    assert!(empty.highlight_rects.is_empty());
}

#[test]
fn modern_css_stacking_opacity_radius_gradient_and_calc_clamp() {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><head><style>
        body { margin: 0; }
        #low {
            position: absolute; left: 0px; top: 0px; width: 100px; height: 100px;
            background: rgb(255, 0, 0); z-index: 1;
        }
        #high {
            position: absolute; left: 0px; top: 0px; width: 100px; height: 100px;
            background: rgb(0, 0, 255); z-index: 5; opacity: 0.5;
        }
        #grad {
            position: absolute; left: 120px; top: 0px;
            width: calc(50% - 40px); height: clamp(40px, 60px, 100px);
            background: linear-gradient(90deg, #ff0000, #00ff00);
            border-radius: 16px 4px 16px 4px;
            box-shadow: 4px 4px 8px rgba(0, 0, 0, 0.5);
            transform: translate(10px, 20px) scale(1);
        }
    </style></head><body>
        <div id="high"></div>
        <div id="low"></div>
        <div id="grad"></div>
    </body></html>"#;

    let nav = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 10,
        url: "https://modern-css.example/".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("expected Navigated, got {other:?}"),
    };

    let dom = renderer.dom(frame_id).expect("dom");
    let styles = renderer.styles(frame_id).expect("styles");
    let layout = renderer.layout(frame_id).expect("layout");
    let grad_slot = find_slot_by_id(dom, "grad").expect("grad slot");

    let grad_style = styles.get(&grad_slot).expect("grad style");
    assert_eq!(grad_style.border_radii.top_left, 16.0);
    assert_eq!(grad_style.border_radii.top_right, 4.0);
    assert_eq!(grad_style.border_radii.bottom_right, 16.0);
    assert_eq!(grad_style.border_radii.bottom_left, 4.0);
    assert!(grad_style.box_shadow.is_some());
    assert!(grad_style.background_gradient.is_some());
    assert_eq!(grad_style.transform.translate_x, 10.0);
    assert_eq!(grad_style.transform.translate_y, 20.0);

    // Viewport width is 1280px, so calc(50% - 40px) = 600px, clamp(40px, 60px, 100px) = 60px.
    let grad_bounds = layout.get(grad_slot).expect("grad box").bounds;
    assert!((grad_bounds.width - 600.0).abs() < 0.5);
    assert!((grad_bounds.height - 60.0).abs() < 0.5);

    let capture = renderer.handle_command_sync(HostToRenderer::Capture {
        frame_id,
        max_width: 1280,
        max_height: 720,
    });
    let RendererToHost::CaptureFrame { width, rgba, .. } = capture else {
        panic!("expected CaptureFrame");
    };
    let px = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    };

    // Overlapping pixel at (50, 50) blends blue (z-index 5, opacity 0.5) over red (z-index 1).
    let overlap = px(50, 50);
    assert!(
        overlap[0] > 80 && overlap[0] < 180,
        "red channel blended: {overlap:?}"
    );
    assert!(
        overlap[2] > 80 && overlap[2] < 180,
        "blue channel blended: {overlap:?}"
    );

    // Gradient box shifted by translate(10px, 20px) paints red on left and green on right.
    let grad_left = px(140, 40);
    let grad_right = px(710, 40);
    assert!(
        grad_left[0] > grad_left[1],
        "left side favors red: {grad_left:?}"
    );
    assert!(
        grad_right[1] > grad_right[0],
        "right side favors green: {grad_right:?}"
    );
}

#[test]
fn dynamic_hover_and_focus_pseudo_classes_update_computed_style() {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><head><style>
        body { margin: 0; }
        #btn {
            position: absolute; left: 10px; top: 10px; width: 120px; height: 40px;
            background: rgb(20, 20, 20);
        }
        #btn:hover { background: rgb(0, 200, 0); }
        #btn:focus { background: rgb(0, 0, 220); }
    </style></head><body>
        <button id="btn">Click</button>
    </body></html>"#;

    let nav = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 11,
        url: "https://pseudo.example/".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("expected Navigated, got {other:?}"),
    };
    let btn_slot = find_slot_by_id(renderer.dom(frame_id).expect("dom"), "btn").expect("btn slot");

    let initial_bg = renderer
        .styles(frame_id)
        .expect("styles")
        .get(&btn_slot)
        .and_then(|s| s.background);
    assert_eq!(
        initial_bg,
        Some(Color {
            r: 20,
            g: 20,
            b: 20,
            a: 255
        })
    );

    // Move pointer over #btn -> :hover matches.
    let _ = renderer
        .handle_input_event(
            frame_id,
            axp_browser_ipc::WireInputEvent::PointerMove { x: 40, y: 25 },
        )
        .expect("pointer move");
    let hover_bg = renderer
        .styles(frame_id)
        .expect("styles")
        .get(&btn_slot)
        .and_then(|s| s.background);
    assert_eq!(
        hover_bg,
        Some(Color {
            r: 0,
            g: 200,
            b: 0,
            a: 255
        })
    );

    // Press pointer on #btn -> :focus matches and overrides :hover (later source order).
    let _ = renderer
        .handle_input_event(
            frame_id,
            axp_browser_ipc::WireInputEvent::PointerDown {
                x: 40,
                y: 25,
                button: 0,
            },
        )
        .expect("pointer down");
    let focus_bg = renderer
        .styles(frame_id)
        .expect("styles")
        .get(&btn_slot)
        .and_then(|s| s.background);
    assert_eq!(
        focus_bg,
        Some(Color {
            r: 0,
            g: 0,
            b: 220,
            a: 255
        })
    );
}

#[test]
fn canvas_2d_js_api_draws_and_composites_into_page_capture() {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><head><style>
        body { margin: 0; }
        canvas { position: absolute; left: 20px; top: 30px; }
    </style></head><body>
        <canvas id="c" width="100" height="80"></canvas>
        <div id="probe"></div>
        <script>
            const c = document.getElementById('c');
            const ctx = c.getContext('2d');
            ctx.fillStyle = '#00cc44';
            ctx.fillRect(0, 0, 60, 60);
            ctx.clearRect(20, 20, 10, 10);
            ctx.strokeStyle = '#ff0000';
            ctx.lineWidth = 4;
            ctx.beginPath();
            ctx.moveTo(70, 10);
            ctx.lineTo(95, 70);
            ctx.stroke();
            const img = ctx.getImageData(5, 5, 1, 1);
            const cleared = ctx.getImageData(25, 25, 1, 1);
            ctx.putImageData(img, 80, 10);
            document.getElementById('probe').textContent =
                img.data[1] + ':' + cleared.data[3];
        </script>
    </body></html>"#;

    let nav = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 12,
        url: "https://canvas.example/".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("expected Navigated, got {other:?}"),
    };
    let dom = renderer.dom(frame_id).expect("dom");
    let probe_slot = find_slot_by_id(dom, "probe").expect("probe slot");
    assert_eq!(dom.text_content(probe_slot), "204:0");

    let capture = renderer.handle_command_sync(HostToRenderer::Capture {
        frame_id,
        max_width: 1280,
        max_height: 720,
    });
    let RendererToHost::CaptureFrame { width, rgba, .. } = capture else {
        panic!("expected CaptureFrame");
    };
    let px = |x: u32, y: u32| -> [u8; 4] {
        let idx = ((y * width + x) * 4) as usize;
        [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
    };

    // Canvas is at (20, 30); fillRect(0, 0, 60, 60) paints green at (25, 35).
    let filled = px(25, 35);
    assert!(
        filled[1] > 180 && filled[0] < 30,
        "canvas green pixel: {filled:?}"
    );
    // Cleared hole at canvas (25, 25) -> page (45, 55) shows white page background.
    let cleared = px(45, 55);
    assert_eq!(cleared, [255, 255, 255, 255]);
    // putImageData placed green pixel at canvas (80, 10) -> page (100, 40).
    let put = px(100, 40);
    assert!(put[1] > 180 && put[0] < 30, "putImageData pixel: {put:?}");
}

#[test]
fn isolated_content_script_world_hides_page_and_extension_globals()
-> Result<(), Box<dyn std::error::Error>> {
    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html>
        <html>
          <body>
            <div id="from-ext">before</div>
            <div id="page-check">pending</div>
            <div id="ext-sees-page">pending</div>
          </body>
        </html>"#;
    let opened = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://isolated.example/".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match opened {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("expected Navigated, got {other:?}").into()),
    };

    // Page JS sets window.pageSecret.
    renderer.eval_script(frame_id, "window.pageSecret = 'top-secret';")?;

    // Content script runs in isolated world: sees DOM, cannot see window.pageSecret, sets window.extSecret.
    let scripts = vec![
        r#"
        window.extSecret = 'ext-only';
        document.getElementById('ext-sees-page').textContent = typeof window.pageSecret;
        const target = document.getElementById('from-ext');
        target.textContent = 'updated-by-extension';
        target.setAttribute('data-ext', 'yes');
        chrome.runtime.sendMessage({ hello: 'host' });
        "#
        .to_owned(),
    ];
    let outcome = renderer.run_isolated_content_scripts(frame_id, &scripts)?;
    assert_eq!(outcome.scripts_executed, 1);
    assert!(outcome.dom_mutated);
    assert_eq!(outcome.outbound_messages, vec![r#"{"hello":"host"}"#]);

    // Page JS must NOT see window.extSecret set by the content script.
    renderer.eval_script(
        frame_id,
        "document.getElementById('page-check').textContent = typeof window.extSecret;",
    )?;

    let dom = renderer.dom(frame_id).ok_or("missing dom")?;
    let text_of_id = |target_id: &str| -> String {
        for idx in 0..dom.len() {
            let slot = idx as u32;
            if let Some(node) = dom.get(slot)
                && node.attr("id") == Some(target_id)
            {
                let mut out = String::new();
                for &child_slot in &node.children {
                    if let Some(child) = dom.get(child_slot)
                        && let NodeKind::Text(t) = &child.kind
                    {
                        out.push_str(t);
                    }
                }
                return out;
            }
        }
        String::new()
    };

    assert_eq!(text_of_id("from-ext"), "updated-by-extension");
    assert_eq!(text_of_id("ext-sees-page"), "undefined");
    assert_eq!(text_of_id("page-check"), "undefined");
    Ok(())
}

#[test]
fn ecmar_backend_evaluates_script_and_reports_vm_stats() -> Result<(), CoreEngineError> {
    use axp_browser_engine_core::{JsEngineKind, eval_with_ecmar};

    assert_eq!(JsEngineKind::default(), JsEngineKind::Boa);
    assert_ne!(JsEngineKind::Boa, JsEngineKind::Ecmar);

    let script = "let sum = 0; function add(a, b) { return a + b; } for (let i = 0; i < 40; i++) { sum = add(sum, i); } sum;";
    let report = eval_with_ecmar(script, 4 * 1024 * 1024, 100_000)?;
    assert_eq!(report.value, "780");
    assert!(report.stats.instructions_executed > 0);
    Ok(())
}

#[test]
fn devtools_console_repl_persists_globals_mutates_dom_logs_and_bounds_expr()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_engine_core::MAX_REPL_EXPR_BYTES;

    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html>
        <html>
          <head><script>window.replCounter = 10;</script></head>
          <body><div id="status">initial</div></body>
        </html>"#;
    let opened = renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://repl.example/".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    });
    let frame_id = match opened {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("expected Navigated, got {other:?}").into()),
    };

    // Turn 1: read & mutate persistent global set during document load.
    let res1 = renderer.eval_console_expression(frame_id, "window.replCounter += 5")?;
    assert!(!res1.is_error);
    assert_eq!(res1.value, "15");
    assert!(res1.console_entries.is_empty());

    // Turn 2: confirm global persisted, mutate DOM, emit console.log.
    let res2 = renderer.eval_console_expression(
        frame_id,
        "console.log('tick', window.replCounter); document.getElementById('status').textContent = 'count=' + window.replCounter; window.replCounter * 2",
    )?;
    assert!(!res2.is_error);
    assert_eq!(res2.value, "30");
    assert!(
        res2.console_entries
            .iter()
            .any(|e| e.level == "log" && e.message.contains("tick") && e.message.contains("15"))
    );

    let dom = renderer.dom(frame_id).ok_or("missing dom")?;
    let mut status_text = String::new();
    for idx in 0..dom.len() {
        let slot = idx as u32;
        if let Some(node) = dom.get(slot)
            && node.attr("id") == Some("status")
        {
            for &child_slot in &node.children {
                if let Some(child) = dom.get(child_slot)
                    && let NodeKind::Text(t) = &child.kind
                {
                    status_text.push_str(t);
                }
            }
        }
    }
    assert_eq!(status_text, "count=15");

    // Turn 3: runtime error returns is_error=true and records an error console entry.
    let res3 = renderer.eval_console_expression(frame_id, "throw new Error('repl-boom')")?;
    assert!(res3.is_error);
    assert!(res3.value.contains("repl-boom"));
    assert!(
        res3.console_entries
            .iter()
            .any(|e| e.level == "error" && e.message.contains("repl-boom"))
    );

    // Oversized expression is rejected before touching the JS realm.
    let oversized = "x".repeat(MAX_REPL_EXPR_BYTES + 1);
    assert!(
        renderer
            .eval_console_expression(frame_id, &oversized)
            .is_err()
    );

    Ok(())
}

#[tokio::test]
async fn js_eme_clearkey_and_mse_ready_state_progression() -> TestResult {
    let html = r#"<!doctype html><html><body><video id="player"></video><div id="out">pending</div>
        <script>
            var v = document.getElementById('player');
            var ms = new MediaSource();
            var url = URL.createObjectURL(ms);
            v.src = url;
            var initialReady = v.readyState;

            var sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
            var updateEndCount = 0;
            sb.addEventListener('updateend', function(ev) {
                if (ev.type === 'updateend') {
                    updateEndCount += 1;
                }
            });

            // 32 KiB -> 0.5s buffered -> HAVE_CURRENT_DATA (2)
            sb.appendBuffer(new Uint8Array(32768));
            var midReady = v.readyState;
            var midEnd = sb.buffered.end(0);

            // +64 KiB -> 1.5s buffered -> HAVE_ENOUGH_DATA (4)
            sb.appendBuffer(new Uint8Array(65536));
            var finalReady = v.readyState;
            var finalLen = v.buffered.length;
            var finalEnd = v.buffered.end(0);

            var out = document.getElementById('out');
            var emeStatus = 'pending';
            navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{ initDataTypes: ['cenc'] }])
                .then(function(access) {
                    if (access.keySystem !== 'org.w3.clearkey') {
                        throw new Error('unexpected keySystem: ' + access.keySystem);
                    }
                    return access.createMediaKeys();
                })
                .then(function(keys) {
                    return v.setMediaKeys(keys).then(function() {
                        if (v.mediaKeys !== keys) {
                            throw new Error('mediaKeys mismatch');
                        }
                        var session = keys.createSession();
                        return session.generateRequest('cenc', new Uint8Array([1, 2, 3, 4]))
                            .then(function() {
                                if (session.sessionId.indexOf('clearkey-') !== 0) {
                                    throw new Error('bad sessionId: ' + session.sessionId);
                                }
                                return session.update(new Uint8Array([123, 125]));
                            })
                            .then(function() {
                                return session.close();
                            });
                    });
                })
                .then(function() {
                    return navigator.requestMediaKeySystemAccess('com.example.unknown', [{ initDataTypes: ['cenc'] }])
                        .then(
                            function() { throw new Error('unknown keySystem must reject'); },
                            function(err) {
                                emeStatus = err.name;
                                out.setText(
                                    'init=' + initialReady
                                    + ';mid=' + midReady
                                    + ';final=' + finalReady
                                    + ';len=' + finalLen
                                    + ';midEnd=' + midEnd.toFixed(1)
                                    + ';finalEnd=' + finalEnd.toFixed(1)
                                    + ';ue=' + updateEndCount
                                    + ';eme=' + emeStatus
                                );
                            }
                        );
                });
        </script></body></html>"#;

    let mut dom = parse_html_chunked(html);
    let _outcome = execute_document_scripts(&mut dom, JsLimits::default())?;
    let out_slot = find_slot_by_id(&dom, "out").ok_or("missing #out element")?;
    let text = dom.text_content(out_slot);
    assert_eq!(
        text,
        "init=1;mid=2;final=4;len=1;midEnd=0.5;finalEnd=1.5;ue=2;eme=NotSupportedError"
    );
    Ok(())
}

#[test]
fn shape_paragraph_handles_mixed_bidi_arabic_cjk_and_emoji() {
    use axp_browser_engine_core::{ScriptKind, TextDirection, shape_paragraph};

    let sample = "Hi سلام 你好 🚀";
    let runs = shape_paragraph(sample, TextDirection::Ltr, 16.0);
    assert!(runs.iter().any(|r| r.script == ScriptKind::Latin));
    assert!(
        runs.iter()
            .any(|r| r.script == ScriptKind::Arabic && r.direction == TextDirection::Rtl)
    );
    let arabic_run = runs
        .iter()
        .find(|r| r.script == ScriptKind::Arabic)
        .expect("Arabic run missing");
    // Contextual shaping maps bare Arabic letters into Presentation Forms-B.
    assert!(
        arabic_run
            .text
            .chars()
            .any(|c| ('\u{FB50}'..='\u{FEFF}').contains(&c))
    );

    let cjk_run = runs
        .iter()
        .find(|r| r.script == ScriptKind::Cjk)
        .expect("CJK run missing");
    // Two full-width CJK ideographs at 16px should have advance >= 32px.
    assert!(cjk_run.advance_px >= 32.0);

    let emoji_run = runs
        .iter()
        .find(|r| r.script == ScriptKind::Emoji)
        .expect("Emoji run missing");
    assert!(emoji_run.advance_px >= 16.0);

    // Verify RTL base paragraph reorders Latin + Arabic visually.
    let rtl_runs = shape_paragraph("ABC سلام", TextDirection::Rtl, 16.0);
    assert_eq!(rtl_runs[0].script, ScriptKind::Arabic);
    assert_eq!(rtl_runs[0].direction, TextDirection::Rtl);
    assert_eq!(rtl_runs[1].script, ScriptKind::Latin);
    assert_eq!(rtl_runs[1].direction, TextDirection::Ltr);

    // Verify Jawi letter (چ U+0686) shapes into Presentation Form.
    let jawi_runs = shape_paragraph("چي", TextDirection::Rtl, 16.0);
    assert_eq!(jawi_runs[0].script, ScriptKind::Arabic);
    assert!(
        jawi_runs[0]
            .text
            .chars()
            .any(|c| ('\u{FB50}'..='\u{FDFF}').contains(&c))
    );
}

#[test]
fn webgl2_triangle_renders_read_pixels_and_composites_into_capture() {
    let html = r#"<!doctype html><html><body style="margin:0;background:#ffffff">
        <canvas id="glc" width="64" height="64" style="display:block;width:64px;height:64px"></canvas>
        <div id="out"></div>
        <script>
            var canvas = document.getElementById('glc');
            var gl = canvas.getContext('webgl2');
            gl.viewport(0, 0, 64, 64);
            gl.clearColor(0.0, 0.0, 1.0, 1.0);
            gl.clear(gl.COLOR_BUFFER_BIT);

            var vs = gl.createShader(gl.VERTEX_SHADER);
            gl.shaderSource(vs, 'attribute vec2 a_pos; void main() { gl_Position = vec4(a_pos, 0.0, 1.0); }');
            gl.compileShader(vs);

            var fs = gl.createShader(gl.FRAGMENT_SHADER);
            gl.shaderSource(fs, 'precision mediump float; void main() { gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0); }');
            gl.compileShader(fs);

            var prog = gl.createProgram();
            gl.attachShader(prog, vs);
            gl.attachShader(prog, fs);
            gl.linkProgram(prog);
            gl.useProgram(prog);

            var buf = gl.createBuffer();
            gl.bindBuffer(gl.ARRAY_BUFFER, buf);
            gl.bufferData(gl.ARRAY_BUFFER, [
                -0.8, -0.8, 1.0, 0.0, 0.0, 1.0,
                 0.8, -0.8, 1.0, 0.0, 0.0, 1.0,
                 0.0,  0.8, 1.0, 0.0, 0.0, 1.0
            ], gl.STATIC_DRAW);
            gl.drawArrays(gl.TRIANGLES, 0, 3);

            var px = new Uint8Array(4);
            gl.readPixels(32, 32, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
            var bg = new Uint8Array(4);
            gl.readPixels(1, 1, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, bg);
            document.getElementById('out').setText(
                'c=' + px[0] + ',' + px[1] + ',' + px[2] + ',' + px[3]
                + ';b=' + bg[0] + ',' + bg[1] + ',' + bg[2] + ',' + bg[3]
            );
        </script></body></html>"#;

    let mut renderer = CoreRenderer::new();
    let frame_id = match renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://example.test/webgl2".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    }) {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("unexpected open reply: {other:?}"),
    };

    let dom = renderer.dom(frame_id).expect("missing dom");
    let out_slot = find_slot_by_id(dom, "out").expect("missing #out");
    assert_eq!(dom.text_content(out_slot), "c=255,0,0,255;b=0,0,255,255");

    let (w, h, rgba) = match renderer.handle_command_sync(HostToRenderer::Capture {
        frame_id,
        max_width: 1280,
        max_height: 720,
    }) {
        RendererToHost::CaptureFrame {
            width,
            height,
            rgba,
            ..
        } => (width, height, rgba),
        other => panic!("unexpected capture reply: {other:?}"),
    };
    assert!(w >= 64 && h >= 64);
    let mut red_pixels = 0usize;
    let mut blue_pixels = 0usize;
    for px in rgba.as_chunks::<4>().0 {
        if px[0] > 200 && px[1] < 50 && px[2] < 50 {
            red_pixels += 1;
        }
        if px[2] > 200 && px[0] < 50 && px[1] < 50 {
            blue_pixels += 1;
        }
    }
    assert!(red_pixels > 100, "expected rasterized red triangle pixels");
    assert!(blue_pixels > 100, "expected WebGL2 blue clear background");
}

#[test]
fn pdf_navigation_renders_native_viewer_with_find_in_page() {
    let pdf = "%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >> endobj\n\
4 0 obj << /Length 44 >> stream\n\
BT /F1 12 Tf 72 720 Td (Hello Browsr PDF) Tj ET\n\
endstream endobj\n\
%%EOF\n";

    let mut renderer = CoreRenderer::new();
    let frame_id = match renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://example.test/sample.pdf".to_owned(),
        html: Some(pdf.to_owned()),
        local_storage_seed: Vec::new(),
    }) {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("unexpected open reply: {other:?}"),
    };

    let found = renderer
        .find_in_page(frame_id, "Hello Browsr PDF", 0)
        .expect("find_in_page failed");
    assert_eq!(found.match_count, 1);
    assert!(!found.highlight_rects.is_empty());
}

#[test]
fn speedometer_todo_workload_parity_boa_and_ecmar() {
    let html = "<!doctype html><html><body>\
        <ul id=\"todos\"></ul>\
        <p id=\"summary\">0</p>\
        </body></html>";

    let ecmar_script = r#"
        var total = 100;
        var active = 0;
        var completed = 0;
        var i = 0;
        while (i < total) {
            var id = "todo-" + i;
            document.appendChild("todos", "li", id, "Todo item " + i);
            var item = document.getElementById(id);
            item.setAttribute("data-done", "false");
            if (i % 2 === 0) {
                item.setAttribute("data-done", "true");
                item.setText("Todo item " + i + " [done]");
                completed = completed + 1;
            } else {
                active = active + 1;
            }
            i = i + 1;
        }
        var summaryText = active + " active / " + completed + " completed";
        document.getElementById("summary").setText(summaryText);
        document.getElementById("summary").getText();
    "#;

    let boa_script = r#"
        var total = 100;
        var active = 0;
        var completed = 0;
        var todos = document.getElementById("todos");
        for (var i = 0; i < total; i++) {
            var item = document.createElement("li");
            item.setAttribute("id", "todo-" + i);
            item.setAttribute("data-done", "false");
            item.setText("Todo item " + i);
            todos.appendChild(item);
            if (i % 2 === 0) {
                item.setAttribute("data-done", "true");
                item.setText("Todo item " + i + " [done]");
                completed = completed + 1;
            } else {
                active = active + 1;
            }
        }
        var summaryText = active + " active / " + completed + " completed";
        var summary = document.getElementById("summary");
        summary.setText(summaryText);
        summaryText;
    "#;

    let mut ecmar_renderer = CoreRenderer::new();
    let ecmar_frame = match ecmar_renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://example.test/todomvc-ecmar".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    }) {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("unexpected ecmar open reply: {other:?}"),
    };
    let ecmar_outcome = ecmar_renderer
        .eval_dom_with_ecmar(ecmar_frame, ecmar_script, 16 * 1024 * 1024, 5_000_000)
        .expect("ecmar todo workload failed");
    assert!(ecmar_outcome.dom_mutations > 0);
    assert_eq!(ecmar_outcome.value, "50 active / 50 completed");
    assert!(
        ecmar_outcome.stats.tier1_compilations > 0 || ecmar_outcome.stats.ic_hits > 0,
        "expected Tier-1 compilation or IC hits, got {:?}",
        ecmar_outcome.stats
    );
    let ecmar_find = ecmar_renderer
        .find_in_page(ecmar_frame, "Todo item 42", 0)
        .expect("ecmar find_in_page failed");
    assert_eq!(ecmar_find.match_count, 1);

    let mut boa_renderer = CoreRenderer::new();
    let boa_frame = match boa_renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 2,
        url: "https://example.test/todomvc-boa".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    }) {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("unexpected boa open reply: {other:?}"),
    };
    let boa_outcome = boa_renderer
        .eval_console_expression(boa_frame, boa_script)
        .expect("boa todo workload failed");
    assert!(!boa_outcome.is_error, "boa error: {}", boa_outcome.value);
    assert_eq!(boa_outcome.value, ecmar_outcome.value);
    let boa_find = boa_renderer
        .find_in_page(boa_frame, "Todo item 42", 0)
        .expect("boa find_in_page failed");
    assert_eq!(boa_find.match_count, 1);
}

#[test]
fn wpt_conformance_css_bidi_canvas_webgl2_eme_smoke() {
    use axp_browser_engine_core::{TextDirection, shape_paragraph};

    // 1. CSS calc() / clamp() + :hover interaction state.
    let html = r#"<!doctype html><html><head><style>
        body { margin: 0; }
        #box {
            width: calc(100px + 20px * 2);
            font-size: clamp(12px, 2vw, 18px);
            position: absolute;
            left: 100px;
            top: 10px;
            height: 40px;
            background: rgb(10, 20, 30);
        }
        #box:hover {
            background: rgb(0, 200, 0);
        }
    </style></head><body>
        <button id="box">calc</button>
        <canvas id="c" width="64" height="64"></canvas>
        <div id="eme">pending</div>
    </body></html>"#;

    let mut renderer = CoreRenderer::new();
    let frame_id = match renderer.handle_command_sync(HostToRenderer::OpenUrl {
        tab_id: 1,
        url: "https://example.test/wpt-smoke".to_owned(),
        html: Some(html.to_owned()),
        local_storage_seed: Vec::new(),
    }) {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => panic!("unexpected open reply: {other:?}"),
    };

    let box_slot = renderer
        .dom(frame_id)
        .expect("dom")
        .iter_slots()
        .find(|s| s.attr("id") == Some("box"))
        .expect("box slot")
        .slot_index;
    let box_rect = renderer
        .layout(frame_id)
        .expect("layout")
        .get(box_slot)
        .expect("box layout")
        .bounds;
    assert!(
        (box_rect.width - 140.0).abs() < 0.5,
        "width={}",
        box_rect.width
    );
    let font_size = renderer
        .styles(frame_id)
        .expect("styles")
        .get(&box_slot)
        .expect("box style")
        .font_size;
    assert!(
        (12.0..=18.0).contains(&font_size),
        "expected clamp font-size in [12, 18], got {font_size}"
    );

    let _ = renderer
        .handle_input_event(
            frame_id,
            axp_browser_ipc::WireInputEvent::PointerMove {
                x: (box_rect.x + 20.0) as u32,
                y: (box_rect.y + 15.0) as u32,
            },
        )
        .expect("pointer move");
    let hover_bg = renderer
        .styles(frame_id)
        .expect("styles")
        .get(&box_slot)
        .and_then(|s| s.background);
    assert_eq!(
        hover_bg,
        Some(Color {
            r: 0,
            g: 200,
            b: 0,
            a: 255,
        })
    );

    // 2. BiDi RTL text shaping.
    let runs = shape_paragraph("مرحبا hello", TextDirection::Ltr, 16.0);
    assert!(
        runs.iter().any(|r| r.direction == TextDirection::Rtl),
        "expected at least one RTL run in {runs:?}"
    );

    // 3. Canvas 2D / WebGL2 mutual exclusion + EME ClearKey.
    assert!(assert_canvas_webgl2_and_eme(&mut renderer, frame_id).is_ok());
}

fn assert_canvas_webgl2_and_eme(
    renderer: &mut CoreRenderer,
    frame_id: u64,
) -> Result<(), CoreEngineError> {
    let js_res = renderer.eval_console_expression(
        frame_id,
        r#"
                var canvas = document.getElementById('c');
                var c2d = canvas.getContext('2d');
                var gl2 = canvas.getContext('webgl2');
                var exclusive = (c2d !== null) && (gl2 === null);
                var emeOk = false;
                navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{ initDataTypes: ['cenc'] }])
                    .then(function(access) { return access.createMediaKeys(); })
                    .then(function(keys) {
                        var session = keys.createSession();
                        return session.generateRequest('cenc', new Uint8Array([1, 2, 3, 4]));
                    })
                    .then(function() {
                        emeOk = true;
                        document.getElementById('eme').setText('ok');
                    });
                exclusive ? 'canvas-exclusive-ok' : 'canvas-exclusive-fail';
            "#,
    )?;
    assert!(!js_res.is_error, "js error: {}", js_res.value);
    assert_eq!(js_res.value, "canvas-exclusive-ok");
    let eme_find = renderer.find_in_page(frame_id, "ok", 0)?;
    assert!(
        eme_find.match_count >= 1,
        "expected EME ClearKey promise chain to settle and write 'ok'"
    );
    Ok(())
}

#[tokio::test]
async fn shaped_bidi_and_cjk_layout_and_capture_end_to_end() -> TestResult {
    use axp_browser_engine_core::{
        TextDirection, detect_base_direction, measure_text_block, needs_shaping, shape_paragraph,
    };

    let mixed = "Hello مرحبا 日本語";
    assert!(needs_shaping(mixed));
    assert_eq!(detect_base_direction(mixed), TextDirection::Ltr);
    assert_eq!(detect_base_direction("مرحبا Hello"), TextDirection::Rtl);

    let latin_only = "Hello World";
    assert!(!needs_shaping(latin_only));

    let (latin_w, _) = measure_text_block(None, "AAA", 16.0, None);
    let (cjk_w, _) = measure_text_block(None, "日本語", 16.0, None);
    assert!(
        cjk_w > latin_w,
        "expected CJK shaped width ({cjk_w}) > ASCII width ({latin_w})"
    );

    let runs = shape_paragraph(mixed, TextDirection::Ltr, 16.0);
    assert!(runs.iter().any(|r| r.direction == TextDirection::Rtl));

    let html = format!(
        r#"<!doctype html><html><body style="font-size: 16px;">
            <p id="mixed">{mixed}</p>
            <p id="rtl">السلام عليكم</p>
        </body></html>"#
    );
    let (mut host_tx, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let renderer_task =
        tokio::spawn(async move { renderer.serve_loop(renderer_tx, "bidi-test").await });

    host_tx.handshake_host("bidi-test").await?;
    host_tx
        .send_request(&WireRequest {
            request_id: 1,
            command: HostToRenderer::OpenUrl {
                tab_id: 1,
                url: "https://example.test/bidi".to_owned(),
                html: Some(html),
                local_storage_seed: Vec::new(),
            },
        })
        .await?;
    let frame_id = match host_tx.recv_response().await?.reply {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    host_tx
        .send_request(&WireRequest {
            request_id: 2,
            command: HostToRenderer::Capture {
                frame_id,
                max_width: 320,
                max_height: 160,
            },
        })
        .await?;
    match host_tx.recv_response().await?.reply {
        RendererToHost::CaptureFrame {
            width,
            height,
            rgba,
            ..
        } => {
            assert_eq!((width, height), (320, 160));
            assert_eq!(rgba.len(), 320 * 160 * 4);
        }
        other => return Err(format!("unexpected Capture reply: {other:?}").into()),
    }

    drop(host_tx);
    renderer_task.await??;
    Ok(())
}

#[tokio::test]
async fn push_video_frame_composites_pixels_into_capture() -> Result<(), Box<dyn std::error::Error>>
{
    let html = "<!doctype html><html><body style=\"margin:0;background:#000000\">\
        <video id=\"v\" width=\"64\" height=\"64\" style=\"display:block;width:64px;height:64px\"></video>\
        </body></html>"
        .to_owned();
    let dom = parse_html_chunked(&html);
    let video_slot = dom
        .iter_slots()
        .find(|s| s.tag().is_some_and(|t| t.eq_ignore_ascii_case("video")))
        .map(|s| s.slot_index)
        .ok_or("missing video slot")?;

    let mut renderer = CoreRenderer::new();
    let nav = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "https://example.test/video".to_owned(),
            html: Some(html),
            local_storage_seed: Vec::new(),
        })
        .await;
    let frame_id = match nav {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    // Push a solid bright green 2x2 RGBA video frame.
    let mut green = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        green.extend_from_slice(&[0, 255, 0, 255]);
    }
    renderer.push_video_frame(frame_id, video_slot, 2, 2, green)?;

    let cap = renderer
        .handle_command(HostToRenderer::Capture {
            frame_id,
            max_width: 1280,
            max_height: 720,
        })
        .await;
    match cap {
        RendererToHost::CaptureFrame {
            width,
            height,
            rgba,
            ..
        } => {
            assert_eq!((width, height), (1280, 720));
            let px = ((16 * width + 16) * 4) as usize;
            assert!(
                rgba[px + 1] > 200 && rgba[px] < 40 && rgba[px + 2] < 40,
                "expected composited green video pixel, got {:?}",
                &rgba[px..px + 4]
            );
        }
        other => return Err(format!("unexpected Capture reply: {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn allow_jit_false_disables_wasm_lazily_with_security_error()
-> Result<(), Box<dyn std::error::Error>> {
    let mut renderer = CoreRenderer::new();
    renderer.set_allow_jit(false);
    let open = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "https://example.test/no-jit".to_owned(),
            html: Some("<!doctype html><html><body><p>no-jit</p></body></html>".to_owned()),
            local_storage_seed: Vec::new(),
        })
        .await;
    let frame_id = match open {
        RendererToHost::Navigated { frame_id, .. } => frame_id,
        other => return Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    };

    let check_outcome = renderer.eval_script(
        frame_id,
        r#"
        const out = [];
        out.push("typeof:" + (typeof WebAssembly));
        try {
            new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
            out.push("ctor:unexpected_ok");
        } catch (e) {
            out.push("ctor:" + (e && e.name ? e.name : String(e)));
        }
        for (const item of out) console.log(item);
        "#,
    )?;
    assert!(
        check_outcome
            .console_logs
            .iter()
            .any(|l| l == "typeof:object"),
        "expected WebAssembly global present, got {:?}",
        check_outcome.console_logs
    );
    assert!(
        check_outcome
            .console_logs
            .iter()
            .any(|l| l == "ctor:SecurityError"),
        "expected SecurityError from WebAssembly.Module ctor, got {:?}",
        check_outcome.console_logs
    );

    let mut dom = axp_browser_engine_core::parse_html_chunked(
        r#"<!doctype html><html><body><script>
            const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]);
            try {
                new WebAssembly.Module(bytes);
                console.log("ctor:unexpected_ok");
            } catch (e) {
                console.log("ctor:" + (e && e.name ? e.name : String(e)));
            }
            WebAssembly.compile(bytes).then(
                function() { console.log("compile:unexpected_ok"); },
                function(e) { console.log("compile:" + (e && e.name ? e.name : String(e))); }
            );
            WebAssembly.instantiate(bytes).then(
                function() { console.log("instantiate:unexpected_ok"); },
                function(e) { console.log("instantiate:" + (e && e.name ? e.name : String(e))); }
            );
        </script></body></html>"#,
    );
    let limits = axp_browser_engine_core::JsLimits {
        allow_jit: false,
        ..axp_browser_engine_core::JsLimits::default()
    };
    let doc_out = axp_browser_engine_core::execute_document_scripts(&mut dom, limits)?;
    assert!(
        doc_out
            .console_logs
            .iter()
            .any(|l| l == "ctor:SecurityError"),
        "expected ctor:SecurityError, got {:?}",
        doc_out.console_logs
    );
    assert!(
        doc_out
            .console_logs
            .iter()
            .any(|l| l == "compile:SecurityError"),
        "expected compile:SecurityError, got {:?}",
        doc_out.console_logs
    );
    assert!(
        doc_out
            .console_logs
            .iter()
            .any(|l| l == "instantiate:SecurityError"),
        "expected instantiate:SecurityError, got {:?}",
        doc_out.console_logs
    );
    Ok(())
}

async fn open_test_page(
    renderer: &mut CoreRenderer,
    url: &str,
    html: &str,
) -> Result<(u64, u64, u64), Box<dyn std::error::Error>> {
    let open = renderer
        .handle_command(HostToRenderer::OpenUrl {
            tab_id: 1,
            url: url.to_owned(),
            html: Some(html.to_owned()),
            local_storage_seed: Vec::new(),
        })
        .await;
    match open {
        RendererToHost::Navigated {
            frame_id,
            origin_id,
            document_epoch,
            ..
        } => Ok((frame_id, origin_id, document_epoch)),
        other => Err(format!("unexpected OpenUrl reply: {other:?}").into()),
    }
}

async fn find_node_ref(
    renderer: &mut CoreRenderer,
    frame_id: u64,
    query: &str,
) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    let found = renderer
        .handle_command(HostToRenderer::Find {
            frame_id,
            query: query.to_owned(),
            limit: 4,
        })
        .await;
    match found {
        RendererToHost::FindResult { matches, .. } => matches
            .first()
            .map(|m| (m.slot_index, m.slot_generation))
            .ok_or_else(|| format!("node `{query}` not found").into()),
        other => Err(format!("unexpected Find reply: {other:?}").into()),
    }
}

async fn run_act(
    renderer: &mut CoreRenderer,
    ids: (u64, u64, u64),
    target: (u32, u32),
    op: axp_browser_ipc::WireActionOp,
) -> RendererToHost {
    renderer
        .handle_command(HostToRenderer::Act {
            frame_id: ids.0,
            origin_id: ids.1,
            document_epoch: ids.2,
            control_generation: 0,
            slot_index: target.0,
            slot_generation: target.1,
            op,
        })
        .await
}

#[tokio::test]
async fn unit3_action_ops_interactability_and_scroll() -> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::WireActionOp;

    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <button id="btn">Click</button>
        <input id="ro" readonly value="fixed">
        <div inert><button id="inert-btn">Blocked</button></div>
        <select id="sel"><option value="a">A</option><option value="b">B</option></select>
    </body></html>"#;
    let ids = open_test_page(&mut renderer, "https://example.test/u3", html).await?;

    let btn = find_node_ref(&mut renderer, ids.0, "Click").await?;
    let ro = find_node_ref(&mut renderer, ids.0, "fixed").await?;
    let inert = find_node_ref(&mut renderer, ids.0, "Blocked").await?;
    let sel = find_node_ref(&mut renderer, ids.0, "select").await?;

    for op in [
        WireActionOp::Hover,
        WireActionOp::DoubleClick,
        WireActionOp::RightClick,
        WireActionOp::KeyDown {
            key: "Enter".to_owned(),
        },
        WireActionOp::Scroll { dx: 0.0, dy: 40.0 },
    ] {
        let out = run_act(&mut renderer, ids, btn, op).await;
        assert!(
            matches!(out, RendererToHost::ActionOutcome { applied: true, .. }),
            "expected applied:true, got {out:?}"
        );
    }

    let sel_out = run_act(
        &mut renderer,
        ids,
        sel,
        WireActionOp::SelectOption {
            value: "b".to_owned(),
        },
    )
    .await;
    assert!(matches!(
        sel_out,
        RendererToHost::ActionOutcome { applied: true, .. }
    ));

    let bad_scroll = run_act(
        &mut renderer,
        ids,
        btn,
        WireActionOp::Scroll {
            dx: f32::NAN,
            dy: 0.0,
        },
    )
    .await;
    assert!(matches!(
        bad_scroll,
        RendererToHost::ActionOutcome { applied: false, .. }
    ));

    let ro_out = run_act(
        &mut renderer,
        ids,
        ro,
        WireActionOp::InputText {
            text: "nope".to_owned(),
        },
    )
    .await;
    assert!(matches!(
        ro_out,
        RendererToHost::ActionOutcome {
            applied: false,
            detail: Some(ref d),
            ..
        } if d.contains("readonly")
    ));

    let inert_out = run_act(&mut renderer, ids, inert, WireActionOp::Activate).await;
    assert!(matches!(
        inert_out,
        RendererToHost::ActionOutcome {
            applied: false,
            detail: Some(ref d),
            ..
        } if d.contains("inert")
    ));
    Ok(())
}

#[tokio::test]
async fn unit3_js_dialogs_record_bounded_events_and_auto_dismiss()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::{WireActionOp, WireDialogKind};

    let long_msg = "x".repeat(3_000);
    let mut dom = axp_browser_engine_core::parse_html_chunked(&format!(
        r#"<!doctype html><html><body><script>
            alert("{long_msg}");
            const c = confirm("sure?");
            const p = prompt("name?", "anon");
            console.log("c:" + c + "|p:" + p);
        </script></body></html>"#
    ));
    let out = axp_browser_engine_core::execute_document_scripts(
        &mut dom,
        axp_browser_engine_core::JsLimits::default(),
    )?;
    assert_eq!(out.dialogs.len(), 3);
    assert_eq!(out.dialogs[0].kind, WireDialogKind::Alert);
    assert_eq!(out.dialogs[0].message.len(), 2_048);
    assert!(out.dialogs[0].accepted);
    assert_eq!(out.dialogs[1].kind, WireDialogKind::Confirm);
    assert!(!out.dialogs[1].accepted);
    assert_eq!(out.dialogs[2].kind, WireDialogKind::Prompt);
    assert_eq!(out.dialogs[2].default_value.as_deref(), Some("anon"));
    assert!(!out.dialogs[2].accepted);
    assert!(out.console_logs.iter().any(|l| l == "c:false|p:null"));

    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <button id="d" onclick="alert('clicked!')">Trigger</button>
    </body></html>"#;
    let (fid, oid, epoch) = open_test_page(&mut renderer, "https://example.test/dlg", html).await?;
    let (btn_s, btn_g) = find_node_ref(&mut renderer, fid, "Trigger").await?;
    let reply = renderer
        .handle_command(HostToRenderer::Act {
            frame_id: fid,
            origin_id: oid,
            document_epoch: epoch,
            control_generation: 0,
            slot_index: btn_s,
            slot_generation: btn_g,
            op: WireActionOp::Activate,
        })
        .await;
    match reply {
        RendererToHost::ActionOutcome {
            applied: true,
            dialogs,
            ..
        } => {
            assert_eq!(dialogs.len(), 1);
            assert_eq!(dialogs[0].kind, WireDialogKind::Alert);
            assert_eq!(dialogs[0].message, "clicked!");
        }
        other => return Err(format!("unexpected ActionOutcome: {other:?}").into()),
    }
    Ok(())
}

#[test]
fn unit4_project_state_flags_and_head_tail_budget() {
    let mut rows = String::new();
    for i in 0..25 {
        rows.push_str(&format!("<p>Row {i}</p>"));
    }
    let html = format!(
        r#"<!doctype html><html><body>
            <button disabled>Locked</button>
            <button aria-expanded="true">Menu</button>
            <input type="checkbox" checked>
            {rows}
            <button id="footer-submit">Submit</button>
        </body></html>"#
    );
    let dom = axp_browser_engine_core::parse_html_chunked(&html);
    let patch = axp_browser_engine_core::project_snapshot(&dom, 1, 1, 1, 1, 1, 14);
    assert_eq!(patch.nodes.len(), 14);

    let locked = patch
        .nodes
        .iter()
        .find(|n| n.label == "Locked")
        .expect("head Locked button retained");
    assert_eq!(locked.enabled, Some(false));

    let menu = patch
        .nodes
        .iter()
        .find(|n| n.label == "Menu")
        .expect("head Menu button retained");
    assert_eq!(menu.expanded, Some(true));

    let cb = patch
        .nodes
        .iter()
        .find(|n| n.role == "textbox")
        .expect("head checked input retained");
    assert_eq!(cb.selected, Some(true));

    assert!(
        patch.nodes.iter().any(|n| n.label == "Submit"),
        "tail footer Submit button must survive 80/20 head/tail budget: {:?}",
        patch.nodes.iter().map(|n| &n.label).collect::<Vec<_>>()
    );
}

#[test]
fn unit6_resize_observer_delivers_entries_and_honors_unobserve_disconnect()
-> Result<(), Box<dyn std::error::Error>> {
    let mut dom = axp_browser_engine_core::parse_html_chunked(
        r#"<!doctype html><html><body>
            <div id="box" width="320" height="180"></div>
            <div id="other" width="100" height="50"></div>
            <script>
                const events = [];
                const record = function(entries) {
                    for (const e of entries) {
                        events.push(
                            e.contentRect.width + "x" + e.contentRect.height
                            + "|b:" + e.borderBoxSize[0].inlineSize
                            + "|c:" + e.contentBoxSize[0].blockSize
                        );
                    }
                };
                const ro = new ResizeObserver(record);
                const ro2 = new ResizeObserver(record);
                const box = document.getElementById("box");
                const other = document.getElementById("other");
                ro.observe(box);
                ro.unobserve(box);
                ro.disconnect();
                ro2.observe(box);
                ro.observe(other);
                Promise.resolve().then(function() {
                    console.log("ro:" + events.join(","));
                });
            </script>
        </body></html>"#,
    );
    let out = axp_browser_engine_core::execute_document_scripts(
        &mut dom,
        axp_browser_engine_core::JsLimits::default(),
    )?;
    assert!(
        out.console_logs
            .iter()
            .any(|l| l == "ro:320x180|b:320|c:180,100x50|b:100|c:50"),
        "expected ResizeObserver entries, got {:?}",
        out.console_logs
    );
    Ok(())
}

#[tokio::test]
async fn engine_drag_and_drop_dispatches_full_event_sequence()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::WireActionOp;

    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <button id="src">Source</button>
        <button id="dst">Target</button>
        <button id="dis" disabled>Disabled</button>
        <script>
            const log = [];
            const src = document.getElementById("src");
            const dst = document.getElementById("dst");
            src.addEventListener("dragstart", (e) => log.push("src:" + e.type));
            dst.addEventListener("dragover", (e) => log.push("dst:" + e.type));
            dst.addEventListener("drop", (e) => log.push("dst:" + e.type));
            src.addEventListener("dragend", (e) => {
                log.push("src:" + e.type);
                dst.textContent = log.join(",");
            });
        </script>
    </body></html>"#;
    let ids = open_test_page(&mut renderer, "https://example.test/dnd", html).await?;
    let src = find_node_ref(&mut renderer, ids.0, "Source").await?;
    let dst = find_node_ref(&mut renderer, ids.0, "Target").await?;
    let dis = find_node_ref(&mut renderer, ids.0, "Disabled").await?;

    let ok_out = run_act(
        &mut renderer,
        ids,
        src,
        WireActionOp::DragAndDrop {
            target_slot_index: dst.0,
            target_slot_generation: dst.1,
        },
    )
    .await;
    assert!(
        matches!(ok_out, RendererToHost::ActionOutcome { applied: true, .. }),
        "expected drag_and_drop applied:true, got {ok_out:?}"
    );

    let rejected_disabled = run_act(
        &mut renderer,
        ids,
        src,
        WireActionOp::DragAndDrop {
            target_slot_index: dis.0,
            target_slot_generation: dis.1,
        },
    )
    .await;
    assert!(
        matches!(
            rejected_disabled,
            RendererToHost::ActionOutcome { applied: false, .. }
        ),
        "expected disabled target rejection, got {rejected_disabled:?}"
    );

    let rejected_stale = run_act(
        &mut renderer,
        ids,
        src,
        WireActionOp::DragAndDrop {
            target_slot_index: dst.0,
            target_slot_generation: dst.1.saturating_add(99),
        },
    )
    .await;
    assert!(
        matches!(
            rejected_stale,
            RendererToHost::ActionOutcome { applied: false, .. }
        ),
        "expected stale target rejection, got {rejected_stale:?}"
    );

    let observed = renderer
        .handle_command(HostToRenderer::Observe {
            frame_id: ids.0,
            max_nodes: 64,
            since_cursor: None,
        })
        .await;
    let text = format!("{observed:?}");
    assert!(
        text.contains("src:dragstart,dst:dragover,dst:drop,src:dragend"),
        "expected ordered drag event sequence in DOM, got {text}"
    );
    Ok(())
}

#[tokio::test]
async fn upload_file_sets_fakepath_dispatches_events_and_rejects_invalid()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::WireActionOp;

    let mut renderer = CoreRenderer::new();
    let html = r#"<!doctype html><html><body>
        <input id="picker" type="file" aria-label="Picker">
        <input id="plain" type="text" aria-label="Plain">
        <div id="log"></div>
        <script>
            const p = document.getElementById('picker');
            const log = document.getElementById('log');
            p.addEventListener('input', () => { log.textContent += 'input:' + p.value + ';'; });
            p.addEventListener('change', () => { log.textContent += 'change;'; });
        </script>
    </body></html>"#;
    let ids = open_test_page(&mut renderer, "https://upload.test/", html).await?;
    let picker = find_node_ref(&mut renderer, ids.0, "Picker").await?;
    let plain = find_node_ref(&mut renderer, ids.0, "Plain").await?;

    let ok = run_act(
        &mut renderer,
        ids,
        picker,
        WireActionOp::UploadFile {
            filename: "../../secret/doc.pdf".to_owned(),
            bytes: b"%PDF-1.7".to_vec(),
        },
    )
    .await;
    assert!(
        matches!(
            ok,
            RendererToHost::ActionOutcome {
                applied: true,
                detail: Some(ref d),
                ..
            } if d == "uploaded doc.pdf (8 bytes)"
        ),
        "expected sanitized upload outcome, got {ok:?}"
    );

    let wrong_type = run_act(
        &mut renderer,
        ids,
        plain,
        WireActionOp::UploadFile {
            filename: "a.txt".to_owned(),
            bytes: b"x".to_vec(),
        },
    )
    .await;
    assert!(matches!(
        wrong_type,
        RendererToHost::ActionOutcome { applied: false, .. }
    ));

    let too_big = run_act(
        &mut renderer,
        ids,
        picker,
        WireActionOp::UploadFile {
            filename: "big.bin".to_owned(),
            bytes: vec![0u8; axp_browser_ipc::MAX_UPLOAD_FILE_BYTES + 1],
        },
    )
    .await;
    assert!(matches!(
        too_big,
        RendererToHost::ActionOutcome { applied: false, .. }
    ));

    let observed = renderer
        .handle_command(HostToRenderer::Observe {
            frame_id: ids.0,
            max_nodes: 64,
            since_cursor: None,
        })
        .await;
    let text = format!("{observed:?}");
    assert!(
        text.contains("input:C:\\\\fakepath\\\\doc.pdf;change;")
            || text.contains("input:C:\\fakepath\\doc.pdf;change;"),
        "expected fakepath input+change events, got {text}"
    );
    Ok(())
}

#[test]
fn projection_emits_focused_and_selected_false_states() {
    use axp_browser_engine_core::project_snapshot_with_layout_and_focus;

    let html = r#"<!doctype html><html><body>
        <button id="b1">One</button>
        <button id="b2">Two</button>
        <input id="cb" type="checkbox">
        <input id="rd" type="radio" checked>
        <select id="sel">
            <option id="o1" value="1">First</option>
            <option id="o2" value="2" selected>Second</option>
        </select>
        <div id="tab1" aria-selected="false">Tab1</div>
        <div id="tab2" aria-selected="true">Tab2</div>
    </body></html>"#;
    let dom = parse_html_chunked(html);
    let styles = compute_styles(&dom);
    let layout = compute_layout(&dom, &styles, Viewport::default());
    let b1 = find_slot_by_id(&dom, "b1").unwrap_or(0);
    let b2 = find_slot_by_id(&dom, "b2").unwrap_or(0);
    let cb = find_slot_by_id(&dom, "cb").unwrap_or(0);
    let rd = find_slot_by_id(&dom, "rd").unwrap_or(0);
    let o1 = find_slot_by_id(&dom, "o1").unwrap_or(0);
    let o2 = find_slot_by_id(&dom, "o2").unwrap_or(0);
    let tab1 = find_slot_by_id(&dom, "tab1").unwrap_or(0);
    let tab2 = find_slot_by_id(&dom, "tab2").unwrap_or(0);

    let patch = project_snapshot_with_layout_and_focus(
        &dom,
        &layout,
        &styles,
        1,
        1,
        1,
        1,
        1,
        100,
        Some(b1),
    );
    let find_node = |slot: u32| patch.nodes.iter().find(|n| n.slot_index == slot);
    assert_eq!(find_node(b1).and_then(|n| n.focused), Some(true));
    assert_eq!(find_node(b2).and_then(|n| n.focused), Some(false));
    assert_eq!(find_node(cb).and_then(|n| n.selected), Some(false));
    assert_eq!(find_node(rd).and_then(|n| n.selected), Some(true));
    assert_eq!(find_node(o1).and_then(|n| n.selected), Some(false));
    assert_eq!(find_node(o2).and_then(|n| n.selected), Some(true));
    assert_eq!(find_node(tab1).and_then(|n| n.selected), Some(false));
    assert_eq!(find_node(tab2).and_then(|n| n.selected), Some(true));
}

#[tokio::test]
async fn input_text_opts_and_set_date_actions() -> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_engine_core::CoreRenderer;
    use axp_browser_ipc::{
        FramedTransport, HostToRenderer, RendererToHost, WireActionOp, WireObservation, WireRequest,
    };

    let html = r#"<html><body><form id="supplier-form">
        <input id="supplier" name="supplier_name" type="text" value="old value">
        <input id="notes" name="notes" type="text" value="n1">
        <input id="d" type="date"><input id="t" type="time"><input id="dt" type="datetime-local">
    </form></body></html>"#;
    let (mut host, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let srv = tokio::spawn(async move {
        let _ = renderer.serve_loop(renderer_tx, "build-test").await;
    });
    host.handshake_host("build-test").await?;
    host.send_request(&WireRequest {
        request_id: 1,
        command: HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "http://127.0.0.1:8080/b03".to_owned(),
            html: Some(html.to_owned()),
            local_storage_seed: Vec::new(),
        },
    })
    .await?;
    let RendererToHost::Navigated {
        frame_id,
        origin_id,
        document_epoch,
        ..
    } = host.recv_response().await?.reply
    else {
        return Err("expected Navigated".into());
    };
    host.send_request(&WireRequest {
        request_id: 2,
        command: HostToRenderer::Observe {
            frame_id,
            since_cursor: None,
            max_nodes: 64,
        },
    })
    .await?;
    let RendererToHost::Observation(WireObservation::Patch(patch)) =
        host.recv_response().await?.reply
    else {
        return Err("expected Observation patch".into());
    };
    let supplier = patch
        .nodes
        .iter()
        .find(|n| n.role == "textbox")
        .ok_or("missing textbox")?;
    let mk_act = |id, op| WireRequest {
        request_id: id,
        command: HostToRenderer::Act {
            frame_id,
            origin_id,
            document_epoch,
            control_generation: 0,
            slot_index: supplier.slot_index,
            slot_generation: supplier.slot_generation,
            op,
        },
    };
    host.send_request(&mk_act(
        3,
        WireActionOp::InputTextOpts {
            text: "Fresh Corp".to_owned(),
            clear_first: true,
            submit_enter: true,
        },
    ))
    .await?;
    match host.recv_response().await?.reply {
        RendererToHost::HttpPostRequest {
            url, payload_json, ..
        } => {
            assert!(url.ends_with("/b03/submit"), "unexpected url: {url}");
            assert!(
                payload_json.contains("Fresh Corp"),
                "missing text: {payload_json}"
            );
        }
        other => return Err(format!("expected HttpPostRequest, got {other:?}").into()),
    }
    host.send_request(&mk_act(
        4,
        WireActionOp::SetDate {
            value: "2026-12-21".to_owned(),
        },
    ))
    .await?;
    let RendererToHost::ActionOutcome { applied, .. } = host.recv_response().await?.reply else {
        return Err("expected ActionOutcome".into());
    };
    assert!(!applied, "SetDate must reject text input");
    srv.abort();
    Ok(())
}

async fn open_form_test_session(
    html: &str,
) -> Result<
    (
        axp_browser_ipc::FramedTransport,
        tokio::task::JoinHandle<()>,
        u64,
        u64,
        u64,
        Vec<axp_browser_ipc::WireNodeEntry>,
    ),
    Box<dyn std::error::Error>,
> {
    use axp_browser_engine_core::CoreRenderer;
    use axp_browser_ipc::{
        FramedTransport, HostToRenderer, RendererToHost, WireObservation, WireRequest,
    };

    let (mut host, renderer_tx) = FramedTransport::pair()?;
    let mut renderer = CoreRenderer::new();
    let srv = tokio::spawn(async move {
        let _ = renderer.serve_loop(renderer_tx, "build-test").await;
    });
    host.handshake_host("build-test").await?;
    host.send_request(&WireRequest {
        request_id: 1,
        command: HostToRenderer::OpenUrl {
            tab_id: 1,
            url: "http://127.0.0.1:8080/form".to_owned(),
            html: Some(html.to_owned()),
            local_storage_seed: Vec::new(),
        },
    })
    .await?;
    let RendererToHost::Navigated {
        frame_id,
        origin_id,
        document_epoch,
        ..
    } = host.recv_response().await?.reply
    else {
        return Err("expected Navigated".into());
    };
    host.send_request(&WireRequest {
        request_id: 2,
        command: HostToRenderer::Observe {
            frame_id,
            since_cursor: None,
            max_nodes: 64,
        },
    })
    .await?;
    let RendererToHost::Observation(WireObservation::Patch(patch)) =
        host.recv_response().await?.reply
    else {
        return Err("expected Observation patch".into());
    };
    Ok((host, srv, frame_id, origin_id, document_epoch, patch.nodes))
}

#[tokio::test]
async fn textarea_submit_enter_and_prevent_default() -> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::{HostToRenderer, RendererToHost, WireActionOp, WireRequest};

    let html = r#"<html><body><form id="f" action="/save">
        <textarea id="bio" name="bio"></textarea>
        <input id="q" name="q" type="text">
    </form><script>
        document.getElementById('q').addEventListener('keydown', function (e) {
            if (e.key === 'Enter') { e.preventDefault(); }
        });
    </script></body></html>"#;
    let (mut host, srv, frame_id, origin_id, document_epoch, nodes) =
        open_form_test_session(html).await?;
    let textboxes: Vec<_> = nodes.iter().filter(|n| n.role == "textbox").collect();
    let textarea = textboxes.first().ok_or("missing textarea")?;
    let input_q = textboxes.get(1).ok_or("missing input q")?;
    let mk_act = |id, slot_index, slot_generation, op| WireRequest {
        request_id: id,
        command: HostToRenderer::Act {
            frame_id,
            origin_id,
            document_epoch,
            control_generation: 0,
            slot_index,
            slot_generation,
            op,
        },
    };
    host.send_request(&mk_act(
        3,
        textarea.slot_index,
        textarea.slot_generation,
        WireActionOp::InputTextOpts {
            text: "line1".to_owned(),
            clear_first: true,
            submit_enter: true,
        },
    ))
    .await?;
    assert!(
        matches!(
            host.recv_response().await?.reply,
            RendererToHost::ActionOutcome { applied: true, .. }
        ),
        "textarea submit_enter must not emit HttpPostRequest"
    );
    host.send_request(&mk_act(
        4,
        input_q.slot_index,
        input_q.slot_generation,
        WireActionOp::InputTextOpts {
            text: "hello".to_owned(),
            clear_first: true,
            submit_enter: true,
        },
    ))
    .await?;
    assert!(
        matches!(
            host.recv_response().await?.reply,
            RendererToHost::ActionOutcome { applied: true, .. }
        ),
        "keydown preventDefault must suppress HttpPostRequest"
    );
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn set_date_accepts_iso_seconds() -> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_ipc::{HostToRenderer, RendererToHost, WireActionOp, WireRequest};

    let html = r#"<html><body><form id="f" action="/save">
        <input id="t" name="t" type="time">
        <input id="dt" name="dt" type="datetime-local">
    </form></body></html>"#;
    let (mut host, srv, frame_id, origin_id, document_epoch, nodes) =
        open_form_test_session(html).await?;
    let textboxes: Vec<_> = nodes.iter().filter(|n| n.role == "textbox").collect();
    let time_node = textboxes.first().ok_or("missing time input")?;
    let dt_node = textboxes.get(1).ok_or("missing datetime-local input")?;
    let mk_act = |id, slot_index, slot_generation, value: &str| WireRequest {
        request_id: id,
        command: HostToRenderer::Act {
            frame_id,
            origin_id,
            document_epoch,
            control_generation: 0,
            slot_index,
            slot_generation,
            op: WireActionOp::SetDate {
                value: value.to_owned(),
            },
        },
    };
    host.send_request(&mk_act(
        3,
        time_node.slot_index,
        time_node.slot_generation,
        "14:30:59",
    ))
    .await?;
    assert!(matches!(
        host.recv_response().await?.reply,
        RendererToHost::ActionOutcome { applied: true, .. }
    ));
    host.send_request(&mk_act(
        4,
        dt_node.slot_index,
        dt_node.slot_generation,
        "2026-12-21T14:30:59",
    ))
    .await?;
    assert!(matches!(
        host.recv_response().await?.reply,
        RendererToHost::ActionOutcome { applied: true, .. }
    ));
    srv.abort();
    Ok(())
}
