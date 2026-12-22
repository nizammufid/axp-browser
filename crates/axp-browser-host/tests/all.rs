//! Consolidated integration tests for `axp-browser-host`.

use axp_browser_host::{
    ActRequest, ControlArbiter, DEFAULT_TAKEOVER_DRAIN_MS, EngineAdapter, FrameEntry, FrameTree,
    HostError, InProcessTestAdapter, NO_PARENT, NodeValidityTable, ObserveConsistency, RectF32,
    SocketPairAdapter, ValidityEntry, host_protocol_version, serve_renderer_loop,
};
use axp_browser_ipc::{
    FramedTransport, WireActionOp, WireNodeEntry, WireObservation, WireProjectionPatch,
};
use axp_browser_present::PresentationMode;
use axp_browser_proto::ControlOwner;

#[test]
fn host_control_and_frame_tree_smoke() -> Result<(), HostError> {
    assert_eq!(host_protocol_version(), "1.0.0");
    assert_eq!(DEFAULT_TAKEOVER_DRAIN_MS, 50);
    assert_eq!(std::mem::size_of::<ValidityEntry>(), 12);

    let mut arbiter = ControlArbiter::default();
    let generation = arbiter.request_human_control();
    assert_eq!(generation, 1);
    assert_eq!(arbiter.owner(), ControlOwner::Human);
    assert_eq!(arbiter.mode(), PresentationMode::HumanControl);

    let mut tree = FrameTree::default();
    tree.upsert(
        1,
        FrameEntry {
            tab_id: 1,
            parent_frame_id: None,
            renderer_pid: 100,
            origin_id: 1,
            document_epoch: 1,
            surface_id: None,
            parent_clip_rect: RectF32 {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
            },
            transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            z_order: 0,
            visible: true,
        },
    );
    assert_eq!(tree.bump_document_epoch(1)?, 2);
    Ok(())
}

#[tokio::test]
async fn socketpair_observe_cached_vs_consistent_catches_mutation() -> Result<(), HostError> {
    let (host_tx, mut renderer_tx) = FramedTransport::pair().expect("socketpair");
    let renderer = InProcessTestAdapter::new();
    let renderer_ctrl = renderer.clone();

    let server = tokio::spawn(async move {
        renderer_tx
            .handshake_renderer("axpb-test")
            .await
            .expect("renderer handshake");
        serve_renderer_loop(renderer_tx, renderer).await
    });

    let host = SocketPairAdapter::connect_loopback(host_tx, "axpb-test").await?;
    let nav = host.open_url(1, "https://example.test").await?;
    assert_eq!(nav.document_epoch, 1);

    let first = host
        .observe_with_consistency(nav.frame_id, ObserveConsistency::Consistent, 64)
        .await?;
    let WireObservation::Patch(first_patch) = first else {
        panic!("expected initial snapshot patch");
    };
    assert_eq!(first_patch.nodes.len(), 1);
    assert_eq!(host.validity_len(nav.frame_id).await, 1);

    // Mutate renderer state without notifying host cache.
    renderer_ctrl.script_mutation(
        nav.frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Submit".to_string(),
            value: None,
            bounds: [10.0, 10.0, 80.0, 30.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;

    // Cached observe returns stale 1-node snapshot without hitting renderer watermark.
    let cached = host
        .observe_with_consistency(nav.frame_id, ObserveConsistency::Cached, 64)
        .await?;
    let WireObservation::Patch(cached_patch) = cached else {
        panic!("expected cached patch");
    };
    assert_eq!(cached_patch.nodes.len(), 1);

    // Consistent observe checks watermark, detects drift, and fetches 2-node snapshot.
    let consistent = host
        .observe_with_consistency(nav.frame_id, ObserveConsistency::Consistent, 64)
        .await?;
    let WireObservation::Patch(consistent_patch) = consistent else {
        panic!("expected refreshed patch");
    };
    assert_eq!(consistent_patch.nodes.len(), 2);
    assert_eq!(host.validity_len(nav.frame_id).await, 2);

    drop(host);
    server.await.expect("server join")?;
    Ok(())
}

#[test]
fn validity_table_rejects_cycles_regressed_generations_and_dangling_children() {
    let mk_entry =
        |slot_index, slot_generation, parent_slot, role: &str, label: &str, size| WireNodeEntry {
            slot_index,
            slot_generation,
            parent_slot,
            role: role.to_owned(),
            label: label.to_owned(),
            value: None,
            bounds: [0.0, 0.0, size, size],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        };
    let mut table = NodeValidityTable::new();
    let initial = WireProjectionPatch {
        frame_id: 1,
        origin_id: 10,
        document_epoch: 1,
        cursor: 1,
        mutation_seq: 1,
        is_snapshot: true,
        omitted_nodes: 0,
        nodes: vec![
            mk_entry(0, 2, NO_PARENT, "document", "Root", 100.0),
            mk_entry(1, 2, 0, "group", "Child", 50.0),
        ],
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    };
    table
        .apply_and_check_patch(1, 10, 1, &initial)
        .expect("initial snapshot valid");

    // Cyclic parent link (0 -> 1 -> 0).
    let cyclic = WireProjectionPatch {
        cursor: 2,
        mutation_seq: 2,
        is_snapshot: false,
        omitted_nodes: 0,
        nodes: vec![mk_entry(0, 2, 1, "document", "Root", 100.0)],
        ..initial.clone()
    };
    let err = table
        .apply_and_check_patch(1, 10, 1, &cyclic)
        .expect_err("cycle must fail");
    assert!(matches!(err, HostError::InvalidPatch(msg) if msg.contains("cyclic")));

    // Regressed slot_generation (2 -> 1).
    let regressed = WireProjectionPatch {
        cursor: 2,
        mutation_seq: 2,
        is_snapshot: false,
        omitted_nodes: 0,
        nodes: vec![mk_entry(1, 1, 0, "group", "Child", 50.0)],
        ..initial.clone()
    };
    let err = table
        .apply_and_check_patch(1, 10, 1, &regressed)
        .expect_err("regressed generation must fail");
    assert!(matches!(err, HostError::InvalidPatch(msg) if msg.contains("regressed")));

    // Removing parent 0 while child 1 survives leaves a dangling child.
    let dangling = WireProjectionPatch {
        cursor: 2,
        mutation_seq: 2,
        is_snapshot: false,
        omitted_nodes: 0,
        nodes: Vec::new(),
        removed_slots: vec![0],
        ..initial
    };
    let err = table
        .apply_and_check_patch(1, 10, 1, &dangling)
        .expect_err("dangling child must fail");
    assert!(matches!(err, HostError::InvalidPatch(msg) if msg.contains("dangling")));

    // Failed patches must leave previously committed entries intact.
    assert_eq!(table.frame_len(1), 2);
    assert_eq!(table.frame_cursor(1), Some(1));
}

#[tokio::test]
async fn push_control_generation_blocks_stale_act_on_renderer() -> Result<(), HostError> {
    let (host_tx, mut renderer_tx) = FramedTransport::pair().expect("socketpair");
    let renderer = InProcessTestAdapter::new();
    let server = tokio::spawn(async move {
        renderer_tx
            .handshake_renderer("axpb-test")
            .await
            .expect("renderer handshake");
        serve_renderer_loop(renderer_tx, renderer).await
    });

    let host = SocketPairAdapter::connect_loopback(host_tx, "axpb-test").await?;
    let nav = host.open_url(1, "https://fence.test").await?;
    let ack = host.push_control_generation(2).await?;
    assert_eq!(ack, 2);

    // Stale action stamped with generation 1 is rejected by renderer fence.
    let stale_err = host
        .act(ActRequest {
            frame_id: nav.frame_id,
            origin_id: nav.origin_id,
            document_epoch: nav.document_epoch,
            control_generation: 1,
            slot_index: 0,
            slot_generation: 1,
            op: WireActionOp::Activate,
        })
        .await
        .expect_err("stale control_generation must fail");
    assert!(matches!(
        stale_err,
        HostError::RendererError { code: 1, .. }
    ));

    // Fresh action stamped with generation 2 succeeds.
    let outcome = host
        .act(ActRequest {
            frame_id: nav.frame_id,
            origin_id: nav.origin_id,
            document_epoch: nav.document_epoch,
            control_generation: 2,
            slot_index: 0,
            slot_generation: 1,
            op: WireActionOp::Activate,
        })
        .await?;
    assert!(outcome.applied);

    drop(host);
    server.await.expect("server join")?;
    Ok(())
}

#[tokio::test]
async fn ipc_drop_fails_in_flight_act_cleanly() -> Result<(), HostError> {
    let (host_tx, mut renderer_tx) = FramedTransport::pair().expect("socketpair");
    let dropper = tokio::spawn(async move {
        renderer_tx
            .handshake_renderer("axpb-test")
            .await
            .expect("renderer handshake");
        let _req = renderer_tx.recv_request().await.expect("recv act request");
        drop(renderer_tx);
    });

    let host = SocketPairAdapter::connect_loopback(host_tx, "axpb-test").await?;
    let err = host
        .act(ActRequest {
            frame_id: 1,
            origin_id: 1,
            document_epoch: 1,
            control_generation: 0,
            slot_index: 0,
            slot_generation: 1,
            op: WireActionOp::Focus,
        })
        .await
        .expect_err("dropped ipc must fail in-flight act");
    assert_eq!(err, HostError::TransportClosed);

    dropper.await.expect("dropper join");
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct TestUnixServer {
    dir: std::path::PathBuf,
    socket_path: std::path::PathBuf,
    adapter: std::sync::Arc<InProcessTestAdapter>,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn spawn_test_unix_server() -> TestResult<TestUnixServer> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{build_browser_app_state, serve_browser_unix_with_shutdown};
    use tokio::sync::oneshot;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-browser-test-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("axp.sock");

    let adapter = Arc::new(InProcessTestAdapter::new());
    let app_state = build_browser_app_state(Arc::clone(&adapter))?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_path = socket_path.clone();
    let task = tokio::spawn(async move {
        serve_browser_unix_with_shutdown(&server_path, app_state, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    for _ in 0..50 {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            return Ok(TestUnixServer {
                dir,
                socket_path,
                adapter,
                shutdown_tx,
                task,
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err("unix socket never became ready".into())
}

async fn shutdown_test_unix_server(server: TestUnixServer) -> TestResult {
    let _ = server.shutdown_tx.send(());
    server.task.await??;
    assert!(
        !server.socket_path.exists(),
        "socket file should be cleaned up"
    );
    let _ = std::fs::remove_dir_all(&server.dir);
    Ok(())
}

async fn open_v1_session(socket_path: &std::path::Path) -> TestResult<(String, String)> {
    let caps: Vec<String> = axp_browser_host::BROWSER_CAPABILITIES
        .iter()
        .map(|cap| format!("tool:{cap}"))
        .collect();
    let open = unix_rpc(
        socket_path,
        "session.open",
        serde_json::json!({
            "protocol_version": "1.0.0",
            "sandbox_tier": "dev-none",
            "capabilities": caps,
        }),
    )
    .await?;
    assert!(open.get("error").is_none(), "session.open error: {open}");
    let sid = open["result"]["session_id"]
        .as_str()
        .ok_or("missing session_id")?
        .to_owned();
    let token = open["result"]["cap_token"]
        .as_str()
        .ok_or("missing cap_token")?
        .to_owned();
    Ok((sid, token))
}

#[tokio::test(flavor = "multi_thread")]
async fn unix_socket_axp_v1_index_state_and_shutdown() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let index = unix_rpc(
        &srv.socket_path,
        "axp.index",
        json!({ "session_id": sid, "cap_token": token }),
    )
    .await?;
    assert!(index.get("error").is_none(), "axp.index error: {index}");
    let caps: Vec<&str> = index["result"]["entries"]
        .as_array()
        .ok_or("missing entries array")?
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    for expected in axp_browser_host::BROWSER_CAPABILITIES {
        assert!(
            caps.contains(expected),
            "missing capability {expected} in {caps:?}"
        );
    }

    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/state" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    for leaf in ["summary", "rev"] {
        let uri = format!("browser://tabs/{tab_id}/{leaf}");
        let resp = unix_rpc(
            &srv.socket_path,
            "state.read",
            json!({ "session_id": sid, "cap_token": token, "uri": uri }),
        )
        .await?;
        assert!(resp.get("error").is_none(), "state.read {leaf}: {resp}");
        assert_eq!(resp["result"]["value"]["tab_id"], tab_id);
    }

    let closed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.close",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    assert_eq!(closed["status"], "exited");
    assert_eq!(closed["result"]["closed"], true);
    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn unix_socket_axp_v1_observe_find_act_and_wait() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/app" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Submit".to_string(),
            value: None,
            bounds: [12.0, 24.0, 100.0, 36.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;

    let obs_consistent = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent" }),
    )
    .await?;
    assert_eq!(obs_consistent["status"], "exited");
    assert_eq!(obs_consistent["result"]["unchanged"], false);
    assert_eq!(
        obs_consistent["result"]["nodes"]
            .as_array()
            .ok_or("missing nodes")?
            .len(),
        2
    );

    let obs_cached = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached" }),
    )
    .await?;
    assert_eq!(obs_cached["status"], "exited");
    assert_eq!(obs_cached["result"]["unchanged"], false);
    assert_eq!(
        obs_cached["result"]["nodes"]
            .as_array()
            .ok_or("missing cached nodes")?
            .len(),
        2
    );

    assert_find_act_and_wait(&srv.socket_path, &sid, &token, tab_id).await?;
    shutdown_test_unix_server(srv).await
}

async fn assert_find_act_and_wait(
    socket_path: &std::path::Path,
    sid: &str,
    token: &str,
    tab_id: u64,
) -> TestResult {
    use serde_json::json;

    let found = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "Submit", "limit": 5 }),
    )
    .await?;
    assert_eq!(found["status"], "exited");
    let valid_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();
    assert_eq!(valid_ref.len(), 128);

    let acted = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.act",
        json!({ "opaque_ref": valid_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(acted["status"], "exited", "valid act failed: {acted}");
    assert_eq!(acted["result"]["applied"], true);
    let post_seq = acted["result"]["mutation_seq"]
        .as_u64()
        .ok_or("missing mutation_seq")?;

    let mut tampered = valid_ref;
    let flipped = if tampered.starts_with('0') { '1' } else { '0' };
    tampered.replace_range(0..1, &flipped.to_string());
    let bad_act = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.act",
        json!({ "opaque_ref": tampered, "action": "activate" }),
    )
    .await?;
    assert_eq!(
        bad_act["status"], "failed",
        "tampered act must fail: {bad_act}"
    );

    let waited = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.wait",
        json!({
            "tab_id": tab_id,
            "min_mutation_seq": post_seq,
            "query": "Submit",
            "timeout_ms": 500
        }),
    )
    .await?;
    assert_eq!(waited["status"], "exited");
    assert_eq!(waited["result"]["satisfied"], true);
    Ok(())
}

async fn run_cap_job(
    socket_path: &std::path::Path,
    sid: &str,
    token: &str,
    name: &str,
    params: serde_json::Value,
) -> TestResult<serde_json::Value> {
    let start = unix_rpc(
        socket_path,
        "job.start",
        serde_json::json!({
            "session_id": sid,
            "cap_token": token,
            "kind": "capability",
            "name": name,
            "params": params,
        }),
    )
    .await?;
    assert!(start.get("error").is_none(), "job.start {name}: {start}");
    let jid = start["result"]["job_id"]
        .as_str()
        .ok_or("missing job_id")?
        .to_owned();

    let mut terminal_status = String::new();
    for _ in 0..100 {
        let status = unix_rpc(
            socket_path,
            "job.status",
            serde_json::json!({ "session_id": sid, "cap_token": token, "job_id": jid }),
        )
        .await?;
        let disc = status["result"]["status"]["status"].as_str().unwrap_or("");
        if matches!(disc, "exited" | "killed" | "failed") {
            terminal_status = disc.to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!terminal_status.is_empty(), "job {name} timed out");

    let sse = unix_http_get(
        socket_path,
        &format!("/job/attach?session_id={sid}&job_id={jid}"),
        Some(token),
    )
    .await?;
    let mut result_val = serde_json::Value::Null;
    for line in sse.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(frame) = serde_json::from_str::<serde_json::Value>(data.trim())
            && frame["kind"] == "result"
        {
            result_val = frame["value"].clone();
        }
    }
    Ok(serde_json::json!({
        "status": terminal_status,
        "result": result_val,
    }))
}

async fn unix_rpc(
    socket_path: &std::path::Path,
    method: &str,
    params: serde_json::Value,
) -> TestResult<serde_json::Value> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    })
    .to_string();
    let req = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let resp_body = unix_http_exchange(socket_path, req.as_bytes()).await?;
    Ok(serde_json::from_str(&resp_body)?)
}

async fn unix_http_get(
    socket_path: &std::path::Path,
    path: &str,
    bearer: Option<&str>,
) -> TestResult<String> {
    let auth = bearer.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n");
    unix_http_exchange(socket_path, req.as_bytes()).await
}

async fn unix_http_exchange(socket_path: &std::path::Path, request: &[u8]) -> TestResult<String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut stream = tokio::net::UnixStream::connect(socket_path).await?;
    stream.write_all(request).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8(raw)?;
    let (headers, body) = text
        .split_once("\r\n\r\n")
        .ok_or("missing http header separator")?;
    let is_chunked = headers.lines().any(|l| {
        l.to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
    });
    if is_chunked {
        Ok(decode_chunked_body(body))
    } else {
        Ok(body.to_owned())
    }
}

fn decode_chunked_body(mut input: &str) -> String {
    let mut out = String::new();
    while let Some((size_line, rest)) = input.split_once("\r\n") {
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        input = rest[size..].strip_prefix("\r\n").unwrap_or(&rest[size..]);
    }
    out
}

#[test]
fn b12_receipt_ledger_survives_restart_and_marks_in_flight_unknown() -> TestResult {
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{DispatchDecision, ReceiptLedger};
    use axp_browser_proto::ActionStatus;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-receipt-test-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let db_path = dir.join("receipts.redb");

    // First process instance writes an in-flight Dispatched entry and crashes before outcome.
    {
        let ledger = ReceiptLedger::open(&db_path)?;
        assert_eq!(
            ledger.begin_dispatch("op-crash-1", 10)?,
            DispatchDecision::Proceed
        );
    }

    // Reopen on restart, recover in-flight operations, and verify replay never re-dispatches.
    {
        let ledger = ReceiptLedger::open(&db_path)?;
        let recovered = ledger.recover_in_flight()?;
        assert_eq!(recovered, vec!["op-crash-1".to_owned()]);

        let replay = ledger.begin_dispatch("op-crash-1", 10)?;
        match replay {
            DispatchDecision::Existing(receipt) => {
                assert_eq!(receipt.op_id, "op-crash-1");
                assert_eq!(receipt.op_seq, 10);
                assert_eq!(receipt.status, ActionStatus::OutcomeUnknown);
            }
            other => return Err(format!("expected Existing(OutcomeUnknown), got {other:?}").into()),
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn b12_receipt_ledger_rejects_expired_op_seq_at_or_below_watermark() -> TestResult {
    use axp_browser_host::{DispatchDecision, ReceiptLedger};
    use axp_browser_proto::{ActionReceipt, ActionStatus};

    let ledger = ReceiptLedger::in_memory()?;
    assert_eq!(ledger.begin_dispatch("op-1", 1)?, DispatchDecision::Proceed);
    ledger.record_outcome(ActionReceipt {
        op_id: "op-1".to_owned(),
        op_seq: 1,
        status: ActionStatus::Verified,
        reason: None,
        document_epoch: 1,
    })?;
    assert_eq!(ledger.begin_dispatch("op-2", 5)?, DispatchDecision::Proceed);

    let pruned = ledger.prune_through_seq(5)?;
    assert_eq!(pruned, 2);
    assert_eq!(ledger.evicted_watermark(), 5);

    assert_eq!(
        ledger.begin_dispatch("op-unknown-old", 3)?,
        DispatchDecision::RejectedExpired {
            op_seq: 3,
            watermark: 5,
        }
    );
    assert_eq!(
        ledger.begin_dispatch("op-unknown-eq", 5)?,
        DispatchDecision::RejectedExpired {
            op_seq: 5,
            watermark: 5,
        }
    );
    assert_eq!(
        ledger.begin_dispatch("op-fresh", 6)?,
        DispatchDecision::Proceed
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn unix_socket_browser_act_op_id_replays_idempotently() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/idempotent" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Pay".to_string(),
            value: None,
            bounds: [0.0, 0.0, 80.0, 32.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;

    let found = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "Pay", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let first = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": opaque_ref,
            "action": "activate",
            "op_id": "pay-once-1",
            "op_seq": 1
        }),
    )
    .await?;
    assert_eq!(first["status"], "exited", "first act failed: {first}");
    assert_eq!(first["result"]["applied"], true);
    assert_eq!(first["result"]["replayed"], false);
    assert_eq!(first["result"]["receipt"]["status"], "verified");
    let seq_after_first = first["result"]["mutation_seq"]
        .as_u64()
        .ok_or("missing mutation_seq")?;

    // Replaying the same op_id returns the persisted receipt without dispatching again.
    let replay = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": opaque_ref,
            "action": "activate",
            "op_id": "pay-once-1",
            "op_seq": 1
        }),
    )
    .await?;
    assert_eq!(replay["status"], "exited", "replay act failed: {replay}");
    assert_eq!(replay["result"]["applied"], true);
    assert_eq!(replay["result"]["replayed"], true);
    assert_eq!(replay["result"]["receipt"]["status"], "verified");
    assert_eq!(
        replay["result"]["mutation_seq"]
            .as_u64()
            .ok_or("missing replay mutation_seq")?,
        seq_after_first
    );
    assert_eq!(
        srv.adapter.watermark(frame_id).await?.mutation_seq,
        seq_after_first
    );

    shutdown_test_unix_server(srv).await
}

async fn setup_control_test_tab(
    srv: &TestUnixServer,
    sid: &str,
    token: &str,
) -> TestResult<(u64, u64, String)> {
    use serde_json::json;

    let opened = run_cap_job(
        &srv.socket_path,
        sid,
        token,
        "browser.open",
        json!({ "url": "https://example.test/control" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let initial_gen = opened["result"]["control_generation"]
        .as_u64()
        .ok_or("missing control_generation")?;

    srv.adapter.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Confirm".to_string(),
            value: None,
            bounds: [0.0, 0.0, 80.0, 32.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;
    let found = run_cap_job(
        &srv.socket_path,
        sid,
        token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "Confirm", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();
    Ok((tab_id, initial_gen, opaque_ref))
}

#[tokio::test(flavor = "multi_thread")]
async fn b11_unix_socket_control_takeover_revokes_and_resume_restores() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let (tab_id, initial_gen, opaque_ref) = setup_control_test_tab(&srv, &sid, &token).await?;

    // Human takeover bumps generation, syncs renderer fence, and mints 32-byte hex token.
    let takeover = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "request_control" }),
    )
    .await?;
    assert_eq!(takeover["status"], "exited", "takeover failed: {takeover}");
    assert_eq!(takeover["result"]["owner"], "human");
    assert_eq!(takeover["result"]["renderer_synced"], true);
    let human_gen = takeover["result"]["control_generation"]
        .as_u64()
        .ok_or("missing human control_generation")?;
    assert_eq!(human_gen, initial_gen + 1);
    assert_eq!(srv.adapter.live_control_generation(), human_gen);
    let surface_token = takeover["result"]["surface_token"]
        .as_str()
        .ok_or("missing surface_token")?;
    assert_eq!(surface_token.len(), 64);

    // Subsequent agent action fails while human holds control.
    let blocked = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(
        blocked["status"], "failed",
        "act must fail under human control: {blocked}"
    );

    // Resuming releases human control, bumps generation, and restores agent dispatch.
    let resumed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "resume" }),
    )
    .await?;
    assert_eq!(resumed["status"], "exited", "resume failed: {resumed}");
    assert_eq!(resumed["result"]["owner"], "agent");
    assert_eq!(resumed["result"]["renderer_synced"], true);
    let resumed_gen = resumed["result"]["control_generation"]
        .as_u64()
        .ok_or("missing resumed control_generation")?;
    assert_eq!(resumed_gen, human_gen + 1);
    assert_eq!(srv.adapter.live_control_generation(), resumed_gen);

    let after = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(
        after["status"], "exited",
        "act after resume failed: {after}"
    );
    assert_eq!(after["result"]["applied"], true);

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn b09_unix_socket_browser_transfer_commit_and_cancel() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let payload = "axp-transfer-payload-bytes";
    let committed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({
            "action": "stage_and_commit",
            "transfer_id": "dl-unix-1",
            "filename": "../downloads/spec.txt",
            "data": payload
        }),
    )
    .await?;
    assert_eq!(committed["status"], "exited", "commit failed: {committed}");
    assert_eq!(committed["result"]["transfer_id"], "dl-unix-1");
    assert_eq!(committed["result"]["filename"], "spec.txt");
    assert_eq!(committed["result"]["bytes"], payload.len() as u64);
    assert_eq!(
        committed["result"]["sha256_hex"],
        axp_browser_net::sha256_hex(payload.as_bytes())
    );
    let published_path = committed["result"]["path"]
        .as_str()
        .ok_or("missing published path")?;
    let published_path = std::path::Path::new(published_path);
    assert_eq!(std::fs::read_to_string(published_path)?, payload);

    let published_dir = published_path
        .parent()
        .ok_or("missing published parent dir")?;
    let cancelled = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({
            "action": "cancel",
            "transfer_id": "dl-unix-cancel",
            "filename": "abort.txt"
        }),
    )
    .await?;
    assert_eq!(cancelled["status"], "exited", "cancel failed: {cancelled}");
    assert_eq!(cancelled["result"]["cancelled"], true);

    let has_cancelled_artifact = std::fs::read_dir(published_dir)?
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("dl-unix-cancel")
        });
    assert!(
        !has_cancelled_artifact,
        "cancelled transfer must not publish any file"
    );

    if let Some(root) = published_dir.parent() {
        let _ = std::fs::remove_dir_all(root);
    }
    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn m3_unix_socket_browser_capture_validates_scale_and_returns_digest() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/capture" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let epoch = opened["result"]["document_epoch"]
        .as_u64()
        .ok_or("missing document_epoch")?;

    let captured = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.capture",
        json!({
            "tab_id": tab_id,
            "expected_viewport_rev": 0,
            "scale": 2.0
        }),
    )
    .await?;
    assert_eq!(captured["status"], "exited", "capture failed: {captured}");
    assert_eq!(captured["result"]["tab_id"], tab_id);
    assert_eq!(captured["result"]["frame_id"], frame_id);
    assert_eq!(captured["result"]["document_epoch"], epoch);
    assert_eq!(captured["result"]["viewport_rev"], 0);
    assert_eq!(captured["result"]["width"], 1);
    assert_eq!(captured["result"]["height"], 1);
    assert_eq!(
        captured["result"]["digest_hex"],
        axp_browser_net::sha256_hex(&[255u8; 4])
    );

    let stale_rev = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.capture",
        json!({
            "tab_id": tab_id,
            "expected_viewport_rev": 7,
            "scale": 1.0
        }),
    )
    .await?;
    assert_eq!(
        stale_rev["status"], "failed",
        "stale viewport revision must fail: {stale_rev}"
    );

    let bad_scale = unix_rpc(
        &srv.socket_path,
        "job.start",
        json!({
            "session_id": sid,
            "cap_token": token,
            "kind": "capability",
            "name": "browser.capture",
            "params": {
                "tab_id": tab_id,
                "scale": 8.0
            }
        }),
    )
    .await?;
    assert_eq!(
        bad_scale["error"]["code"], -32602,
        "out-of-range scale must fail schema validation: {bad_scale}"
    );

    shutdown_test_unix_server(srv).await
}

fn sample_frame(
    tab_id: u64,
    parent_frame_id: Option<u64>,
    renderer_pid: u32,
    origin_id: u64,
) -> FrameEntry {
    FrameEntry {
        tab_id,
        parent_frame_id,
        renderer_pid,
        origin_id,
        document_epoch: 1,
        surface_id: None,
        parent_clip_rect: RectF32 {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        },
        transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        z_order: 0,
        visible: true,
    }
}

#[test]
fn b05_attach_child_frame_enforces_cross_origin_process_isolation() -> Result<(), HostError> {
    let mut tree = FrameTree::default();
    tree.upsert(1, sample_frame(1, None, 1001, 10));

    let same_pid_cross_origin = sample_frame(1, Some(1), 1001, 20);
    let err = tree
        .attach_child_frame(2, same_pid_cross_origin)
        .expect_err("cross-origin child sharing renderer pid must fail");
    assert!(matches!(err, HostError::SiteIsolationViolation(_)));

    let distinct_pid_cross_origin = sample_frame(1, Some(1), 2002, 20);
    tree.attach_child_frame(2, distinct_pid_cross_origin)?;
    assert_eq!(tree.len(), 2);
    Ok(())
}

#[test]
fn b05_swap_root_for_navigation_preserves_tab_id_and_bumps_epoch() -> Result<(), HostError> {
    let mut tree = FrameTree::default();
    tree.upsert(7, sample_frame(42, None, 1001, 10));

    let new_epoch = tree.swap_root_for_navigation(42, 3003, 99)?;
    assert_eq!(new_epoch, 2);

    let root = tree
        .get(7)
        .expect("root frame must remain under frame_id 7");
    assert_eq!(root.tab_id, 42);
    assert_eq!(root.renderer_pid, 3003);
    assert_eq!(root.origin_id, 99);
    assert_eq!(root.document_epoch, 2);
    Ok(())
}

#[test]
fn b05_subtree_frame_ids_consumes_transient_activation_across_oopif() -> Result<(), HostError> {
    use std::time::{Duration, Instant};

    use axp_browser_host::UserActivationState;

    let mut tree = FrameTree::default();
    tree.upsert(1, sample_frame(1, None, 1001, 10));
    tree.attach_child_frame(2, sample_frame(1, Some(1), 2002, 20))?;
    tree.attach_child_frame(3, sample_frame(1, Some(2), 3003, 30))?;

    let subtree = tree.subtree_frame_ids(1);
    assert_eq!(subtree, vec![1, 2, 3]);

    let mut activation = UserActivationState::new();
    let t0 = Instant::now();
    activation.notify_human_input(1, t0);
    activation.notify_human_input(2, t0 + Duration::from_secs(1));

    let t1 = t0 + Duration::from_secs(2);
    assert!(activation.consume_transient_frame_tree(&subtree, t1));
    for frame_id in subtree {
        assert!(!activation.has_transient_activation(frame_id, t1));
    }
    Ok(())
}

#[test]
fn b05_opener_registry_permits_post_message_and_blocks_direct_dom_cross_origin()
-> Result<(), HostError> {
    use axp_browser_host::{OpenerEdge, OpenerOp, OpenerRegistry};

    let mut registry = OpenerRegistry::new();
    registry.register(OpenerEdge {
        opener_tab_id: 1,
        popup_tab_id: 2,
        opener_origin_id: 10,
        popup_origin_id: 20,
        closed: false,
    })?;

    registry.check_opener_op(2, OpenerOp::PostMessage)?;
    registry.check_opener_op(2, OpenerOp::CheckClosed)?;
    registry.check_opener_op(2, OpenerOp::Focus)?;
    registry.check_opener_op(2, OpenerOp::Close)?;

    let err = registry
        .check_opener_op(2, OpenerOp::DirectDomAccess)
        .expect_err("cross-origin direct DOM access must fail");
    assert!(matches!(err, HostError::SiteIsolationViolation(_)));

    registry.mark_closed(2)?;
    assert!(registry.get(2).is_some_and(|edge| edge.closed));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_query_returns_signed_refs_usable_with_act() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/query" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.script_mutation(
        frame_id,
        vec![
            WireNodeEntry {
                slot_index: 1,
                slot_generation: 1,
                parent_slot: 0,
                role: "button".to_string(),
                label: "Approve Order".to_string(),
                value: Some("10".to_string()),
                bounds: [0.0, 0.0, 100.0, 32.0],
                enabled: None,
                focused: None,
                selected: None,
                expanded: None,
            },
            WireNodeEntry {
                slot_index: 2,
                slot_generation: 1,
                parent_slot: 0,
                role: "button".to_string(),
                label: "Approve Quote".to_string(),
                value: Some("25".to_string()),
                bounds: [0.0, 40.0, 100.0, 32.0],
                enabled: None,
                focused: None,
                selected: None,
                expanded: None,
            },
        ],
        &[],
    )?;

    let queried = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.query",
        json!({
            "tab": tab_id,
            "role": "button",
            "name_contains": "approve",
            "predicates": [{ "field": "value", "op": "gte", "value": "20" }],
            "select": ["role", "name", "value"],
            "limit": 5
        }),
    )
    .await?;
    assert_eq!(queried["status"], "exited", "query failed: {queried}");
    assert_eq!(queried["result"]["tab"], tab_id);
    assert_eq!(queried["result"]["truncated"], false);
    assert!(queried["result"]["doc_epoch"].as_u64().is_some());
    assert!(queried["result"]["rev"].as_u64().is_some());
    assert_eq!(queried["result"]["scanned"], 3);

    let rows = queried["result"]["rows"]
        .as_array()
        .ok_or("missing rows array")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "Approve Quote");
    assert_eq!(rows[0]["value"], "25");

    let opaque_ref = rows[0]["ref"]
        .as_str()
        .ok_or("missing signed ref field")?
        .to_owned();
    assert_eq!(opaque_ref.len(), 128);

    let acted = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(
        acted["status"], "exited",
        "act with query ref failed: {acted}"
    );
    assert_eq!(acted["result"]["applied"], true);

    shutdown_test_unix_server(srv).await
}

#[tokio::test]
async fn socket_adapter_with_public_only_network_client_blocks_loopback_before_dial() -> TestResult
{
    use axp_browser_net::{IpFilterPolicy, NetworkClient, NetworkClientConfig};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let target_url = format!("http://127.0.0.1:{port}/");

    let (mut host_tx, mut renderer_tx) = FramedTransport::pair()?;
    let renderer = InProcessTestAdapter::new();
    let server = tokio::spawn(async move {
        renderer_tx
            .handshake_renderer("axpb-test")
            .await
            .expect("renderer handshake");
        serve_renderer_loop(renderer_tx, renderer).await
    });

    host_tx.handshake_host("axpb-test").await?;
    let net_client = NetworkClient::new(NetworkClientConfig {
        ip_policy: IpFilterPolicy::PublicOnly,
        ..NetworkClientConfig::default()
    })?;
    let host = SocketPairAdapter::with_network_client(host_tx, net_client);

    let err = host
        .open_url(1, &target_url)
        .await
        .expect_err("PublicOnly NetworkClient must reject loopback before dialing");
    assert!(
        matches!(err, HostError::RendererError { code: 4, ref message } if message.contains("SSRF policy rejected") && message.contains("127.0.0.1")),
        "unexpected error: {err:?}"
    );

    let accept_result =
        tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
    assert!(
        accept_result.is_err(),
        "loopback listener must not receive a connection when SSRF policy blocks"
    );

    drop(host);
    server.await??;
    Ok(())
}

fn make_test_batch_step(
    nav: &axp_browser_host::NavigatedState,
    slot_index: u32,
    action: WireActionOp,
    irreversible: bool,
) -> axp_browser_host::BatchStep {
    axp_browser_host::BatchStep {
        frame_id: nav.frame_id,
        origin_id: nav.origin_id,
        slot_index,
        slot_generation: 1,
        action,
        expected_doc_epoch: nav.document_epoch,
        irreversible,
        redact_detail: false,
    }
}

#[tokio::test]
async fn bounded_batch_executes_steps_stops_on_failure_and_replays_idempotently() -> TestResult {
    use axp_browser_host::{
        DispatchDecision, ReceiptLedger, derive_step_op_id, execute_bounded_batch,
    };
    use axp_browser_proto::ActionStatus;

    let adapter = InProcessTestAdapter::new();
    let nav = adapter.open_url(1, "https://example.test/batch").await?;
    let ledger = ReceiptLedger::in_memory()?;
    let arbiter = ControlArbiter::default();

    let steps = vec![
        make_test_batch_step(&nav, 0, WireActionOp::Focus, false),
        make_test_batch_step(&nav, 0, WireActionOp::Activate, false),
        make_test_batch_step(
            &nav,
            0,
            WireActionOp::InputText {
                text: "never-run".to_owned(),
            },
            false,
        ),
    ];

    // Pre-seed step 0 as completed and step 1 as in-flight Dispatched before simulated crash.
    let step0_id = derive_step_op_id("batch-42", 0);
    let step1_id = derive_step_op_id("batch-42", 1);
    assert_eq!(
        ledger.begin_dispatch(&step0_id, 10)?,
        DispatchDecision::Proceed
    );
    ledger.record_outcome(axp_browser_proto::ActionReceipt {
        op_id: step0_id.clone(),
        op_seq: 10,
        status: ActionStatus::Verified,
        reason: None,
        document_epoch: nav.document_epoch,
    })?;
    assert_eq!(
        ledger.begin_dispatch(&step1_id, 11)?,
        DispatchDecision::Proceed
    );

    let recovered = ledger.recover_in_flight()?;
    assert_eq!(recovered, vec![step1_id.clone()]);

    let seq_before = adapter.watermark(nav.frame_id).await?.mutation_seq;
    let replayed = execute_bounded_batch(
        &adapter,
        &ledger,
        &arbiter,
        "batch-42",
        10,
        arbiter.control_generation(),
        &steps,
    )
    .await?;

    assert!(replayed.stopped_early);
    assert_eq!(replayed.steps.len(), 2);
    assert_eq!(replayed.steps[0].op_id, step0_id);
    assert_eq!(replayed.steps[0].status, ActionStatus::Verified);
    assert_eq!(replayed.steps[1].op_id, step1_id);
    assert_eq!(replayed.steps[1].status, ActionStatus::OutcomeUnknown);
    assert_eq!(
        adapter.watermark(nav.frame_id).await?.mutation_seq,
        seq_before,
        "replay must not execute step 2"
    );

    // Also verify a fresh 3-step batch executes step 0, stops on failure at step 1,
    // and never executes step 2.
    let fresh_ledger = ReceiptLedger::in_memory()?;
    let fresh_res = execute_bounded_batch(
        &adapter,
        &fresh_ledger,
        &arbiter,
        "batch-ok-then-fail",
        20,
        arbiter.control_generation(),
        &[
            steps[0].clone(),
            make_test_batch_step(&nav, 99, WireActionOp::Activate, false),
            steps[2].clone(),
        ],
    )
    .await?;
    assert!(fresh_res.stopped_early);
    assert_eq!(fresh_res.steps.len(), 2);
    assert_eq!(fresh_res.steps[0].status, ActionStatus::Verified);
    assert_eq!(fresh_res.steps[1].status, ActionStatus::Failed);
    Ok(())
}

#[tokio::test]
async fn bounded_batch_rejects_over_limit_and_irreversible_multi_step() -> TestResult {
    use axp_browser_host::{BatchStep, MAX_BATCH_STEPS, ReceiptLedger, execute_bounded_batch};

    let adapter = InProcessTestAdapter::new();
    let nav = adapter.open_url(1, "https://example.test/limits").await?;
    let ledger = ReceiptLedger::in_memory()?;
    let arbiter = ControlArbiter::default();

    let step = BatchStep {
        frame_id: nav.frame_id,
        origin_id: nav.origin_id,
        slot_index: 0,
        slot_generation: 1,
        action: WireActionOp::Activate,
        expected_doc_epoch: nav.document_epoch,
        irreversible: false,
        redact_detail: false,
    };

    let empty_err = execute_bounded_batch(&adapter, &ledger, &arbiter, "b-empty", 1, 0, &[])
        .await
        .expect_err("empty batch must fail");
    assert!(matches!(empty_err, HostError::InvalidParams(_)));

    let over_limit: Vec<BatchStep> =
        std::iter::repeat_n(step.clone(), MAX_BATCH_STEPS + 1).collect();
    let over_err = execute_bounded_batch(&adapter, &ledger, &arbiter, "b-over", 1, 0, &over_limit)
        .await
        .expect_err("batch over MAX_BATCH_STEPS must fail");
    assert!(matches!(over_err, HostError::InvalidParams(_)));

    let mixed_irrev = vec![
        step.clone(),
        BatchStep {
            irreversible: true,
            ..step.clone()
        },
    ];
    let irrev_err = execute_bounded_batch(
        &adapter,
        &ledger,
        &arbiter,
        "b-irrev-multi",
        1,
        0,
        &mixed_irrev,
    )
    .await
    .expect_err("multi-step batch with irreversible step must fail");
    assert!(matches!(irrev_err, HostError::InvalidParams(_)));

    // Single irreversible step is allowed on its own.
    let single_irrev = vec![BatchStep {
        irreversible: true,
        ..step
    }];
    let ok = execute_bounded_batch(
        &adapter,
        &ledger,
        &arbiter,
        "b-irrev-one",
        1,
        0,
        &single_irrev,
    )
    .await?;
    assert!(!ok.stopped_early);
    assert_eq!(ok.steps.len(), 1);
    Ok(())
}

struct SlowAdapter {
    delay: std::time::Duration,
}

impl EngineAdapter for SlowAdapter {
    async fn open_url(
        &self,
        _tab_id: u64,
        _url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn navigate(
        &self,
        _tab_id: u64,
        _frame_id: u64,
        _url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        tokio::time::sleep(self.delay).await;
        Ok(axp_browser_host::WatermarkState {
            frame_id,
            document_epoch: 1,
            mutation_seq: 8,
            cursor: 8,
        })
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        _quiet_window_ms: u64,
        _max_wait_ms: u64,
    ) -> Result<axp_browser_host::SettledState, HostError> {
        tokio::time::sleep(self.delay).await;
        Ok(axp_browser_host::SettledState {
            frame_id,
            document_epoch: 1,
            mutation_seq: 8,
            cursor: 8,
            settled: true,
        })
    }

    async fn observe(
        &self,
        frame_id: u64,
        _since_cursor: Option<u64>,
        _max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        tokio::time::sleep(self.delay).await;
        Ok(WireObservation::Unchanged {
            frame_id,
            cursor: 8,
            mutation_seq: 8,
        })
    }

    async fn find(
        &self,
        _frame_id: u64,
        _query: &str,
        _limit: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        Ok(Vec::new())
    }

    async fn act(&self, _request: ActRequest) -> Result<axp_browser_host::ActionResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        Ok(control_generation)
    }

    async fn capture(
        &self,
        _frame_id: u64,
        _max_width: u32,
        _max_height: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn send_input(
        &self,
        _frame_id: u64,
        _event: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn query_devtools(
        &self,
        _frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        Ok(axp_browser_proto::DevToolsSnapshot::default())
    }

    async fn close(&self, _tab_id: u64) -> Result<(), HostError> {
        Ok(())
    }
}

#[tokio::test]
async fn consistent_observe_returns_renderer_unresponsive_on_timeout() -> TestResult {
    use std::time::Duration;

    use axp_browser_host::{DEFAULT_CONFIRM_REVISION_TIMEOUT, ObservationCache};

    assert_eq!(DEFAULT_CONFIRM_REVISION_TIMEOUT, Duration::from_millis(50));

    let mut cache = ObservationCache::new().with_confirm_timeout(Duration::from_millis(20));
    cache.insert(
        1,
        WireProjectionPatch {
            frame_id: 9,
            origin_id: 1,
            document_epoch: 1,
            cursor: 7,
            mutation_seq: 7,
            is_snapshot: true,
            omitted_nodes: 0,
            nodes: Vec::new(),
            removed_slots: Vec::new(),
            geometry_scroll_deltas: Vec::new(),
        },
    );

    let slow = SlowAdapter {
        delay: Duration::from_millis(120),
    };
    let err = cache
        .observe(&slow, 9, ObserveConsistency::Consistent, 64)
        .await
        .expect_err("slow renderer must time out instead of returning Unchanged");
    assert_eq!(err, HostError::RendererUnresponsive { last_known_rev: 7 });
    Ok(())
}

#[test]
fn site_process_pool_coop_coep_swap_severs_opener_bumps_epoch_and_clears_bfcache()
-> Result<(), HostError> {
    use axp_browser_host::{
        BfCacheEntry, CoopCoepGroup, OpenerEdge, OpenerRegistry, SiteInstanceKey, SiteProcessPool,
    };

    assert_eq!(
        CoopCoepGroup::from_headers(Some("same-origin"), Some("require-corp")),
        CoopCoepGroup::CrossOriginIsolated
    );
    assert_eq!(
        CoopCoepGroup::from_headers(Some("same-origin"), Some("credentialless")),
        CoopCoepGroup::CrossOriginIsolated
    );
    assert_eq!(
        CoopCoepGroup::from_headers(Some("same-origin"), None),
        CoopCoepGroup::Default
    );

    let mut tree = FrameTree::default();
    tree.upsert(
        10,
        FrameEntry {
            tab_id: 1,
            parent_frame_id: None,
            renderer_pid: 1001,
            origin_id: 1,
            document_epoch: 1,
            surface_id: None,
            parent_clip_rect: RectF32 {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
            },
            transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            z_order: 0,
            visible: true,
        },
    );

    let mut openers = OpenerRegistry::new();
    openers.register(OpenerEdge {
        opener_tab_id: 99,
        popup_tab_id: 1,
        opener_origin_id: 1,
        popup_origin_id: 1,
        closed: false,
    })?;

    let mut pool = SiteProcessPool::new();
    let default_key =
        SiteInstanceKey::new("profile-a", "https://app.example", CoopCoepGroup::Default)?;
    let initial = pool.navigate_tab(1, 10, default_key.clone(), &mut tree, &mut openers)?;
    assert!(!initial.swapped);
    assert!(!initial.opener_severed);
    assert_eq!(initial.document_epoch, 1);

    pool.push_bfcache_entry(BfCacheEntry {
        tab_id: 1,
        frame_id: 10,
        document_epoch: 1,
        slot_id: initial.active_slot,
    });

    // Same (profile, origin, coop_coep) reuses the process slot without severing opener or BFCache.
    let same = pool.navigate_tab(1, 10, default_key, &mut tree, &mut openers)?;
    assert!(!same.swapped);
    assert_eq!(same.active_slot, initial.active_slot);
    assert!(!same.opener_severed);
    assert_eq!(same.cleared_bfcache_entries, 0);
    assert!(openers.get(1).is_some());

    // Upgrading to CrossOriginIsolated on the same origin forces a full COOP/COEP process swap.
    let isolated_key = SiteInstanceKey::new(
        "profile-a",
        "https://app.example",
        CoopCoepGroup::CrossOriginIsolated,
    )?;
    let swapped = pool.navigate_tab(1, 10, isolated_key, &mut tree, &mut openers)?;
    assert!(swapped.swapped);
    assert_ne!(swapped.active_slot, initial.active_slot);
    assert_eq!(swapped.previous_slot, Some(initial.active_slot));
    assert!(swapped.opener_severed);
    assert!(openers.get(1).is_none());
    assert_eq!(swapped.cleared_bfcache_entries, 1);
    assert!(pool.bfcache_entries(1).is_empty());
    assert_eq!(swapped.document_epoch, 2);
    Ok(())
}

#[test]
fn site_process_pool_enforces_profile_isolation_and_max_slots_cap() -> Result<(), HostError> {
    use axp_browser_host::{CoopCoepGroup, MAX_PROCESS_SLOTS, SiteInstanceKey, SiteProcessPool};

    assert_eq!(MAX_PROCESS_SLOTS, 256);
    let mut bounded = SiteProcessPool::with_max_slots(2)?;
    let s1 = bounded.allocate_or_reuse(SiteInstanceKey::new(
        "p1",
        "https://a.example",
        CoopCoepGroup::Default,
    )?)?;
    let s2 = bounded.allocate_or_reuse(SiteInstanceKey::new(
        "p2",
        "https://a.example",
        CoopCoepGroup::Default,
    )?)?;
    assert_ne!(s1, s2);
    let cap_err = bounded
        .allocate_or_reuse(SiteInstanceKey::new(
            "p1",
            "https://b.example",
            CoopCoepGroup::Default,
        )?)
        .expect_err("third distinct slot must exceed max_slots=2");
    assert!(matches!(cap_err, HostError::Server(_)));
    Ok(())
}

#[test]
fn child_process_security_policy_rejects_cross_origin_access() -> Result<(), HostError> {
    use axp_browser_host::{
        ChildProcessSecurityPolicy, CoopCoepGroup, ProcessSlotId, SiteInstanceKey,
    };

    let mut policy = ChildProcessSecurityPolicy::new();
    let slot_app = ProcessSlotId(1);
    let slot_widget = ProcessSlotId(2);

    policy.bind_process(
        slot_app,
        SiteInstanceKey::new("prof-1", "https://app.example", CoopCoepGroup::Default)?,
    );
    policy.bind_process(
        slot_widget,
        SiteInstanceKey::new("prof-1", "https://widget.example", CoopCoepGroup::Default)?,
    );
    policy.bind_frame(slot_app, 100)?;
    policy.bind_frame(slot_widget, 200)?;

    policy.check_cookie_access(slot_app, "prof-1", "https://app.example")?;
    policy.check_storage_access(slot_app, "prof-1", "https://app.example")?;
    policy.check_frame_access(slot_app, 100)?;

    assert!(matches!(
        policy.check_cookie_access(slot_app, "prof-1", "https://widget.example"),
        Err(HostError::SiteIsolationViolation(_))
    ));
    assert!(matches!(
        policy.check_storage_access(slot_app, "prof-1", "https://widget.example"),
        Err(HostError::SiteIsolationViolation(_))
    ));
    assert!(matches!(
        policy.check_cookie_access(slot_app, "prof-2", "https://app.example"),
        Err(HostError::SiteIsolationViolation(_))
    ));
    assert!(matches!(
        policy.check_frame_access(slot_app, 200),
        Err(HostError::SiteIsolationViolation(_))
    ));
    Ok(())
}

#[test]
fn child_process_security_policy_stamps_authoritative_post_message_origin() -> Result<(), HostError>
{
    use axp_browser_host::{
        ChildProcessSecurityPolicy, CoopCoepGroup, PostMessageRequest, ProcessSlotId,
        SiteInstanceKey,
    };

    let mut policy = ChildProcessSecurityPolicy::new();
    let slot_app = ProcessSlotId(1);
    let slot_widget = ProcessSlotId(2);
    let slot_other_profile = ProcessSlotId(3);

    policy.bind_process(
        slot_app,
        SiteInstanceKey::new("prof-1", "https://app.example", CoopCoepGroup::Default)?,
    );
    policy.bind_process(
        slot_widget,
        SiteInstanceKey::new("prof-1", "https://widget.example", CoopCoepGroup::Default)?,
    );
    policy.bind_process(
        slot_other_profile,
        SiteInstanceKey::new("prof-2", "https://app.example", CoopCoepGroup::Default)?,
    );
    policy.bind_frame(slot_app, 100)?;
    policy.bind_frame(slot_widget, 200)?;
    policy.bind_frame(slot_other_profile, 300)?;

    // Compromised renderer spoofs claimed_origin; host must stamp from SiteInstanceKey.
    let stamped = policy.validate_post_message(&PostMessageRequest {
        source_slot: slot_widget,
        source_frame_id: 200,
        target_frame_id: 100,
        target_origin: "https://app.example",
        claimed_origin: Some("https://app.example"),
        payload: "{\"ping\":1}",
    })?;
    assert_eq!(stamped.source_slot, slot_widget);
    assert_eq!(stamped.target_slot, slot_app);
    assert_eq!(stamped.event_origin, "https://widget.example");
    assert_eq!(stamped.payload, "{\"ping\":1}");

    assert!(matches!(
        policy.validate_post_message(&PostMessageRequest {
            source_slot: slot_widget,
            source_frame_id: 100,
            target_frame_id: 200,
            target_origin: "*",
            claimed_origin: None,
            payload: "spoof",
        }),
        Err(HostError::SiteIsolationViolation(_))
    ));
    assert!(matches!(
        policy.validate_post_message(&PostMessageRequest {
            source_slot: slot_widget,
            source_frame_id: 200,
            target_frame_id: 100,
            target_origin: "https://other.example",
            claimed_origin: None,
            payload: "mismatch",
        }),
        Err(HostError::SiteIsolationViolation(_))
    ));
    assert!(matches!(
        policy.validate_post_message(&PostMessageRequest {
            source_slot: slot_app,
            source_frame_id: 100,
            target_frame_id: 300,
            target_origin: "*",
            claimed_origin: None,
            payload: "cross-profile",
        }),
        Err(HostError::SiteIsolationViolation(_))
    ));
    Ok(())
}

#[tokio::test]
async fn observation_cache_preserves_tab_id_across_consistent_refresh() -> Result<(), HostError> {
    use axp_browser_host::ObservationCache;

    let adapter = InProcessTestAdapter::new();
    let nav = adapter.open_url(42, "https://example.test/cache").await?;

    let mut cache = ObservationCache::new();
    let WireObservation::Patch(initial_patch) = adapter.observe(nav.frame_id, None, 64).await?
    else {
        panic!("expected initial snapshot patch");
    };
    cache.insert(42, initial_patch);

    adapter.script_mutation(
        nav.frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_owned(),
            label: "Refresh".to_owned(),
            value: None,
            bounds: [0.0, 0.0, 50.0, 20.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;

    let refreshed = cache
        .observe(&adapter, nav.frame_id, ObserveConsistency::Consistent, 64)
        .await?;
    assert!(matches!(refreshed, WireObservation::Patch(p) if p.nodes.len() == 2));
    assert_eq!(cache.len(), 1);

    // Tab invalidation must still find the refreshed frame under tab_id 42 (not 0).
    assert_eq!(cache.invalidate_tab(42), 1);
    assert!(cache.is_empty());
    Ok(())
}

#[test]
fn site_isolation_normalizes_origins_rebinds_frames_and_pins_oopif_slots() -> Result<(), HostError>
{
    use axp_browser_host::{
        ChildProcessSecurityPolicy, CoopCoepGroup, OpenerRegistry, ProcessSlotId, SiteInstanceKey,
        SiteProcessPool,
    };

    let https_norm =
        SiteInstanceKey::new("prof-1", "HTTPS://App.Example:443", CoopCoepGroup::Default)?;
    let https_plain =
        SiteInstanceKey::new("prof-1", "https://app.example", CoopCoepGroup::Default)?;
    assert_eq!(https_norm, https_plain);
    assert_eq!(https_norm.site_origin, "https://app.example");

    let http_norm =
        SiteInstanceKey::new("prof-1", "HTTP://App.Example:80", CoopCoepGroup::Default)?;
    assert_eq!(http_norm.site_origin, "http://app.example");

    let custom_port =
        SiteInstanceKey::new("prof-1", "https://app.example:8443", CoopCoepGroup::Default)?;
    assert_eq!(custom_port.site_origin, "https://app.example:8443");

    // ChildProcessSecurityPolicy: rebind_frame and bind_process clearing stale frames.
    let mut policy = ChildProcessSecurityPolicy::new();
    let s1 = ProcessSlotId(1);
    let s2 = ProcessSlotId(2);
    policy.bind_process(s1, https_plain.clone());
    policy.bind_process(s2, custom_port);
    policy.bind_frame(s1, 100)?;
    policy.check_cookie_access(s1, "prof-1", "HTTPS://APP.EXAMPLE:443")?;

    policy.rebind_frame(s1, s2, 100)?;
    assert_eq!(policy.frame_owner(100), Some(s2));
    assert!(policy.check_frame_access(s1, 100).is_err());
    policy.check_frame_access(s2, 100)?;

    // Rebinding s2 to a new principal clears previously owned frames on s2.
    policy.bind_process(s2, http_norm);
    assert_eq!(policy.frame_owner(100), None);
    assert!(policy.check_frame_access(s2, 100).is_err());

    // SiteProcessPool: OOPIF frame refs keep a slot alive after the last tab detaches.
    let mut tree = FrameTree::default();
    tree.upsert(
        10,
        FrameEntry {
            tab_id: 1,
            parent_frame_id: None,
            renderer_pid: 1001,
            origin_id: 1,
            document_epoch: 1,
            surface_id: None,
            parent_clip_rect: RectF32 {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
            },
            transform_2d: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            z_order: 0,
            visible: true,
        },
    );
    let mut openers = OpenerRegistry::new();
    let mut pool = SiteProcessPool::new();
    let nav = pool.navigate_tab(1, 10, https_plain.clone(), &mut tree, &mut openers)?;
    pool.attach_oopif_frame(200, nav.active_slot)?;
    assert_eq!(pool.slot_for_oopif_frame(200), Some(nav.active_slot));
    assert_eq!(pool.oopif_frame_count(nav.active_slot), 1);

    // Releasing the tab must NOT reclaim the slot while OOPIF 200 is still pinned.
    assert_eq!(pool.release_tab(1), Some(nav.active_slot));
    assert_eq!(pool.slot_count(), 1);
    assert_eq!(pool.key_for_slot(nav.active_slot), Some(&https_plain));

    // Once the OOPIF detaches, the unused slot is reclaimed.
    assert_eq!(pool.detach_oopif_frame(200), Some(nav.active_slot));
    assert_eq!(pool.slot_count(), 0);
    assert_eq!(pool.key_for_slot(nav.active_slot), None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn unix_socket_axp_v1_batch_and_site_isolation_e2e() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://batch.example/form" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let control_gen = opened["result"]["control_generation"]
        .as_u64()
        .ok_or("missing control_generation")?;
    assert!(opened["result"]["process_slot"].as_u64().unwrap_or(0) >= 1);

    srv.adapter.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_owned(),
            label: "Confirm".to_owned(),
            value: None,
            bounds: [10.0, 10.0, 90.0, 32.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;
    let found = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "Confirm", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    assert_batch_e2e(
        &srv,
        &sid,
        &token,
        tab_id,
        frame_id,
        control_gen,
        &opaque_ref,
    )
    .await?;

    let closed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.close",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    assert_eq!(closed["status"], "exited");
    assert_eq!(closed["result"]["closed"], true);
    shutdown_test_unix_server(srv).await
}

async fn assert_batch_e2e(
    srv: &TestUnixServer,
    sid: &str,
    token: &str,
    tab_id: u64,
    frame_id: u64,
    control_gen: u64,
    opaque_ref: &str,
) -> TestResult {
    use serde_json::json;

    let batch_params = json!({
        "batch_op_id": "e2e-batch-1",
        "op_seq": 10,
        "control_gen": control_gen,
        "steps": [
            { "tab": tab_id, "ref": opaque_ref, "action": "focus" },
            { "tab": tab_id, "ref": opaque_ref, "action": "activate" }
        ]
    });
    let batch_res = run_cap_job(
        &srv.socket_path,
        sid,
        token,
        "browser.batch",
        batch_params.clone(),
    )
    .await?;
    assert_eq!(batch_res["status"], "exited", "batch failed: {batch_res}");
    assert_eq!(batch_res["result"]["stopped_early"], false);
    assert_eq!(
        batch_res["result"]["steps"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(batch_res["result"]["steps"][0]["status"], "verified");
    assert_eq!(batch_res["result"]["steps"][1]["status"], "verified");

    let seq_after = srv.adapter.watermark(frame_id).await?.mutation_seq;
    let replayed = run_cap_job(&srv.socket_path, sid, token, "browser.batch", batch_params).await?;
    assert_eq!(replayed["status"], "exited");
    assert_eq!(
        srv.adapter.watermark(frame_id).await?.mutation_seq,
        seq_after
    );

    let rejected = run_cap_job(
        &srv.socket_path,
        sid,
        token,
        "browser.batch",
        json!({
            "batch_op_id": "e2e-batch-irrev",
            "op_seq": 20,
            "control_gen": control_gen,
            "steps": [
                { "tab": tab_id, "ref": opaque_ref, "action": "focus" },
                { "tab": tab_id, "ref": opaque_ref, "action": "activate", "irreversible": true }
            ]
        }),
    )
    .await?;
    assert_eq!(
        rejected["status"], "failed",
        "irreversible multi-step must fail"
    );
    Ok(())
}

struct RecordedSubresourceHeaders {
    stream_id: u64,
    status: u16,
    headers: Vec<(String, String)>,
    total_len: Option<u64>,
}

#[tokio::test]
async fn socketpair_push_subresource_streams_headers_and_chunks() -> TestResult {
    use axp_browser_ipc::{
        HostToRenderer, MAX_SUBRESOURCE_CHUNK_BYTES, RendererToHost, WireResponse,
    };

    let (host_tx, mut renderer_tx) = FramedTransport::pair()?;
    let payload = vec![b'a'; MAX_SUBRESOURCE_CHUNK_BYTES + 128];
    let expected_len = payload.len();

    let server = tokio::spawn(async move {
        renderer_tx.handshake_renderer("axpb-subres").await?;
        let mut received_headers: Option<RecordedSubresourceHeaders> = None;
        let mut received_chunks: Vec<(u32, usize, bool)> = Vec::new();
        let mut cancelled_stream = false;

        while let Ok(req) = renderer_tx.recv_request().await {
            let reply = match req.command {
                HostToRenderer::SubresourceHeaders { stream_id: 99, .. } => {
                    cancelled_stream = true;
                    RendererToHost::SubresourceCancel { stream_id: 99 }
                }
                HostToRenderer::SubresourceHeaders {
                    stream_id,
                    status,
                    headers,
                    total_len,
                } => {
                    received_headers = Some(RecordedSubresourceHeaders {
                        stream_id,
                        status,
                        headers,
                        total_len,
                    });
                    RendererToHost::SubresourceAck {
                        stream_id,
                        credits: 4,
                        local_storage_writes: Vec::new(),
                    }
                }
                HostToRenderer::SubresourceChunk {
                    stream_id,
                    seq,
                    bytes,
                    eof,
                } => {
                    received_chunks.push((seq, bytes.len(), eof));
                    RendererToHost::SubresourceAck {
                        stream_id,
                        credits: 4,
                        local_storage_writes: Vec::new(),
                    }
                }
                _ => RendererToHost::Error {
                    code: 4,
                    message: "unexpected command".to_owned(),
                },
            };
            renderer_tx
                .send_response(&WireResponse {
                    request_id: req.request_id,
                    reply,
                })
                .await?;
        }
        Ok::<_, axp_browser_ipc::IpcError>((received_headers, received_chunks, cancelled_stream))
    });

    let host = SocketPairAdapter::connect_loopback(host_tx, "axpb-subres").await?;
    host.push_subresource(7, "https://cdn.example/app.css", "text/css", &payload)
        .await?;

    let cancel_err = host
        .push_subresource(
            99,
            "https://cdn.example/blocked.js",
            "text/javascript",
            b"x",
        )
        .await
        .expect_err("cancelled stream must return error");
    assert!(matches!(
        cancel_err,
        HostError::RendererError { code: 4, .. }
    ));

    drop(host);
    let (headers, chunks, cancelled) = server.await??;
    assert!(cancelled);
    let hdr = headers.ok_or("missing subresource headers")?;
    assert_eq!(
        (hdr.stream_id, hdr.status, hdr.total_len),
        (7, 200, Some(expected_len as u64))
    );
    assert!(hdr.headers.contains(&(
        "x-axp-url".to_owned(),
        "https://cdn.example/app.css".to_owned()
    )));
    assert!(
        hdr.headers
            .contains(&("content-type".to_owned(), "text/css".to_owned()))
    );
    assert_eq!(
        chunks,
        vec![(0, MAX_SUBRESOURCE_CHUNK_BYTES, false), (1, 128, true)]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_act_rejects_tab_without_site_isolation_binding() -> TestResult {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{
        BROWSER_CAPABILITIES, build_browser_runtime, serve_browser_unix_with_shutdown,
    };
    use axp_proto::EnforcementTier;
    use axp_transport::{AppState, ServerPolicy};
    use serde_json::json;
    use tokio::sync::oneshot;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-act-iso-test-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("axp.sock");

    let adapter = Arc::new(InProcessTestAdapter::new());
    let (runtime, state) = build_browser_runtime(Arc::clone(&adapter))?;
    let default_caps: Vec<axp_proto::Capability> = BROWSER_CAPABILITIES
        .iter()
        .map(|cap| axp_proto::Capability(format!("tool:{cap}")))
        .collect();
    let policy = ServerPolicy::default()
        .with_min_protocol_version(axp_proto::PROTOCOL_VERSION)
        .with_allow_dev_none(true)
        .with_allow_in_process_providers(true)
        .with_default_workspace_empty()
        .with_default_sandbox_tier(EnforcementTier::DevNone)
        .with_default_capabilities_wire(&default_caps)?;
    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_path = socket_path.clone();
    let task = tokio::spawn(async move {
        serve_browser_unix_with_shutdown(&server_path, app_state, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });
    for _ in 0..50 {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (sid, token) = open_v1_session(&socket_path).await?;
    let opened = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://isolated.example/page" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let origin_id = opened["result"]["origin_id"]
        .as_u64()
        .ok_or("missing origin_id")?;
    let doc_epoch = opened["result"]["document_epoch"]
        .as_u64()
        .ok_or("missing document_epoch")?;
    let opaque_ref = state.seal_ref(tab_id, frame_id, origin_id, doc_epoch, 0, 1)?;

    // Detach site isolation binding while the tab record still exists.
    state.detach_tab_site_isolation(tab_id, frame_id);

    let act_res = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(
        act_res["status"], "failed",
        "act without site isolation binding must fail: {act_res}"
    );

    let _ = shutdown_tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn receipt_ledger_record_outcome_is_write_once_for_terminal_states() -> TestResult {
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{DispatchDecision, OutcomeWrite, ReceiptLedger};
    use axp_browser_proto::{ActionReceipt, ActionStatus};

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "axp-receipt-write-once-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)?;
    let db_path = dir.join("receipts.redb");

    {
        let ledger = ReceiptLedger::open(&db_path)?;
        assert_eq!(
            ledger.begin_dispatch("op-late-1", 1)?,
            DispatchDecision::Proceed
        );
        assert_eq!(
            ledger.begin_dispatch("op-verified-1", 2)?,
            DispatchDecision::Proceed
        );
        let first_write = ledger.record_outcome(ActionReceipt {
            op_id: "op-verified-1".to_owned(),
            op_seq: 2,
            status: ActionStatus::Verified,
            reason: Some("ok".to_owned()),
            document_epoch: 1,
        })?;
        assert_eq!(first_write, OutcomeWrite::Applied);

        // Attempting to overwrite Verified with Failed preserves Verified.
        let overwrite = ledger.record_outcome(ActionReceipt {
            op_id: "op-verified-1".to_owned(),
            op_seq: 2,
            status: ActionStatus::Failed,
            reason: Some("late-error".to_owned()),
            document_epoch: 1,
        })?;
        match overwrite {
            OutcomeWrite::AlreadyTerminal(existing) => {
                assert_eq!(existing.status, ActionStatus::Verified);
                assert_eq!(existing.reason.as_deref(), Some("ok"));
            }
            OutcomeWrite::Applied => {
                return Err("expected AlreadyTerminal for Verified receipt".into());
            }
        }
    }

    // Reopen, recover op-late-1 to OutcomeUnknown, and verify a late Verified cannot clobber it.
    {
        let ledger = ReceiptLedger::open(&db_path)?;
        let recovered = ledger.recover_in_flight()?;
        assert_eq!(recovered, vec!["op-late-1".to_owned()]);

        let late_write = ledger.record_outcome(ActionReceipt {
            op_id: "op-late-1".to_owned(),
            op_seq: 1,
            status: ActionStatus::Verified,
            reason: Some("late-ack".to_owned()),
            document_epoch: 1,
        })?;
        match late_write {
            OutcomeWrite::AlreadyTerminal(existing) => {
                assert_eq!(existing.status, ActionStatus::OutcomeUnknown);
            }
            OutcomeWrite::Applied => {
                return Err("expected AlreadyTerminal after recover_in_flight".into());
            }
        }
        assert_eq!(
            ledger.get("op-late-1")?.map(|r| r.status),
            Some(ActionStatus::OutcomeUnknown)
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn build_browser_runtime_with_options_uses_supplied_ledger_and_transfer_root() -> TestResult {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{
        BrowserServerOptions, DispatchDecision, ReceiptLedger, build_browser_runtime_with_options,
        validate_profile_id,
    };

    assert!(validate_profile_id("work_1-profile").is_ok());
    assert!(validate_profile_id("").is_err());
    assert!(validate_profile_id("../escape").is_err());
    assert!(validate_profile_id("UpperCase").is_err());
    assert!(validate_profile_id(&"a".repeat(65)).is_err());

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "axp-server-opts-test-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)?;
    let receipts_path = dir.join("receipts.redb");
    let transfer_root = dir.join("transfers");

    let ledger = Arc::new(ReceiptLedger::open(&receipts_path)?);
    assert_eq!(
        ledger.begin_dispatch("op-seeded", 7)?,
        DispatchDecision::Proceed
    );

    let adapter = Arc::new(InProcessTestAdapter::new());
    let options = BrowserServerOptions {
        receipts: Some(Arc::clone(&ledger)),
        transfer_root: Some(transfer_root.clone()),
        default_profile_id: "work-1".to_owned(),
        profile_registry: None,
        sandbox_report: None,
        enforce_agent_grants: false,
        mcp_edge: false,
        mcp_bootstrap_token: None,
    };
    let (_runtime, state) = build_browser_runtime_with_options(adapter, options)?;
    assert_eq!(state.default_profile_id(), "work-1");
    assert_eq!(state.upload_root(), transfer_root.join("uploads"));
    assert!(state.upload_root().is_dir());
    assert_eq!(
        state.receipts().get("op-seeded")?.map(|r| r.op_seq),
        Some(7)
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn socketpair_wait_settled_round_trips() -> Result<(), HostError> {
    use axp_browser_host::SettledState;

    let (host_tx, mut renderer_tx) = FramedTransport::pair().expect("socketpair");
    let renderer = InProcessTestAdapter::new();

    let server = tokio::spawn(async move {
        renderer_tx
            .handshake_renderer("axpb-settle")
            .await
            .expect("renderer handshake");
        serve_renderer_loop(renderer_tx, renderer).await
    });

    let host = SocketPairAdapter::connect_loopback(host_tx, "axpb-settle").await?;
    let nav = host.open_url(1, "https://settle.test").await?;
    let settled = host.wait_settled(nav.frame_id, 100, 500).await?;
    assert_eq!(
        settled,
        SettledState {
            frame_id: nav.frame_id,
            document_epoch: nav.document_epoch,
            mutation_seq: 1,
            cursor: 1,
            settled: true,
        }
    );

    drop(host);
    server.await.expect("server join")?;
    Ok(())
}

struct CountingAdapter {
    inner: InProcessTestAdapter,
    watermark_calls: std::sync::atomic::AtomicUsize,
    observe_calls: std::sync::atomic::AtomicUsize,
    wait_settled_calls: std::sync::atomic::AtomicUsize,
    is_settled: std::sync::atomic::AtomicBool,
    emit_delta_on_since_cursor: std::sync::atomic::AtomicBool,
}

impl CountingAdapter {
    fn new() -> Self {
        Self {
            inner: InProcessTestAdapter::new(),
            watermark_calls: std::sync::atomic::AtomicUsize::new(0),
            observe_calls: std::sync::atomic::AtomicUsize::new(0),
            wait_settled_calls: std::sync::atomic::AtomicUsize::new(0),
            is_settled: std::sync::atomic::AtomicBool::new(true),
            emit_delta_on_since_cursor: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn reset_counts(&self) {
        use std::sync::atomic::Ordering;
        self.watermark_calls.store(0, Ordering::SeqCst);
        self.observe_calls.store(0, Ordering::SeqCst);
        self.wait_settled_calls.store(0, Ordering::SeqCst);
    }
}

impl EngineAdapter for CountingAdapter {
    async fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.open_url(tab_id, url).await
    }

    async fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.navigate(tab_id, frame_id, url).await
    }

    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        self.watermark_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.watermark(frame_id).await
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        _quiet_window_ms: u64,
        _max_wait_ms: u64,
    ) -> Result<axp_browser_host::SettledState, HostError> {
        use std::sync::atomic::Ordering;
        self.wait_settled_calls.fetch_add(1, Ordering::SeqCst);
        let wm = self.inner.watermark(frame_id).await?;
        Ok(axp_browser_host::SettledState {
            frame_id: wm.frame_id,
            document_epoch: wm.document_epoch,
            mutation_seq: wm.mutation_seq,
            cursor: wm.cursor,
            settled: self.is_settled.load(Ordering::SeqCst),
        })
    }

    async fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        use std::sync::atomic::Ordering;
        self.observe_calls.fetch_add(1, Ordering::SeqCst);
        let obs = self
            .inner
            .observe(frame_id, since_cursor, max_nodes)
            .await?;
        if since_cursor.is_some()
            && self.emit_delta_on_since_cursor.load(Ordering::SeqCst)
            && let WireObservation::Patch(mut patch) = obs
        {
            patch.is_snapshot = false;
            if let Some(last) = patch.nodes.pop() {
                patch.nodes = vec![last];
            }
            return Ok(WireObservation::Patch(patch));
        }
        Ok(obs)
    }

    async fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        self.inner.find(frame_id, query, limit).await
    }

    async fn act(&self, request: ActRequest) -> Result<axp_browser_host::ActionResult, HostError> {
        self.inner.act(request).await
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        self.inner.push_control_generation(control_generation).await
    }

    async fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        self.inner.capture(frame_id, max_width, max_height).await
    }

    async fn send_input(
        &self,
        frame_id: u64,
        event: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        self.inner.send_input(frame_id, event).await
    }

    async fn query_devtools(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        self.inner.query_devtools(frame_id).await
    }

    async fn close(&self, tab_id: u64) -> Result<(), HostError> {
        self.inner.close(tab_id).await
    }
}

struct CountingUnixServer {
    dir: std::path::PathBuf,
    socket_path: std::path::PathBuf,
    adapter: std::sync::Arc<CountingAdapter>,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

async fn spawn_counting_unix_server(prefix: &str) -> TestResult<CountingUnixServer> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{build_browser_app_state, serve_browser_unix_with_shutdown};
    use tokio::sync::oneshot;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("axp.sock");
    let adapter = Arc::new(CountingAdapter::new());
    let app_state = build_browser_app_state(Arc::clone(&adapter))?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_path = socket_path.clone();
    let task = tokio::spawn(async move {
        serve_browser_unix_with_shutdown(&server_path, app_state, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });
    for _ in 0..50 {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            return Ok(CountingUnixServer {
                dir,
                socket_path,
                adapter,
                shutdown_tx,
                task,
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err("unix socket never became ready".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_differential_cached_and_consistent() -> TestResult {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-diff").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://observe.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.reset_counts();
    let cached_miss = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached" }),
    )
    .await?;
    assert_eq!(cached_miss["status"], "exited");
    assert!(cached_miss["result"].get("settled").is_none());
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(srv.adapter.watermark_calls.load(Ordering::SeqCst), 0);
    assert_eq!(srv.adapter.wait_settled_calls.load(Ordering::SeqCst), 0);

    srv.adapter.reset_counts();
    let cached_hit = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached" }),
    )
    .await?;
    assert_eq!(cached_hit["status"], "exited");
    assert!(cached_hit["result"].get("settled").is_none());
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 0);
    assert_eq!(srv.adapter.watermark_calls.load(Ordering::SeqCst), 0);

    srv.adapter.reset_counts();
    let consistent_hit = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent" }),
    )
    .await?;
    assert_eq!(consistent_hit["status"], "exited");
    assert!(consistent_hit["result"].get("settled").is_none());
    assert_eq!(srv.adapter.watermark_calls.load(Ordering::SeqCst), 1);
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 0);

    srv.adapter.inner.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Save".to_string(),
            value: None,
            bounds: [0.0, 0.0, 80.0, 30.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;
    srv.adapter.reset_counts();
    let consistent_miss = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent" }),
    )
    .await?;
    assert_eq!(consistent_miss["status"], "exited");
    assert!(consistent_miss["result"].get("settled").is_none());
    assert_eq!(srv.adapter.watermark_calls.load(Ordering::SeqCst), 1);
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        consistent_miss["result"]["nodes"]
            .as_array()
            .ok_or("missing nodes")?
            .len(),
        2
    );

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_max_nodes_mismatch_misses_cache() -> TestResult {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-maxnodes").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://maxnodes.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    srv.adapter.reset_counts();
    let initial = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached", "max_nodes": 1 }),
    )
    .await?;
    assert_eq!(initial["status"], "exited");
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);

    srv.adapter.reset_counts();
    let hit = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached", "max_nodes": 1 }),
    )
    .await?;
    assert_eq!(hit["status"], "exited");
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 0);

    srv.adapter.reset_counts();
    let cached_miss = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached", "max_nodes": 64 }),
    )
    .await?;
    assert_eq!(cached_miss["status"], "exited");
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);

    srv.adapter.reset_counts();
    let consistent_miss = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent", "max_nodes": 1 }),
    )
    .await?;
    assert_eq!(consistent_miss["status"], "exited");
    assert_eq!(srv.adapter.watermark_calls.load(Ordering::SeqCst), 1);
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_cached_after_act_returns_fresh_state() -> TestResult {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-act-inv").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://act-inv.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.inner.script_mutation(
        frame_id,
        vec![WireNodeEntry {
            slot_index: 1,
            slot_generation: 1,
            parent_slot: 0,
            role: "button".to_string(),
            label: "Run".to_string(),
            value: None,
            bounds: [0.0, 0.0, 80.0, 30.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        }],
        &[],
    )?;

    let first = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent" }),
    )
    .await?;
    let pre_seq = first["result"]["mutation_seq"]
        .as_u64()
        .ok_or("missing pre mutation_seq")?;

    let found = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "Run", "limit": 5 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let acted = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(acted["status"], "exited");
    assert_eq!(acted["result"]["applied"], true);
    let post_seq = acted["result"]["mutation_seq"]
        .as_u64()
        .ok_or("missing post mutation_seq")?;
    assert!(post_seq > pre_seq);

    srv.adapter.reset_counts();
    let after_act = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached" }),
    )
    .await?;
    assert_eq!(after_act["status"], "exited");
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 1);
    assert_eq!(after_act["result"]["mutation_seq"], post_seq);

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_delta_does_not_overwrite_cached_snapshot() -> TestResult {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-delta").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://delta.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let mk_btn = |slot, label: &str, y| WireNodeEntry {
        slot_index: slot,
        slot_generation: 1,
        parent_slot: 0,
        role: "button".to_string(),
        label: label.to_string(),
        value: None,
        bounds: [0.0, y, 80.0, 30.0],
        enabled: None,
        focused: None,
        selected: None,
        expanded: None,
    };

    srv.adapter
        .inner
        .script_mutation(frame_id, vec![mk_btn(1, "First", 0.0)], &[])?;
    let snap = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "consistent" }),
    )
    .await?;
    let cursor = snap["result"]["cursor"].as_u64().ok_or("missing cursor")?;
    assert_eq!(
        snap["result"]["nodes"]
            .as_array()
            .ok_or("missing nodes")?
            .len(),
        2
    );

    srv.adapter
        .emit_delta_on_since_cursor
        .store(true, Ordering::SeqCst);
    srv.adapter
        .inner
        .script_mutation(frame_id, vec![mk_btn(2, "Delta", 40.0)], &[])?;
    let delta = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "since_cursor": cursor }),
    )
    .await?;
    assert_eq!(delta["status"], "exited");
    assert_eq!(
        delta["result"]["nodes"]
            .as_array()
            .ok_or("missing delta nodes")?
            .len(),
        1
    );

    srv.adapter.reset_counts();
    let cached = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "cached" }),
    )
    .await?;
    assert_eq!(cached["status"], "exited");
    assert_eq!(srv.adapter.observe_calls.load(Ordering::SeqCst), 0);
    assert_eq!(cached["result"]["cursor"], cursor);
    assert_eq!(
        cached["result"]["nodes"]
            .as_array()
            .ok_or("missing cached nodes")?
            .len(),
        2
    );

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_settled_enforces_quiet_window_across_mutation() -> TestResult {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-quiet").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://quiet.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;

    srv.adapter.is_settled.store(true, Ordering::SeqCst);
    srv.adapter.reset_counts();

    let adapter_mut = std::sync::Arc::clone(&srv.adapter);
    let mutator = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        adapter_mut.inner.script_mutation(
            frame_id,
            vec![WireNodeEntry {
                slot_index: 1,
                slot_generation: 1,
                parent_slot: 0,
                role: "button".to_string(),
                label: "Late".to_string(),
                value: None,
                bounds: [0.0, 0.0, 80.0, 30.0],
                enabled: None,
                focused: None,
                selected: None,
                expanded: None,
            }],
            &[],
        )
    });

    let started = Instant::now();
    let res = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "settled", "quiet_window_ms": 80, "max_wait_ms": 600 }),
    )
    .await?;
    let elapsed = started.elapsed();
    mutator.await??;

    assert_eq!(res["status"], "exited");
    assert_eq!(res["result"]["settled"], true);
    assert!(
        elapsed >= Duration::from_millis(95),
        "expected quiet window reset across mutation; elapsed={elapsed:?}"
    );
    assert!(srv.adapter.wait_settled_calls.load(Ordering::SeqCst) >= 3);
    assert_eq!(
        res["result"]["nodes"]
            .as_array()
            .ok_or("missing nodes")?
            .len(),
        2
    );

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn handle_observe_settled_status_timeout_and_cancel() -> TestResult {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    let srv = spawn_counting_unix_server("axp-observe-settle").await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://settle-observe.test" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    srv.adapter.is_settled.store(true, Ordering::SeqCst);
    srv.adapter.reset_counts();
    let settled_ok = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "settled", "quiet_window_ms": 20, "max_wait_ms": 200 }),
    )
    .await?;
    assert_eq!(settled_ok["status"], "exited");
    assert_eq!(settled_ok["result"]["settled"], true);
    assert!(srv.adapter.wait_settled_calls.load(Ordering::SeqCst) >= 2);

    srv.adapter.is_settled.store(false, Ordering::SeqCst);
    srv.adapter.reset_counts();
    let settled_timeout = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id, "consistency": "settled", "quiet_window_ms": 10, "max_wait_ms": 40 }),
    )
    .await?;
    assert_eq!(settled_timeout["status"], "exited");
    assert_eq!(settled_timeout["result"]["settled"], false);
    assert!(srv.adapter.wait_settled_calls.load(Ordering::SeqCst) >= 1);

    let start = unix_rpc(
        &srv.socket_path,
        "job.start",
        json!({
            "session_id": sid,
            "cap_token": token,
            "kind": "capability",
            "name": "browser.observe",
            "params": {
                "tab_id": tab_id,
                "consistency": "settled",
                "quiet_window_ms": 10,
                "max_wait_ms": 5000
            },
        }),
    )
    .await?;
    let jid = start["result"]["job_id"]
        .as_str()
        .ok_or("missing job_id")?
        .to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let cancel = unix_rpc(
        &srv.socket_path,
        "job.cancel",
        json!({ "session_id": sid, "cap_token": token, "job_id": jid }),
    )
    .await?;
    assert!(cancel.get("error").is_none(), "job.cancel error: {cancel}");
    let mut final_status = String::new();
    for _ in 0..100 {
        let status = unix_rpc(
            &srv.socket_path,
            "job.status",
            json!({ "session_id": sid, "cap_token": token, "job_id": jid }),
        )
        .await?;
        let disc = status["result"]["status"]["status"].as_str().unwrap_or("");
        if matches!(disc, "exited" | "killed" | "failed") {
            final_status = disc.to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(final_status, "killed");

    let _ = srv.shutdown_tx.send(());
    srv.task.await??;
    let _ = std::fs::remove_dir_all(&srv.dir);
    Ok(())
}

async fn spawn_test_unix_server_with_options(
    options: axp_browser_host::BrowserServerOptions,
) -> TestResult<(
    TestUnixServer,
    std::sync::Arc<axp_browser_host::BrowserServerState<InProcessTestAdapter>>,
)> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{
        BROWSER_CAPABILITIES, build_browser_runtime_with_options, serve_browser_unix_with_shutdown,
    };
    use axp_proto::EnforcementTier;
    use axp_transport::{AppState, ServerPolicy};
    use tokio::sync::oneshot;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-browser-opts-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("axp.sock");

    let adapter = Arc::new(InProcessTestAdapter::new());
    let (runtime, state) = build_browser_runtime_with_options(Arc::clone(&adapter), options)?;
    let default_caps: Vec<axp_proto::Capability> = BROWSER_CAPABILITIES
        .iter()
        .map(|cap| axp_proto::Capability(format!("tool:{cap}")))
        .collect();
    let policy = ServerPolicy::default()
        .with_min_protocol_version(axp_proto::PROTOCOL_VERSION)
        .with_allow_dev_none(true)
        .with_allow_in_process_providers(true)
        .with_default_workspace_empty()
        .with_default_sandbox_tier(EnforcementTier::DevNone)
        .with_default_capabilities_wire(&default_caps)?;
    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_path = socket_path.clone();
    let task = tokio::spawn(async move {
        serve_browser_unix_with_shutdown(&server_path, app_state, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });

    for _ in 0..50 {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            return Ok((
                TestUnixServer {
                    dir,
                    socket_path,
                    adapter,
                    shutdown_tx,
                    task,
                },
                state,
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err("unix socket never became ready".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_open_defaults_profile_id_and_binds_site_isolation() -> TestResult {
    use axp_browser_host::BrowserServerOptions;
    use serde_json::json;

    let options = BrowserServerOptions {
        default_profile_id: "primary".to_owned(),
        ..BrowserServerOptions::default()
    };
    let (srv, state) = spawn_test_unix_server_with_options(options).await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/home" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    assert_eq!(opened["result"]["profile_id"], "primary");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let slot_id = state
        .process_pool()
        .lock()
        .map_err(|_| "process_pool lock poisoned")?
        .slot_for_tab(tab_id)
        .ok_or("missing slot_id")?;
    let site_key = state
        .security_policy()
        .lock()
        .map_err(|_| "security_policy lock poisoned")?
        .site_instance(slot_id)
        .cloned()
        .ok_or("missing site_instance")?;
    assert_eq!(site_key.profile_id, "primary");

    let snap = state.get_snapshot(tab_id).ok_or("missing tab snapshot")?;
    assert_eq!(snap.profile_id, "primary");
    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_open_isolates_distinct_profiles_on_same_origin() -> TestResult {
    use axp_browser_host::BrowserServerOptions;
    use serde_json::json;

    let (srv, state) = spawn_test_unix_server_with_options(BrowserServerOptions::default()).await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let work_open = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://same-origin.test/app", "profile_id": "work" }),
    )
    .await?;
    let personal_open = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://same-origin.test/app", "profile_id": "personal" }),
    )
    .await?;
    assert_eq!(work_open["status"], "exited");
    assert_eq!(personal_open["status"], "exited");
    assert_eq!(work_open["result"]["profile_id"], "work");
    assert_eq!(personal_open["result"]["profile_id"], "personal");
    let work_tab = work_open["result"]["tab_id"]
        .as_u64()
        .ok_or("missing work tab_id")?;
    let work_frame = work_open["result"]["frame_id"]
        .as_u64()
        .ok_or("missing work frame_id")?;
    let personal_tab = personal_open["result"]["tab_id"]
        .as_u64()
        .ok_or("missing personal tab_id")?;
    let personal_frame = personal_open["result"]["frame_id"]
        .as_u64()
        .ok_or("missing personal frame_id")?;

    let work_slot = work_open["result"]["process_slot"]
        .as_u64()
        .ok_or("missing work process_slot")?;
    let personal_slot = personal_open["result"]["process_slot"]
        .as_u64()
        .ok_or("missing personal process_slot")?;
    assert_ne!(work_slot, personal_slot);

    let (work_key_profile, personal_key_profile) = {
        let pool = state
            .process_pool()
            .lock()
            .map_err(|_| "process_pool lock poisoned")?;
        let policy = state
            .security_policy()
            .lock()
            .map_err(|_| "security_policy lock poisoned")?;
        let ws = pool.slot_for_tab(work_tab).ok_or("missing work slot")?;
        let ps = pool
            .slot_for_tab(personal_tab)
            .ok_or("missing personal slot")?;
        let wk = policy
            .site_instance(ws)
            .ok_or("missing work site_instance")?
            .profile_id
            .clone();
        let pk = policy
            .site_instance(ps)
            .ok_or("missing personal site_instance")?
            .profile_id
            .clone();
        (wk, pk)
    };
    assert_eq!(work_key_profile, "work");
    assert_eq!(personal_key_profile, "personal");

    // Cross-profile OpaqueRef (work tab_id paired with personal frame_id) must be rejected.
    let forged_ref = state.seal_ref(
        work_tab,
        personal_frame,
        personal_open["result"]["origin_id"]
            .as_u64()
            .ok_or("origin_id")?,
        personal_open["result"]["document_epoch"]
            .as_u64()
            .ok_or("document_epoch")?,
        0,
        1,
    )?;
    assert_ne!(work_frame, personal_frame);
    let err = state.check_tab_frame_isolation(work_tab, personal_frame);
    assert!(err.is_err(), "cross-profile frame access must be denied");

    let act_res = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": forged_ref, "action": "activate" }),
    )
    .await?;
    assert_eq!(act_res["status"], "failed");
    shutdown_test_unix_server(srv).await
}

#[test]
fn profile_registry_disposable_writes_zero_files_under_data_dir() -> TestResult {
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{ProfileKind, ProfileRegistry};

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir =
        std::env::temp_dir().join(format!("axp-disposable-reg-{}-{nonce}", std::process::id()));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir)?;

    let registry = ProfileRegistry::with_data_dir(data_dir.clone(), "default")?;
    let profiles_dir = data_dir.join("profiles");
    let before: Vec<_> = std::fs::read_dir(&profiles_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(before, vec![std::ffi::OsString::from("default")]);

    let disposable = registry.open_disposable()?;
    assert_eq!(disposable.kind, ProfileKind::Disposable);
    assert!(disposable.profile_id.starts_with("ephemeral:"));
    assert!(disposable.profile_dir.is_none());
    let temp_upload_root = disposable.upload_root.clone();
    assert!(temp_upload_root.is_dir());
    assert!(!temp_upload_root.starts_with(&data_dir));

    if let Some(storage) = &disposable.web_storage {
        storage.set("https://example.test", "https://example.test", "k", b"v")?;
        assert_eq!(
            storage
                .get("https://example.test", "https://example.test", "k")?
                .as_deref(),
            Some(&b"v"[..])
        );
    }

    let after: Vec<_> = std::fs::read_dir(&profiles_dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(after, before, "disposable profile must not touch data_dir");

    let disp_id = disposable.profile_id.clone();
    assert!(registry.contains(&disp_id));
    let removed = registry.close_profile(&disp_id);
    assert!(removed.is_some());
    assert!(!registry.contains(&disp_id));

    drop(disposable);
    drop(removed);
    let temp_parent = temp_upload_root
        .parent()
        .ok_or("missing disposable temp parent")?;
    assert!(
        !temp_parent.exists(),
        "disposable temp dir must be deleted on Drop"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn site_process_pool_reclaim_slot_allows_unlimited_disposable_churn() -> TestResult {
    use axp_browser_host::{CoopCoepGroup, MAX_PROCESS_SLOTS, SiteInstanceKey, SiteProcessPool};

    let mut pool = SiteProcessPool::new();
    let total = MAX_PROCESS_SLOTS + 4;
    for i in 0..total {
        let key = SiteInstanceKey::new(
            format!("ephemeral:churn-{i}"),
            "https://example.test",
            CoopCoepGroup::Default,
        )?;
        let slot = pool.allocate_or_reuse(key.clone())?;
        assert_eq!(pool.slot_count(), 1);
        let reclaimed = pool.reclaim_slot(slot);
        assert_eq!(reclaimed, Some(key));
        assert_eq!(pool.slot_count(), 0);
    }
    Ok(())
}

#[test]
fn profile_registry_concurrent_get_or_open_persistent_shares_context() -> TestResult {
    use std::sync::{Arc, Barrier};
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::ProfileRegistry;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "axp-prof-concurrent-{}-{nonce}",
        std::process::id()
    ));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir)?;

    let registry = Arc::new(ProfileRegistry::with_data_dir(data_dir, "default")?);
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let reg = Arc::clone(&registry);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            bar.wait();
            reg.get_or_open("shared-work")
        }));
    }

    let mut opened = Vec::new();
    for handle in handles {
        let ctx = handle.join().map_err(|_| "worker thread panicked")??;
        opened.push(ctx);
    }
    assert_eq!(opened.len(), 8);
    let first = &opened[0];
    for ctx in &opened[1..] {
        assert!(
            Arc::ptr_eq(first, ctx),
            "concurrent get_or_open must return identical Arc<ProfileContext>"
        );
    }

    drop(opened);
    drop(registry);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_open_ephemeral_isolates_receipts_and_transfers_from_default() -> TestResult {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{BrowserServerOptions, ProfileRegistry};
    use serde_json::json;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-eph-iso-{}-{nonce}", std::process::id()));
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir)?;

    let registry = Arc::new(ProfileRegistry::with_data_dir(data_dir.clone(), "default")?);
    let default_ctx = registry.get_or_open("default")?;
    let options = BrowserServerOptions {
        receipts: Some(Arc::clone(&default_ctx.receipts)),
        transfer_root: default_ctx
            .profile_dir
            .as_ref()
            .map(|p| p.join("transfers")),
        default_profile_id: "default".to_owned(),
        profile_registry: Some(Arc::clone(&registry)),
        sandbox_report: None,
        enforce_agent_grants: false,
        mcp_edge: false,
        mcp_bootstrap_token: None,
    };
    let (srv, _state) = spawn_test_unix_server_with_options(options).await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/eph", "profile_id": "ephemeral:iso1" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited");
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    let found = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "example.test", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let acted = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "activate", "op_id": "eph-op-1", "op_seq": 1 }),
    )
    .await?;
    assert_eq!(acted["status"], "exited", "eph act failed: {acted}");

    let transferred = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({
            "action": "stage_and_commit",
            "tab_id": tab_id,
            "transfer_id": "eph-tx-1",
            "filename": "secret.txt",
            "data": "ephemeral-only"
        }),
    )
    .await?;
    assert_eq!(
        transferred["status"], "exited",
        "eph transfer failed: {transferred}"
    );
    assert_eq!(transferred["result"]["profile_id"], "ephemeral:iso1");

    assert!(
        default_ctx.receipts.get("eph-op-1")?.is_none(),
        "ephemeral receipt leaked into default persistent receipts.redb"
    );
    assert!(!data_dir.join("profiles").join("ephemeral:iso1").exists());
    let default_published = data_dir
        .join("profiles")
        .join("default")
        .join("transfers")
        .join("published");
    let default_count = std::fs::read_dir(&default_published)
        .map(|it| it.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert_eq!(
        default_count, 0,
        "ephemeral transfer leaked into default profile published dir"
    );

    let _ = registry.close_profile("ephemeral:iso1");
    shutdown_test_unix_server(srv).await?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[derive(Clone, Copy)]
enum PushGenMode {
    Normal,
    Fail,
    Hang,
}

#[derive(Clone)]
struct TakeoverTestAdapter {
    inner: InProcessTestAdapter,
    push_mode: std::sync::Arc<std::sync::Mutex<PushGenMode>>,
    block_release: std::sync::Arc<tokio::sync::Notify>,
    block_counter: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    blocked_entered: std::sync::Arc<tokio::sync::Notify>,
    blocked_target: usize,
    applied_gens: std::sync::Arc<std::sync::Mutex<Vec<u64>>>,
    post_takeover_stale_applied: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    live_control_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    block_after_apply: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl TakeoverTestAdapter {
    fn new(blocked_target: usize) -> Self {
        Self {
            inner: InProcessTestAdapter::new(),
            push_mode: std::sync::Arc::new(std::sync::Mutex::new(PushGenMode::Normal)),
            block_release: std::sync::Arc::new(tokio::sync::Notify::new()),
            block_counter: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            blocked_entered: std::sync::Arc::new(tokio::sync::Notify::new()),
            blocked_target,
            applied_gens: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            post_takeover_stale_applied: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                0,
            )),
            live_control_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            block_after_apply: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn set_block_after_apply(&self, flag: bool) {
        self.block_after_apply
            .store(flag, std::sync::atomic::Ordering::SeqCst);
    }

    fn set_push_mode(&self, mode: PushGenMode) {
        if let Ok(mut guard) = self.push_mode.lock() {
            *guard = mode;
        }
    }

    fn release_blocked(&self) {
        self.block_release.notify_waiters();
    }

    fn stale_applied_after_takeover(&self) -> usize {
        self.post_takeover_stale_applied
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn blocked_count(&self) -> usize {
        self.block_counter.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl EngineAdapter for TakeoverTestAdapter {
    async fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.open_url(tab_id, url).await
    }

    async fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.navigate(tab_id, frame_id, url).await
    }

    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        self.inner.watermark(frame_id).await
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        quiet_window_ms: u64,
        max_wait_ms: u64,
    ) -> Result<axp_browser_host::SettledState, HostError> {
        self.inner
            .wait_settled(frame_id, quiet_window_ms, max_wait_ms)
            .await
    }

    async fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        self.inner.observe(frame_id, since_cursor, max_nodes).await
    }

    async fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        self.inner.find(frame_id, query, limit).await
    }

    async fn act(&self, request: ActRequest) -> Result<axp_browser_host::ActionResult, HostError> {
        let idx = self
            .block_counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let should_block = idx < self.blocked_target;
        let after_apply = self
            .block_after_apply
            .load(std::sync::atomic::Ordering::SeqCst);
        if should_block && !after_apply {
            self.blocked_entered.notify_waiters();
            self.block_release.notified().await;
        }
        let control_gen = request.control_generation;
        let live_gen = self
            .live_control_gen
            .load(std::sync::atomic::Ordering::SeqCst);
        if control_gen != live_gen {
            return Err(HostError::RendererError {
                code: 1,
                message: format!("stale control_generation {control_gen} (live {live_gen})"),
            });
        }
        let res = self.inner.act(request).await;
        if let Ok(ref ok) = res
            && ok.applied
        {
            if let Ok(mut gens) = self.applied_gens.lock() {
                gens.push(control_gen);
            }
            if control_gen < live_gen {
                self.post_takeover_stale_applied
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if should_block && after_apply {
            self.blocked_entered.notify_waiters();
            self.block_release.notified().await;
        }
        res
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        let mode = self.push_mode.lock().map_or(PushGenMode::Normal, |g| *g);
        match mode {
            PushGenMode::Normal => {
                self.live_control_gen
                    .fetch_max(control_generation, std::sync::atomic::Ordering::SeqCst);
                self.inner.push_control_generation(control_generation).await
            }
            PushGenMode::Fail => Err(HostError::TransportClosed),
            PushGenMode::Hang => {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                self.live_control_gen
                    .fetch_max(control_generation, std::sync::atomic::Ordering::SeqCst);
                self.inner.push_control_generation(control_generation).await
            }
        }
    }

    async fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        self.inner.capture(frame_id, max_width, max_height).await
    }

    async fn send_input(
        &self,
        frame_id: u64,
        event: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        self.inner.send_input(frame_id, event).await
    }

    async fn query_devtools(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        self.inner.query_devtools(frame_id).await
    }

    async fn close(&self, tab_id: u64) -> Result<(), HostError> {
        self.inner.close(tab_id).await
    }
}

async fn spawn_custom_test_server(
    adapter: std::sync::Arc<TakeoverTestAdapter>,
) -> TestResult<(
    std::path::PathBuf,
    std::path::PathBuf,
    std::sync::Arc<axp_browser_host::BrowserServerState<TakeoverTestAdapter>>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<std::io::Result<()>>,
)> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{
        BROWSER_CAPABILITIES, build_browser_runtime, serve_browser_unix_with_shutdown,
    };
    use axp_proto::EnforcementTier;
    use axp_transport::{AppState, ServerPolicy};

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir =
        std::env::temp_dir().join(format!("axp-takeover-test-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("axp.sock");

    let (runtime, state) = build_browser_runtime(adapter)?;
    let default_caps: Vec<axp_proto::Capability> = BROWSER_CAPABILITIES
        .iter()
        .map(|cap| axp_proto::Capability(format!("tool:{cap}")))
        .collect();
    let policy = ServerPolicy::default()
        .with_min_protocol_version(axp_proto::PROTOCOL_VERSION)
        .with_allow_dev_none(true)
        .with_allow_in_process_providers(true)
        .with_default_workspace_empty()
        .with_default_sandbox_tier(EnforcementTier::DevNone)
        .with_default_capabilities_wire(&default_caps)?;
    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_path = socket_path.clone();
    let task = tokio::spawn(async move {
        serve_browser_unix_with_shutdown(&server_path, app_state, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });
    for _ in 0..50 {
        if tokio::net::UnixStream::connect(&socket_path).await.is_ok() {
            return Ok((dir, socket_path, state, shutdown_tx, task));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Err("unix socket never became ready".into())
}

fn spawn_storm_acts(
    socket_path: &std::path::Path,
    sid: &str,
    token: &str,
    opaque_ref: &str,
    count: u64,
) -> Vec<tokio::task::JoinHandle<Result<serde_json::Value, String>>> {
    (1..=count)
        .map(|seq| {
            let sock = socket_path.to_path_buf();
            let s = sid.to_owned();
            let t = token.to_owned();
            let r = opaque_ref.to_owned();
            tokio::spawn(async move {
                run_cap_job(
                    &sock,
                    &s,
                    &t,
                    "browser.act",
                    serde_json::json!({
                        "opaque_ref": r,
                        "action": "focus",
                        "op_id": format!("storm-op-{seq}"),
                        "op_seq": seq
                    }),
                )
                .await
                .map_err(|err| err.to_string())
            })
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn takeover_storm_fences_stale_ops_and_records_outcome_unknown() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::TakeoverPhase;
    use axp_browser_proto::ActionStatus;
    use serde_json::json;

    let adapter = Arc::new(TakeoverTestAdapter::new(4));
    let (dir, socket_path, state, shutdown_tx, task) =
        spawn_custom_test_server(Arc::clone(&adapter)).await?;
    let (sid, token) = open_v1_session(&socket_path).await?;
    let opened = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/storm" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let found = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "example.test", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let handles = spawn_storm_acts(&socket_path, &sid, &token, &opaque_ref, 36);

    for _ in 0..100 {
        if adapter.blocked_count() >= 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        adapter.blocked_count() >= 4,
        "expected blocked in-flight ops"
    );

    let ctrl = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "request_control" }),
    )
    .await?;
    assert_eq!(ctrl["status"], "exited", "takeover failed: {ctrl}");
    assert_eq!(ctrl["result"]["owner"], "human");
    assert_eq!(ctrl["result"]["renderer_synced"], true);
    let disclosed = ctrl["result"]["disclosed_unknowns"]
        .as_array()
        .ok_or("missing disclosed_unknowns")?;
    assert!(
        !disclosed.is_empty(),
        "expected disclosed OutcomeUnknown ops"
    );

    let mut unknown_ids = Vec::new();
    for entry in disclosed {
        assert_eq!(entry["status"], "outcome_unknown");
        let id = entry["op_id"].as_str().ok_or("missing unknown op_id")?;
        unknown_ids.push(id.to_owned());
        let stored = state.receipts().get(id)?.ok_or("missing ledger receipt")?;
        assert_eq!(stored.status, ActionStatus::OutcomeUnknown);
    }

    let tab = state.get_tab(tab_id).await?;
    assert_eq!(tab.arbiter.takeover_phase(), TakeoverPhase::HumanLive);
    assert_eq!(adapter.stale_applied_after_takeover(), 0);

    // Release delayed replies and confirm OutcomeUnknown is never overwritten.
    adapter.release_blocked();
    for handle in handles {
        let _ = handle.await?;
    }
    for id in &unknown_ids {
        let stored = state.receipts().get(id)?.ok_or("missing ledger receipt")?;
        assert_eq!(stored.status, ActionStatus::OutcomeUnknown);
    }

    let post_act = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "focus", "op_id": "post-takeover", "op_seq": 99 }),
    )
    .await?;
    assert_eq!(post_act["status"], "failed", "post-takeover act must fail");

    let _ = shutdown_tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn takeover_and_resume_stay_fail_closed_when_push_generation_fails() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::TakeoverPhase;
    use serde_json::json;

    let adapter = Arc::new(TakeoverTestAdapter::new(0));
    let (dir, socket_path, state, shutdown_tx, task) =
        spawn_custom_test_server(Arc::clone(&adapter)).await?;
    let (sid, token) = open_v1_session(&socket_path).await?;
    let opened = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/fail-closed" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let found = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "example.test", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    // Failing push_control_generation stays HumanLive with renderer_synced=false.
    adapter.set_push_mode(PushGenMode::Fail);
    let ctrl = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "request_control" }),
    )
    .await?;
    assert_eq!(ctrl["status"], "exited");
    assert_eq!(ctrl["result"]["owner"], "human");
    assert_eq!(ctrl["result"]["renderer_synced"], false);
    assert!(ctrl["result"]["renderer_warning"].is_string());
    assert_eq!(
        state.get_tab(tab_id).await?.arbiter.takeover_phase(),
        TakeoverPhase::HumanLive
    );

    // Resume while push_control_generation fails must stay HumanLive.
    let resume_fail = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "resume" }),
    )
    .await?;
    assert_eq!(resume_fail["status"], "exited");
    assert_eq!(resume_fail["result"]["owner"], "human");
    assert_eq!(resume_fail["result"]["renderer_synced"], false);
    assert!(resume_fail["result"]["renderer_warning"].is_string());
    assert_eq!(
        state.get_tab(tab_id).await?.arbiter.takeover_phase(),
        TakeoverPhase::HumanLive
    );

    // Resume while push_control_generation hangs past 50ms must also stay HumanLive.
    adapter.set_push_mode(PushGenMode::Hang);
    let resume_hang = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "resume" }),
    )
    .await?;
    assert_eq!(resume_hang["status"], "exited");
    assert_eq!(resume_hang["result"]["owner"], "human");
    assert_eq!(resume_hang["result"]["renderer_synced"], false);
    assert!(resume_hang["result"]["renderer_warning"].is_string());
    assert_eq!(
        state.get_tab(tab_id).await?.arbiter.takeover_phase(),
        TakeoverPhase::HumanLive
    );

    let blocked_act = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.act",
        json!({ "opaque_ref": opaque_ref, "action": "focus" }),
    )
    .await?;
    assert_eq!(blocked_act["status"], "failed");

    let _ = shutdown_tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_rejected_during_takeover_draining() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::TakeoverPhase;
    use serde_json::json;

    let adapter = Arc::new(TakeoverTestAdapter::new(1));
    let (dir, socket_path, state, shutdown_tx, task) =
        spawn_custom_test_server(Arc::clone(&adapter)).await?;
    let (sid, token) = open_v1_session(&socket_path).await?;
    let opened = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/draining-resume" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let found = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "example.test", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let act_sock = socket_path.clone();
    let (act_sid, act_tok) = (sid.clone(), token.clone());
    let act_task = tokio::spawn(async move {
        run_cap_job(
            &act_sock,
            &act_sid,
            &act_tok,
            "browser.act",
            json!({ "opaque_ref": opaque_ref, "action": "focus", "op_id": "drain-1", "op_seq": 1 }),
        )
        .await
        .map_err(|e| e.to_string())
    });

    for _ in 0..100 {
        if adapter.blocked_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    let ctrl_sock = socket_path.clone();
    let (ctrl_sid, ctrl_tok) = (sid.clone(), token.clone());
    let ctrl_task = tokio::spawn(async move {
        run_cap_job(
            &ctrl_sock,
            &ctrl_sid,
            &ctrl_tok,
            "browser.control",
            json!({ "tab_id": tab_id, "action": "request_control" }),
        )
        .await
        .map_err(|e| e.to_string())
    });

    let mut saw_draining = false;
    for _ in 0..50 {
        if state.get_tab(tab_id).await?.arbiter.takeover_phase() == TakeoverPhase::TakeoverDraining
        {
            saw_draining = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(saw_draining, "expected TakeoverDraining phase");

    let resume = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.control",
        json!({ "tab_id": tab_id, "action": "resume" }),
    )
    .await?;
    assert_eq!(resume["status"], "failed", "resume during drain must fail");
    assert_eq!(
        state.get_tab(tab_id).await?.arbiter.owner(),
        ControlOwner::Human
    );

    let _ = ctrl_task.await?;
    adapter.release_blocked();
    let _ = act_task.await?;
    let _ = shutdown_tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mid_batch_takeover_stops_remaining_steps_with_control_generation_changed() -> TestResult {
    use std::sync::Arc;

    use serde_json::json;

    let adapter = Arc::new(TakeoverTestAdapter::new(1));
    adapter.set_block_after_apply(true);
    let (dir, socket_path, state, shutdown_tx, task) =
        spawn_custom_test_server(Arc::clone(&adapter)).await?;
    let (sid, token) = open_v1_session(&socket_path).await?;
    let opened = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/mid-batch" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let control_gen = opened["result"]["control_generation"]
        .as_u64()
        .ok_or("missing control_generation")?;
    let found = run_cap_job(
        &socket_path,
        &sid,
        &token,
        "browser.find",
        json!({ "tab_id": tab_id, "query": "example.test", "limit": 1 }),
    )
    .await?;
    let opaque_ref = found["result"]["matches"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let batch_sock = socket_path.clone();
    let (batch_sid, batch_tok) = (sid.clone(), token.clone());
    let batch_task = tokio::spawn(async move {
        run_cap_job(
            &batch_sock,
            &batch_sid,
            &batch_tok,
            "browser.batch",
            json!({
                "batch_op_id": "mid-takeover-batch",
                "op_seq": 10,
                "control_gen": control_gen,
                "steps": [
                    { "tab": tab_id, "ref": opaque_ref, "action": "focus" },
                    { "tab": tab_id, "ref": opaque_ref, "action": "focus" }
                ]
            }),
        )
        .await
        .map_err(|e| e.to_string())
    });

    for _ in 0..100 {
        if adapter.blocked_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert_eq!(adapter.blocked_count(), 1, "step 0 should be in flight");

    let ctrl_sock = socket_path.clone();
    let (ctrl_sid, ctrl_tok) = (sid.clone(), token.clone());
    let ctrl_task = tokio::spawn(async move {
        run_cap_job(
            &ctrl_sock,
            &ctrl_sid,
            &ctrl_tok,
            "browser.control",
            json!({ "tab_id": tab_id, "action": "request_control" }),
        )
        .await
        .map_err(|e| e.to_string())
    });
    for _ in 0..50 {
        if state.get_tab(tab_id).await?.arbiter.control_generation() > control_gen {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    adapter.release_blocked();

    let ctrl = ctrl_task.await??;
    assert_eq!(ctrl["status"], "exited", "takeover failed: {ctrl}");
    assert_eq!(ctrl["result"]["owner"], "human");
    let batch = batch_task.await??;
    assert_eq!(batch["status"], "exited", "batch failed: {batch}");
    assert_eq!(batch["result"]["stopped_early"], true);
    assert_eq!(batch["result"]["stop_reason"], "control_generation_changed");
    assert_eq!(adapter.blocked_count(), 1, "step 1 must not execute");

    let _ = shutdown_tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn unit7_permissions_and_agent_grants() -> TestResult {
    use axp_browser_host::{AgentGrantBroker, SitePermissionBroker};
    use axp_browser_proto::{AgentGrantScope, ModalityKind, PermissionDecision, PermissionKind};

    let site_perms = SitePermissionBroker::in_memory()?;
    site_perms.set(
        "work",
        "https://app.example.com",
        "https://app.example.com",
        PermissionKind::WebAuthn,
        PermissionDecision::Allow,
    )?;
    assert_eq!(
        site_perms.get(
            "work",
            "https://app.example.com",
            "https://app.example.com",
            PermissionKind::WebAuthn,
        )?,
        PermissionDecision::Allow
    );

    let agent_grants = AgentGrantBroker::new();
    let mut scope = AgentGrantScope::default();
    scope.allowed_profiles.insert("work".to_owned());
    scope.modalities.insert(ModalityKind::Semantic);
    scope.max_actions = Some(1);
    agent_grants.grant_session(99, scope);
    assert!(agent_grants.check_modality(99, 1, "work", ModalityKind::Semantic));
    assert!(!agent_grants.check_modality(99, 1, "work", ModalityKind::Image));
    assert_eq!(agent_grants.consume_action_budget(99)?, 1);
    assert!(agent_grants.consume_action_budget(99).is_err());
    Ok(())
}

#[test]
fn unit7_vault_and_webauthn_validation() -> TestResult {
    use std::num::NonZeroU32;
    use std::time::Instant;

    use axp_browser_host::{
        ChildProcessSecurityPolicy, CoopCoepGroup, CredentialVault, ProcessSlotId, SiteInstanceKey,
        SitePermissionBroker, UserActivationState, WebAuthnBroker, WebAuthnRequest,
        derive_key_pbkdf2,
    };
    use axp_browser_proto::{PermissionDecision, PermissionKind};

    let iters = NonZeroU32::new(1000).ok_or("nonzero")?;
    let master_key = derive_key_pbkdf2(b"passphrase", b"unit7-salt", iters);
    let vault = CredentialVault::in_memory(master_key)?;
    vault.put(
        "work",
        "https://app.example.com",
        "login-1",
        "alice",
        "pw123",
    )?;
    assert_eq!(
        vault.list_entry_ids("work", "https://app.example.com")?,
        vec!["login-1".to_owned()]
    );
    let filled = vault
        .get_for_fill("work", "https://app.example.com", "login-1", true, 3, 3)?
        .ok_or("missing secret")?;
    assert_eq!(filled.username, "alice");
    assert!(
        vault
            .get_for_fill("work", "https://app.example.com", "login-1", false, 3, 3)
            .is_err()
    );
    assert!(
        vault
            .get_for_fill("work", "https://app.example.com", "login-1", true, 3, 4)
            .is_err()
    );

    let site_perms = SitePermissionBroker::in_memory()?;
    site_perms.set(
        "work",
        "https://app.example.com",
        "https://app.example.com",
        PermissionKind::WebAuthn,
        PermissionDecision::Allow,
    )?;

    let mut policy = ChildProcessSecurityPolicy::new();
    let slot = ProcessSlotId(1);
    policy.bind_process(
        slot,
        SiteInstanceKey {
            profile_id: "work".to_owned(),
            site_origin: "https://app.example.com".to_owned(),
            coop_coep: CoopCoepGroup::Default,
            backend: axp_browser_proto::EngineBackendKind::Core,
        },
    );
    policy.bind_frame(slot, 42)?;
    let mut activation = UserActivationState::new();
    let now = Instant::now();
    activation.notify_human_input(42, now);
    let validated = WebAuthnBroker::new().validate_request(
        &WebAuthnRequest {
            slot_id: 1,
            frame_id: 42,
            rp_id: "example.com".to_owned(),
            challenge_b64url: "dGVzdA".to_owned(),
            is_create: false,
        },
        &policy,
        &activation,
        Some(&site_perms),
        "https://app.example.com",
        now,
    )?;
    assert_eq!(validated.rp_id, "example.com");
    Ok(())
}

#[test]
fn unit7_lifecycle_and_link_router() -> TestResult {
    use axp_browser_host::{
        DemotionOutcome, HostPattern, LinkRouteRule, LinkRouter, OpenerEdge, OpenerRegistry,
        RouteSource, TabLifecycleController, WakeOutcome, apply_cross_profile_isolation,
    };
    use axp_browser_proto::{DiscardBlocker, DiscardBlockers, TabLifecycleState};

    let mut unsaved = DiscardBlockers::empty();
    unsaved.insert(DiscardBlocker::UnsavedForm);
    assert_eq!(
        TabLifecycleController::try_sleep(TabLifecycleState::Background, unsaved),
        DemotionOutcome::Transitioned(TabLifecycleState::Sleeping)
    );
    assert!(matches!(
        TabLifecycleController::try_hibernate(TabLifecycleState::Sleeping, unsaved),
        DemotionOutcome::Declined(_)
    ));
    assert_eq!(
        TabLifecycleController::wake(TabLifecycleState::Hibernated, false),
        (TabLifecycleState::Active, WakeOutcome::RequiresReload)
    );

    let router = LinkRouter::new(
        "personal".to_owned(),
        vec![LinkRouteRule {
            id: "corp".to_owned(),
            order: 1,
            enabled: true,
            source: RouteSource::AnyTab,
            host_pattern: HostPattern::SuffixWildcard("corp.test".to_owned()),
            path_prefix: None,
            query_match: None,
            target_profile_id: "work".to_owned(),
            re_evaluate_on_redirect: true,
        }],
    );
    let mut headers = vec![
        ("Authorization".to_owned(), "Bearer secret".to_owned()),
        ("Referer".to_owned(), "https://personal.test/".to_owned()),
    ];
    let decision = router.evaluate_redirect(
        "https://personal.test",
        "https://portal.corp.test/?gclid=999",
        "personal",
        &mut headers,
    );
    assert_eq!(decision.target_profile_id, "work");
    assert!(decision.strip_referer);
    assert!(decision.sever_opener);
    assert!(!decision.sanitized_url.contains("gclid"));

    let mut openers = OpenerRegistry::new();
    openers.register(OpenerEdge {
        opener_tab_id: 1,
        popup_tab_id: 2,
        opener_origin_id: 1,
        popup_origin_id: 2,
        closed: false,
    })?;
    apply_cross_profile_isolation(&mut openers, 2, &mut headers);
    assert!(openers.get(2).is_none());
    assert!(headers.is_empty());
    Ok(())
}

#[cfg(target_os = "linux")]
fn setup_test_shell_control_server() -> TestResult<(
    std::path::PathBuf,
    std::path::PathBuf,
    String,
    std::sync::Arc<axp_browser_host::ShellControlServer>,
)> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::{ShellControlServer, mint_surface_token};
    use axp_browser_proto::ShellControlAuth;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "axp-shell-control-test-{}-{nonce}",
        std::process::id()
    ));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let socket_path = dir.join("control.sock");

    let status = std::fs::read_to_string("/proc/self/status")?;
    let euid: u32 = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .ok_or("missing effective uid")?
        .parse()?;

    let token = mint_surface_token()?;
    let auth = ShellControlAuth::new(token.as_bytes().to_vec())?;
    let server = Arc::new(ShellControlServer::bind(&socket_path, auth, euid)?);
    Ok((dir, socket_path, token, server))
}

#[cfg(target_os = "linux")]
fn assert_privileged_denied(resp: &axp_browser_proto::ShellControlResponse) {
    assert!(!resp.ok);
    assert_eq!(resp.privilege, None);
    let err_msg = resp
        .error
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        err_msg.contains("privileged") || err_msg.contains("denied"),
        "expected privileged/denied error, got: {err_msg}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_control_server_enforces_two_tier_auth_and_link_routing() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::{
        HostPattern, LinkRouteRule, LinkRouter, RouteSource, send_shell_control_request,
    };
    use axp_browser_proto::{ControlPrivilege, ShellControlCommand, ShellControlRequest};

    let (dir, socket_path, token, server) = setup_test_shell_control_server()?;
    let router = LinkRouter::new(
        "personal".to_owned(),
        vec![LinkRouteRule {
            id: "corp".to_owned(),
            order: 1,
            enabled: true,
            source: RouteSource::ExternalOs,
            host_pattern: HostPattern::SuffixWildcard("corp.test".to_owned()),
            path_prefix: None,
            query_match: None,
            target_profile_id: "work".to_owned(),
            re_evaluate_on_redirect: true,
        }],
    );

    let srv = Arc::clone(&server);
    let server_task = tokio::spawn(async move {
        let mut routed_profile = None;
        let mut taken_over_tab = None;
        for _ in 0..4 {
            srv.accept_one(|privilege, cmd| match cmd {
                ShellControlCommand::OpenExternalUrl { url, .. } => {
                    assert_eq!(privilege, ControlPrivilege::UnprivilegedCli);
                    routed_profile = Some(router.evaluate(&url, None).target_profile_id);
                    Ok(())
                }
                ShellControlCommand::TakeOver { tab_id } => {
                    assert_eq!(privilege, ControlPrivilege::PrivilegedShell);
                    taken_over_tab = Some(tab_id);
                    Ok(())
                }
                other => Err(format!("unexpected command: {}", other.kind_name())),
            })
            .await?;
        }
        Ok::<_, HostError>((routed_profile, taken_over_tab))
    });

    let open_resp = send_shell_control_request(
        &socket_path,
        &ShellControlRequest {
            token: None,
            command: ShellControlCommand::OpenExternalUrl {
                url: "https://portal.corp.test/?utm_source=cli".to_owned(),
                activation_token: None,
            },
        },
    )
    .await?;
    assert!(open_resp.ok);
    assert_eq!(open_resp.privilege, Some(ControlPrivilege::UnprivilegedCli));
    assert!(open_resp.error.is_none());

    assert_privileged_denied(
        &send_shell_control_request(
            &socket_path,
            &ShellControlRequest {
                token: None,
                command: ShellControlCommand::TakeOver { tab_id: 7 },
            },
        )
        .await?,
    );
    assert_privileged_denied(
        &send_shell_control_request(
            &socket_path,
            &ShellControlRequest {
                token: None,
                command: ShellControlCommand::GrantAgent {
                    session_id: "s1".to_owned(),
                    capability: "input".to_owned(),
                },
            },
        )
        .await?,
    );

    let takeover_ok = send_shell_control_request(
        &socket_path,
        &ShellControlRequest {
            token: Some(token),
            command: ShellControlCommand::TakeOver { tab_id: 7 },
        },
    )
    .await?;
    assert!(takeover_ok.ok);
    assert_eq!(
        takeover_ok.privilege,
        Some(ControlPrivilege::PrivilegedShell)
    );
    assert!(takeover_ok.error.is_none());

    let (routed_profile, taken_over_tab) = server_task.await??;
    assert_eq!(routed_profile.as_deref(), Some("work"));
    assert_eq!(taken_over_tab, Some(7));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn unit14_engine_backend_router_guardrails() -> TestResult {
    use std::path::PathBuf;

    use axp_browser_host::{BackendUsageMetrics, EngineBackendRouter, MAX_CAPABILITY_LOG_ENTRIES};
    use axp_browser_proto::EngineBackendKind;

    // 1. Default without Compat binary always routes to Core and rejects opt-in.
    let mut core_only = EngineBackendRouter::new(None);
    assert!(!core_only.is_compat_installed());
    assert_eq!(
        core_only.route("default", "https://example.test"),
        EngineBackendKind::Core
    );
    assert_eq!(
        core_only
            .opt_in_compat("default", "https://example.test", true, false)
            .expect_err("uninstalled compat must fail"),
        HostError::UnsupportedCapability {
            origin: "https://example.test".to_owned(),
            capability: "compat_backend".to_owned(),
        }
    );

    // 2. Installed Compat binary still requires explicit confirmation and flags fresh session.
    let mut router = EngineBackendRouter::new(Some(PathBuf::from("/opt/axp/compat-sidecar")));
    assert!(matches!(
        router.opt_in_compat("work", "https://app.test", false, true),
        Err(HostError::Unauthorized(_))
    ));
    let opt_in = router.opt_in_compat("work", "https://app.test", true, true)?;
    assert_eq!(opt_in.backend, EngineBackendKind::Compat);
    assert!(opt_in.requires_fresh_session);
    assert_eq!(
        router.route("work", "https://app.test"),
        EngineBackendKind::Compat
    );
    assert_eq!(
        router.route("work", "https://other.test"),
        EngineBackendKind::Core
    );
    assert_eq!(
        router.route("personal", "https://app.test"),
        EngineBackendKind::Core
    );

    // 3. Separate navigation metrics and bounded local-only missing-capability log.
    router.record_navigation(EngineBackendKind::Core);
    router.record_navigation(EngineBackendKind::Compat);
    router.record_navigation(EngineBackendKind::Core);
    assert_eq!(
        router.metrics(),
        BackendUsageMetrics {
            core_navigations: 2,
            compat_navigations: 1,
            compat_installed: true,
        }
    );
    for idx in 0..=MAX_CAPABILITY_LOG_ENTRIES {
        router.record_missing_capability("https://app.test", &format!("feature-{idx}"), idx as u64);
    }
    let caps = router.missing_capabilities();
    assert_eq!(caps.len(), MAX_CAPABILITY_LOG_ENTRIES);
    assert_eq!(caps[0].capability, "feature-1");
    Ok(())
}

#[test]
fn unit14_backend_switch_fencing_and_pool_isolation() -> TestResult {
    use axp_browser_host::{
        CoopCoepGroup, DispatchDecision, EngineBackendRouter, ReceiptLedger, SiteInstanceKey,
        SiteProcessPool,
    };
    use axp_browser_proto::{ActionReceipt, ActionStatus, EngineBackendKind};

    // 1. Core -> Compat switch fencing marks Dispatched receipts OutcomeUnknown and bumps epoch.
    let ledger = ReceiptLedger::in_memory()?;
    assert_eq!(
        ledger.begin_dispatch("op-switch-1", 10)?,
        DispatchDecision::Proceed
    );
    assert_eq!(
        ledger.begin_dispatch("op-switch-2", 11)?,
        DispatchDecision::Proceed
    );
    ledger.record_outcome(ActionReceipt {
        op_id: "op-switch-2".to_owned(),
        op_seq: 11,
        status: ActionStatus::Verified,
        reason: None,
        document_epoch: 3,
    })?;
    let fenced = EngineBackendRouter::fence_backend_switch(
        &ledger,
        3,
        &["op-switch-1".to_owned(), "op-switch-2".to_owned()],
    )?;
    assert_eq!(fenced.fenced_op_ids, vec!["op-switch-1".to_owned()]);
    assert_eq!(fenced.new_document_epoch, 4);
    assert!(fenced.reset_required);
    assert_eq!(
        ledger.get("op-switch-1")?.map(|r| r.status),
        Some(ActionStatus::OutcomeUnknown)
    );
    assert_eq!(
        ledger.get("op-switch-2")?.map(|r| r.status),
        Some(ActionStatus::Verified)
    );

    // 2. SiteProcessPool isolates Core and Compat slots for identical (profile, origin, coop_coep).
    let mut pool = SiteProcessPool::new();
    let core_key = SiteInstanceKey::new("work", "https://app.test", CoopCoepGroup::Default)?;
    assert_eq!(core_key.backend, EngineBackendKind::Core);
    let compat_key = core_key.clone().with_backend(EngineBackendKind::Compat);
    let core_slot = pool.allocate_or_reuse(core_key.clone())?;
    let compat_slot = pool.allocate_or_reuse(compat_key.clone())?;
    assert_ne!(core_slot, compat_slot);
    assert_eq!(pool.slot_for_key(&core_key), Some(core_slot));
    assert_eq!(pool.slot_for_key(&compat_key), Some(compat_slot));
    assert_eq!(pool.slot_count(), 2);

    Ok(())
}

#[test]
fn browser_server_state_wires_host_subsystems_defaults() -> TestResult {
    use axp_browser_host::BrowserServerState;
    use axp_browser_proto::{AiMode, ExtensionId};

    let adapter = std::sync::Arc::new(InProcessTestAdapter::new());
    let state = BrowserServerState::new(adapter)?;
    let subsystems = state.subsystems();

    let grants = subsystems
        .agent_grants()
        .lock()
        .map_err(|_| "agent_grants lock poisoned")?;
    assert!(!grants.check_capability(1, "default", "browser.act"));
    drop(grants);

    let backend_router = subsystems
        .backend_router()
        .lock()
        .map_err(|_| "backend_router lock poisoned")?;
    assert_eq!(backend_router.metrics().compat_navigations, 0);
    drop(backend_router);

    let link_router = subsystems
        .link_router()
        .lock()
        .map_err(|_| "link_router lock poisoned")?;
    let decision = link_router.evaluate("https://example.test", None);
    assert_eq!(decision.target_profile_id, "default");
    drop(link_router);

    let extensions = subsystems
        .extensions()
        .lock()
        .map_err(|_| "extensions lock poisoned")?;
    assert!(
        extensions
            .extension_kind(&ExtensionId::new("missing")?)
            .is_none()
    );
    drop(extensions);

    let ai_router = subsystems
        .ai_router()
        .lock()
        .map_err(|_| "ai_router lock poisoned")?;
    assert_eq!(ai_router.mode(), AiMode::Disabled);
    drop(ai_router);

    let sync = subsystems.sync().lock().map_err(|_| "sync lock poisoned")?;
    assert!(sync.is_none());

    Ok(())
}

struct EchoInputAdapter {
    inner: InProcessTestAdapter,
}

impl EngineAdapter for EchoInputAdapter {
    async fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.open_url(tab_id, url).await
    }
    async fn navigate(
        &self,
        tab_id: u64,
        frame_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.inner.navigate(tab_id, frame_id, url).await
    }
    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        self.inner.watermark(frame_id).await
    }
    async fn wait_settled(
        &self,
        frame_id: u64,
        quiet_window_ms: u64,
        max_wait_ms: u64,
    ) -> Result<axp_browser_host::SettledState, HostError> {
        self.inner
            .wait_settled(frame_id, quiet_window_ms, max_wait_ms)
            .await
    }
    async fn observe(
        &self,
        frame_id: u64,
        since_cursor: Option<u64>,
        max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        self.inner.observe(frame_id, since_cursor, max_nodes).await
    }
    async fn find(
        &self,
        frame_id: u64,
        query: &str,
        limit: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        self.inner.find(frame_id, query, limit).await
    }
    async fn act(
        &self,
        request: axp_browser_host::ActRequest,
    ) -> Result<axp_browser_host::ActionResult, HostError> {
        self.inner.act(request).await
    }
    async fn send_input(
        &self,
        _frame_id: u64,
        event: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        let nav = match event {
            axp_browser_ipc::WireInputEvent::PointerUp { button: 0, .. } => {
                Some("https://example.test/next".to_owned())
            }
            _ => None,
        };
        Ok(axp_browser_host::InputResult {
            applied: true,
            navigate_url: nav,
            mutation_seq: 42,
            cursor: 9,
        })
    }
    async fn query_devtools(
        &self,
        _frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        Ok(axp_browser_proto::DevToolsSnapshot::default())
    }
    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        self.inner.push_control_generation(control_generation).await
    }
    async fn capture(
        &self,
        frame_id: u64,
        max_width: u32,
        max_height: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        self.inner.capture(frame_id, max_width, max_height).await
    }
    async fn close(&self, tab_id: u64) -> Result<(), HostError> {
        self.inner.close(tab_id).await
    }
}

#[tokio::test]
async fn socket_pair_adapter_forwards_input_events_over_ipc() -> TestResult {
    use axp_browser_host::serve_renderer_loop;
    use axp_browser_ipc::WireInputEvent;

    let (host_tx, renderer_tx) = FramedTransport::pair()?;
    let renderer_adapter = EchoInputAdapter {
        inner: InProcessTestAdapter::new(),
    };
    let renderer_task =
        tokio::spawn(async move { serve_renderer_loop(renderer_tx, renderer_adapter).await });

    let adapter = SocketPairAdapter::for_loopback(host_tx);
    let nav = adapter.open_url(1, "https://example.test/start").await?;

    let up = adapter
        .send_input(
            nav.frame_id,
            WireInputEvent::PointerUp {
                x: 20,
                y: 20,
                button: 0,
            },
        )
        .await?;
    assert!(up.applied);
    assert_eq!(
        up.navigate_url.as_deref(),
        Some("https://example.test/next")
    );
    assert_eq!(up.mutation_seq, 42);
    assert_eq!(up.cursor, 9);

    let wheel = adapter
        .send_input(nav.frame_id, WireInputEvent::Wheel { dx: 0.0, dy: 96.0 })
        .await?;
    assert!(wheel.applied);
    assert_eq!(wheel.navigate_url, None);

    adapter.close(1).await?;
    drop(adapter);
    let _ = renderer_task.await;
    Ok(())
}

#[test]
fn production_host_subsystems_fail_closed_on_ungranted_agent_actions() -> Result<(), HostError> {
    use axp_browser_host::HostSubsystems;

    let dev = HostSubsystems::new("default")?;
    assert!(!dev.enforce_agent_grants());
    assert!(
        dev.check_agent_capability(1, "default", "browser.act")
            .is_ok()
    );

    let prod = HostSubsystems::new_production("default")?;
    assert!(prod.enforce_agent_grants());
    let err = prod
        .check_agent_capability(1, "default", "browser.act")
        .expect_err("ungranted agent action must fail closed in production mode");
    assert!(matches!(err, HostError::Unauthorized(_)));
    Ok(())
}

#[tokio::test]
async fn live_ai_bridge_rejects_empty_opt_in_endpoint_and_model() {
    use axp_browser_host::{AiLiveRequest, ai_ask, ai_summarize};
    use axp_browser_proto::AiProviderKind;

    let empty_endpoint = AiLiveRequest {
        provider: AiProviderKind::Ollama,
        endpoint_url: "   ".to_owned(),
        model: "llama3".to_owned(),
        api_key: None,
        max_tokens: 128,
    };
    assert!(
        ai_summarize(&empty_endpoint, "https://example.com", "T", "body")
            .await
            .is_err()
    );

    let empty_model = AiLiveRequest {
        provider: AiProviderKind::Ollama,
        endpoint_url: "http://127.0.0.1:11434".to_owned(),
        model: String::new(),
        api_key: None,
        max_tokens: 128,
    };
    assert!(
        ai_ask(&empty_model, "what?", "https://example.com", "T", "body")
            .await
            .is_err()
    );
}

#[test]
fn compat_sidecar_rejects_missing_binary_enforces_opt_in_and_fences_receipts()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_host::{
        BrowserServerOptions, BrowserServerState, CompatSidecarAdapter, CompatSidecarConfig,
        DispatchDecision, HostError, InProcessTestAdapter, ReceiptLedger,
    };
    use axp_browser_proto::{ActionStatus, EngineBackendKind};

    let missing_path =
        std::env::temp_dir().join(format!("axp-missing-compat-sidecar-{}", std::process::id()));
    let _ = std::fs::remove_file(&missing_path);
    let err = CompatSidecarAdapter::new(CompatSidecarConfig::new(&missing_path))
        .expect_err("missing sidecar binary must fail");
    assert!(
        matches!(err, HostError::InvalidInput(ref msg) if msg.starts_with("compat sidecar binary not installed:")),
        "unexpected error: {err}"
    );

    let fake_bin =
        std::env::temp_dir().join(format!("axp-fake-compat-sidecar-{}", std::process::id()));
    std::fs::write(&fake_bin, b"#!/bin/sh\nexit 0\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_bin)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bin, perms)?;
    }
    let mut adapter = CompatSidecarAdapter::new(CompatSidecarConfig::new(&fake_bin))?;

    let unconfirmed = adapter.opt_in_origin("work", "https://app.test", false, true);
    assert!(matches!(unconfirmed, Err(HostError::Unauthorized(_))));
    assert_eq!(
        adapter.route("work", "https://app.test"),
        EngineBackendKind::Core
    );

    let ledger = ReceiptLedger::in_memory()?;
    assert_eq!(
        ledger.begin_dispatch("op-compat-1", 1)?,
        DispatchDecision::Proceed
    );
    let (opt_in, fencing) = adapter.switch_to_compat(
        "work",
        "https://app.test",
        true,
        true,
        &ledger,
        3,
        &["op-compat-1".to_owned()],
    )?;
    assert_eq!(opt_in.backend, EngineBackendKind::Compat);
    assert!(opt_in.requires_fresh_session);
    assert_eq!(fencing.fenced_op_ids, vec!["op-compat-1".to_owned()]);
    assert_eq!(fencing.new_document_epoch, 4);
    assert!(fencing.reset_required);
    assert_eq!(
        adapter.route("work", "https://app.test"),
        EngineBackendKind::Compat
    );
    let rec = ledger
        .get("op-compat-1")?
        .ok_or("missing fenced receipt op-compat-1")?;
    assert_eq!(rec.status, ActionStatus::OutcomeUnknown);

    let prod_state = BrowserServerState::with_options(
        std::sync::Arc::new(InProcessTestAdapter::new()),
        BrowserServerOptions::production(),
    )?;
    assert!(prod_state.subsystems().enforce_agent_grants());

    let _ = std::fs::remove_file(&fake_bin);
    Ok(())
}

#[test]
fn export_har_1_2_serializes_valid_har_and_enforces_entry_bound() -> Result<(), HostError> {
    use axp_browser_host::{MAX_HAR_ENTRIES, export_har_1_2};
    use axp_browser_proto::DevToolsNetworkEntry;

    let entries = vec![
        DevToolsNetworkEntry {
            method: "GET".to_owned(),
            url: "https://example.test/index.html".to_owned(),
            status: 200,
            bytes: 1_024,
            duration_ms: 42,
        },
        DevToolsNetworkEntry {
            method: "POST".to_owned(),
            url: "https://example.test/api".to_owned(),
            status: 201,
            bytes: 256,
            duration_ms: 17,
        },
    ];

    let json = export_har_1_2("Browsr", "0.1.0", &entries)?;
    let parsed: serde_json::Value =
        serde_json::from_str(&json).map_err(|err| HostError::InvalidInput(err.to_string()))?;

    assert_eq!(parsed["log"]["version"], "1.2");
    assert_eq!(parsed["log"]["creator"]["name"], "Browsr");
    assert_eq!(parsed["log"]["creator"]["version"], "0.1.0");
    let har_entries = parsed["log"]["entries"]
        .as_array()
        .ok_or_else(|| HostError::InvalidInput("missing log.entries array".to_owned()))?;
    assert_eq!(har_entries.len(), 2);
    assert_eq!(
        har_entries[0]["startedDateTime"],
        "1970-01-01T00:00:00.000Z"
    );
    assert_eq!(har_entries[0]["time"], 42);
    assert_eq!(har_entries[0]["request"]["method"], "GET");
    assert_eq!(
        har_entries[0]["request"]["url"],
        "https://example.test/index.html"
    );
    assert_eq!(har_entries[0]["response"]["status"], 200);
    assert_eq!(har_entries[0]["response"]["statusText"], "OK");
    assert_eq!(har_entries[0]["response"]["content"]["size"], 1_024);
    assert!(har_entries[0]["cache"].is_object());
    assert_eq!(har_entries[0]["timings"]["wait"], 42);
    assert_eq!(har_entries[1]["response"]["status"], 201);
    assert_eq!(har_entries[1]["response"]["statusText"], "Created");

    let oversized: Vec<DevToolsNetworkEntry> = (0..=MAX_HAR_ENTRIES)
        .map(|i| DevToolsNetworkEntry {
            method: "GET".to_owned(),
            url: format!("https://example.test/{i}"),
            status: 200,
            bytes: 1,
            duration_ms: 1,
        })
        .collect();
    assert!(matches!(
        export_har_1_2("Browsr", "0.1.0", &oversized),
        Err(HostError::InvalidInput(_))
    ));
    Ok(())
}

#[test]
fn update_manifest_verifies_ed25519_signature_and_artifact_sha256()
-> Result<(), Box<dyn std::error::Error>> {
    use axp_browser_host::{
        UpdateManifest, canonical_manifest_payload, encode_hex, verify_artifact_sha256,
        verify_update_manifest,
    };
    use ring::digest::{SHA256, digest};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    let seed = [7u8; 32];
    let key_pair =
        Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|err| format!("key rejected: {err}"))?;
    let pub_key: [u8; 32] = key_pair.public_key().as_ref().try_into()?;

    let artifact_bytes = b"browsr-release-archive-v0.2.0";
    let sha256_hex = encode_hex(digest(&SHA256, artifact_bytes).as_ref());

    let mut manifest = UpdateManifest {
        version: "0.2.0".to_owned(),
        channel: "stable".to_owned(),
        platform: "x86_64-unknown-linux-gnu".to_owned(),
        artifact_url: "https://updates.example.test/browsr-0.2.0.tar.zst".to_owned(),
        sha256_hex: sha256_hex.clone(),
        published_at: "2026-12-20T00:00:00Z".to_owned(),
        signature_hex: String::new(),
    };
    let payload = canonical_manifest_payload(&manifest);
    let sig = key_pair.sign(&payload);
    manifest.signature_hex = encode_hex(sig.as_ref());

    verify_update_manifest(&manifest, &pub_key)?;
    verify_artifact_sha256(artifact_bytes, &sha256_hex)?;

    // Reject corrupted artifact bytes.
    assert!(matches!(
        verify_artifact_sha256(b"corrupted-bytes", &sha256_hex),
        Err(HostError::InvalidInput(_))
    ));

    // Reject tampered payload field.
    let mut tampered_version = manifest.clone();
    tampered_version.version = "0.2.1".to_owned();
    assert!(matches!(
        verify_update_manifest(&tampered_version, &pub_key),
        Err(HostError::Unauthorized(_))
    ));

    // Reject tampered URL (even valid HTTPS).
    let mut tampered_url = manifest.clone();
    tampered_url.artifact_url = "https://evil.example.test/browsr.tar.zst".to_owned();
    assert!(matches!(
        verify_update_manifest(&tampered_url, &pub_key),
        Err(HostError::Unauthorized(_))
    ));

    // Reject tampered hash (even valid 64-char hex).
    let mut tampered_hash = manifest.clone();
    tampered_hash.sha256_hex = "0".repeat(64);
    assert!(matches!(
        verify_update_manifest(&tampered_hash, &pub_key),
        Err(HostError::Unauthorized(_))
    ));

    // Reject non-HTTPS URL even if validly signed.
    let mut http_manifest = manifest;
    http_manifest.artifact_url = "http://updates.example.test/browsr-0.2.0.tar.zst".to_owned();
    let http_payload = canonical_manifest_payload(&http_manifest);
    http_manifest.signature_hex = encode_hex(key_pair.sign(&http_payload).as_ref());
    assert!(matches!(
        verify_update_manifest(&http_manifest, &pub_key),
        Err(HostError::InvalidInput(_))
    ));

    Ok(())
}

#[test]
fn keyring_manager_fallback_round_trip_and_redacted_debug() -> Result<(), HostError> {
    use axp_browser_host::{FallbackVaultKeyring, KeyringBackend, KeyringManager};
    use zeroize::Zeroizing;

    struct UnavailableOsKeyring;

    impl KeyringBackend for UnavailableOsKeyring {
        fn store_secret(
            &self,
            _service: &str,
            _account: &str,
            _secret: &[u8],
        ) -> Result<(), HostError> {
            Err(HostError::Storage("no keyring daemon".to_owned()))
        }

        fn load_secret(
            &self,
            _service: &str,
            _account: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, HostError> {
            Err(HostError::Storage("no keyring daemon".to_owned()))
        }

        fn delete_secret(&self, _service: &str, _account: &str) -> Result<bool, HostError> {
            Err(HostError::Storage("no keyring daemon".to_owned()))
        }
    }

    let key = Zeroizing::new([0x42u8; 32]);
    let fallback = FallbackVaultKeyring::in_memory(key)?;
    let manager = KeyringManager::with_backends(Box::new(UnavailableOsKeyring), fallback);
    let secret = b"super-secret-sync-token-9f8e7d";

    manager.store_secret("axp-browser-sync", "default", secret)?;
    let dbg = format!("{manager:?}");
    assert!(!dbg.contains("super-secret-sync-token-9f8e7d"));
    assert!(dbg.contains("[REDACTED]"));

    let loaded = manager
        .load_secret("axp-browser-sync", "default")?
        .expect("secret must round-trip through encrypted fallback");
    assert_eq!(loaded.as_slice(), secret);

    assert!(manager.delete_secret("axp-browser-sync", "default")?);
    assert!(
        manager
            .load_secret("axp-browser-sync", "default")?
            .is_none()
    );
    Ok(())
}

#[test]
fn host_subsystems_keyring_round_trips_sync_key_and_saved_password() -> Result<(), HostError> {
    use axp_browser_host::{FallbackVaultKeyring, HostSubsystems, KeyringBackend, KeyringManager};
    use zeroize::Zeroizing;

    struct DisabledOsKeyring;

    impl KeyringBackend for DisabledOsKeyring {
        fn store_secret(
            &self,
            _service: &str,
            _account: &str,
            _secret: &[u8],
        ) -> Result<(), HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }

        fn load_secret(
            &self,
            _service: &str,
            _account: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }

        fn delete_secret(&self, _service: &str, _account: &str) -> Result<bool, HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }
    }

    let subsystems = HostSubsystems::new("default")?;
    let fallback = FallbackVaultKeyring::in_memory(Zeroizing::new([0x7Au8; 32]))?;
    subsystems.set_keyring(KeyringManager::with_backends(
        Box::new(DisabledOsKeyring),
        fallback,
    ))?;

    let sync_root_key = [0x11u8; 32];
    subsystems.store_sync_root_key("default", &sync_root_key)?;
    let loaded_key = subsystems
        .load_sync_root_key("default")?
        .expect("sync root key must load");
    assert_eq!(loaded_key.as_slice(), &sync_root_key);

    let password = b"correct-horse-battery-staple";
    subsystems.store_saved_password("alice@example.test", password)?;
    let loaded_pw = subsystems
        .load_saved_password("alice@example.test")?
        .expect("saved password must load");
    assert_eq!(loaded_pw.as_slice(), password);

    Ok(())
}

#[test]
fn host_subsystems_load_or_create_sync_root_key_and_login_crud() -> Result<(), HostError> {
    use axp_browser_host::{FallbackVaultKeyring, HostSubsystems, KeyringBackend, KeyringManager};
    use zeroize::Zeroizing;

    struct DisabledOsKeyring;

    impl KeyringBackend for DisabledOsKeyring {
        fn store_secret(
            &self,
            _service: &str,
            _account: &str,
            _secret: &[u8],
        ) -> Result<(), HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }

        fn load_secret(
            &self,
            _service: &str,
            _account: &str,
        ) -> Result<Option<Zeroizing<Vec<u8>>>, HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }

        fn delete_secret(&self, _service: &str, _account: &str) -> Result<bool, HostError> {
            Err(HostError::Storage("os keyring unavailable".to_owned()))
        }
    }

    let subsystems = HostSubsystems::new("default")?;
    let fallback = FallbackVaultKeyring::in_memory(Zeroizing::new([0x5Cu8; 32]))?;
    subsystems.set_keyring(KeyringManager::with_backends(
        Box::new(DisabledOsKeyring),
        fallback,
    ))?;

    let first = subsystems.load_or_create_sync_root_key("work")?;
    let second = subsystems.load_or_create_sync_root_key("work")?;
    assert_eq!(first.as_bytes(), second.as_bytes());

    let account = "bob@example.test";
    let secret = b"s3cr3t-passphrase";
    subsystems.save_login_credential(account, secret)?;
    let loaded = subsystems
        .load_login_credential(account)?
        .expect("saved login credential must load");
    assert_eq!(loaded.as_slice(), secret);
    assert!(subsystems.delete_login_credential(account)?);
    assert!(subsystems.load_login_credential(account)?.is_none());

    Ok(())
}

struct RedactingCaptureAdapter;

impl EngineAdapter for RedactingCaptureAdapter {
    async fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        Ok(axp_browser_host::NavigatedState {
            tab_id,
            frame_id: 1,
            origin_id: 10,
            document_epoch: 1,
            url: url.to_owned(),
        })
    }

    async fn navigate(
        &self,
        _tab_id: u64,
        _frame_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.open_url(1, url).await
    }

    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        Ok(axp_browser_host::WatermarkState {
            frame_id,
            document_epoch: 1,
            mutation_seq: 1,
            cursor: 1,
        })
    }

    async fn wait_settled(
        &self,
        frame_id: u64,
        _quiet_window_ms: u64,
        _max_wait_ms: u64,
    ) -> Result<axp_browser_host::SettledState, HostError> {
        Ok(axp_browser_host::SettledState {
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
        _since_cursor: Option<u64>,
        _max_nodes: u32,
    ) -> Result<WireObservation, HostError> {
        Ok(WireObservation::Patch(WireProjectionPatch {
            frame_id,
            origin_id: 10,
            document_epoch: 1,
            cursor: 1,
            mutation_seq: 1,
            is_snapshot: true,
            omitted_nodes: 0,
            nodes: vec![WireNodeEntry {
                slot_index: 5,
                slot_generation: 1,
                parent_slot: NO_PARENT,
                role: "textbox".to_owned(),
                label: "secret".to_owned(),
                value: None,
                bounds: [1.0, 1.0, 2.0, 2.0],
                enabled: None,
                focused: None,
                selected: None,
                expanded: None,
            }],
            removed_slots: Vec::new(),
            geometry_scroll_deltas: Vec::new(),
        }))
    }

    async fn find(
        &self,
        _frame_id: u64,
        _query: &str,
        _limit: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        Ok(Vec::new())
    }

    async fn act(&self, _request: ActRequest) -> Result<axp_browser_host::ActionResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn push_control_generation(&self, control_generation: u64) -> Result<u64, HostError> {
        Ok(control_generation)
    }

    async fn capture(
        &self,
        _frame_id: u64,
        _max_width: u32,
        _max_height: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        Ok(axp_browser_host::CaptureResult {
            width: 4,
            height: 4,
            rgba: vec![0xAAu8; 4 * 4 * 4],
            sensitive_rects: vec![axp_browser_ipc::WireRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            }],
        })
    }

    async fn send_input(
        &self,
        _frame_id: u64,
        _event: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn query_devtools(
        &self,
        _frame_id: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        Ok(axp_browser_proto::DevToolsSnapshot::default())
    }

    async fn close(&self, _tab_id: u64) -> Result<(), HostError> {
        Ok(())
    }
}

struct CaptureTestServer {
    dir: std::path::PathBuf,
    socket_path: std::path::PathBuf,
    sid: String,
    token: String,
    tab_id: u64,
    target_ref: String,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    srv_task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl CaptureTestServer {
    async fn start(label: &str) -> Result<Self, Box<dyn std::error::Error>> {
        use std::os::unix::fs::DirBuilderExt as _;
        use std::time::{SystemTime, UNIX_EPOCH};

        use serde_json::json;

        let app_state = axp_browser_host::build_browser_app_state(std::sync::Arc::new(
            RedactingCaptureAdapter,
        ))?;
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "axp-host-unit2-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let socket_path = dir.join("axp.sock");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let srv_path = socket_path.clone();
        let srv_task = tokio::spawn(async move {
            axp_browser_host::serve_browser_unix_with_shutdown(&srv_path, app_state, async {
                let _ = shutdown_rx.await;
            })
            .await
        });
        for _ in 0..100 {
            if socket_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (sid, token) = open_v1_session(&socket_path).await?;
        let opened = run_cap_job(
            &socket_path,
            &sid,
            &token,
            "browser.open",
            json!({ "url": "https://example.test/redact" }),
        )
        .await?;
        let tab_id = opened["result"]["tab_id"]
            .as_u64()
            .ok_or("missing tab_id")?;
        let observed = run_cap_job(
            &socket_path,
            &sid,
            &token,
            "browser.observe",
            json!({ "tab_id": tab_id }),
        )
        .await?;
        let target_ref = observed["result"]["nodes"][0]["opaque_ref"]
            .as_str()
            .ok_or("missing opaque_ref")?
            .to_owned();
        Ok(Self {
            dir,
            socket_path,
            sid,
            token,
            tab_id,
            target_ref,
            shutdown_tx,
            srv_task,
        })
    }

    async fn finish(self) -> TestResult {
        let _ = self.shutdown_tx.send(());
        self.srv_task.await??;
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

fn expected_masked_4x4() -> Result<Vec<u8>, axp_browser_present::PresentError> {
    use axp_browser_present::{DamageRect, SensitiveReason, SensitiveRect, mask_rgba_for_agent};

    let mut buf = vec![0xAAu8; 4 * 4 * 4];
    mask_rgba_for_agent(
        4,
        4,
        &mut buf,
        &[SensitiveRect {
            rect: DamageRect {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
            reason: SensitiveReason::HostPolicyRule,
        }],
    )?;
    Ok(buf)
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_masks_sensitive_rects_and_supports_include_bytes_toggle() -> TestResult {
    use axp_browser_present::{MAX_ENCODED_CAPTURE_BYTES, encode_rgba_png};
    use serde_json::json;

    let srv = CaptureTestServer::start("mask").await?;
    let expected_masked = expected_masked_4x4()?;
    let expected_png = encode_rgba_png(4, 4, &expected_masked, MAX_ENCODED_CAPTURE_BYTES)?;

    let full = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({ "tab_id": srv.tab_id }),
    )
    .await?;
    assert_eq!(full["status"], "exited", "full capture failed: {full}");
    assert_eq!(full["result"]["redacted_regions"], 1);
    assert_eq!(
        full["result"]["digest_hex"],
        axp_browser_net::sha256_hex(&expected_masked)
    );
    assert_ne!(
        full["result"]["digest_hex"],
        axp_browser_net::sha256_hex(&[0xAAu8; 4 * 4 * 4])
    );
    assert_eq!(full["result"]["mime_type"], "image/png");
    assert_eq!(full["result"]["byte_length"], expected_png.len());
    assert_eq!(
        full["result"]["image_base64"],
        axp_browser_net::base64_encode(&expected_png)
    );

    let meta_only = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({ "tab_id": srv.tab_id, "include_bytes": false }),
    )
    .await?;
    assert_eq!(meta_only["status"], "exited");
    assert!(meta_only["result"].get("image_base64").is_none());
    assert!(meta_only["result"].get("mime_type").is_none());
    assert_eq!(meta_only["result"]["redacted_regions"], 1);

    srv.finish().await
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_crops_region_and_downscales_max_side() -> TestResult {
    use axp_browser_present::{DamageRect, crop_rgba};
    use serde_json::json;

    let srv = CaptureTestServer::start("crop").await?;
    let expected_masked = expected_masked_4x4()?;
    let (_, _, cropped_expected) = crop_rgba(
        4,
        4,
        &expected_masked,
        DamageRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        },
    )?;

    let cropped = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({
            "tab_id": srv.tab_id,
            "region": { "x": 0, "y": 0, "width": 2, "height": 2 }
        }),
    )
    .await?;
    assert_eq!(cropped["status"], "exited", "crop failed: {cropped}");
    assert_eq!(cropped["result"]["width"], 2);
    assert_eq!(cropped["result"]["height"], 2);
    assert_eq!(
        cropped["result"]["digest_hex"],
        axp_browser_net::sha256_hex(&cropped_expected)
    );

    let scaled = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({ "tab_id": srv.tab_id, "max_side": 2 }),
    )
    .await?;
    assert_eq!(scaled["status"], "exited", "downscale failed: {scaled}");
    assert_eq!(scaled["result"]["width"], 2);
    assert_eq!(scaled["result"]["height"], 2);

    srv.finish().await
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_target_ref_crops_element_and_rejects_forged_or_mutual_exclusion() -> TestResult {
    use serde_json::json;

    let srv = CaptureTestServer::start("ref").await?;
    let both = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({
            "tab_id": srv.tab_id,
            "target_ref": srv.target_ref,
            "region": { "x": 0, "y": 0, "width": 2, "height": 2 }
        }),
    )
    .await?;
    assert_eq!(both["status"], "failed");

    let by_ref = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({ "tab_id": srv.tab_id, "target_ref": srv.target_ref }),
    )
    .await?;
    assert_eq!(by_ref["status"], "exited", "target_ref failed: {by_ref}");
    assert_eq!(by_ref["result"]["width"], 2);
    assert_eq!(by_ref["result"]["height"], 2);
    let mut all_redacted = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        all_redacted.extend_from_slice(&[0x18, 0x18, 0x18, 0xFF]);
    }
    assert_eq!(
        by_ref["result"]["digest_hex"],
        axp_browser_net::sha256_hex(&all_redacted)
    );

    let forged = run_cap_job(
        &srv.socket_path,
        &srv.sid,
        &srv.token,
        "browser.capture",
        json!({ "tab_id": srv.tab_id, "target_ref": "deadbeef" }),
    )
    .await?;
    assert_eq!(forged["status"], "failed");

    srv.finish().await
}

struct DialogAdapter;

impl EngineAdapter for DialogAdapter {
    async fn open_url(
        &self,
        tab_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        Ok(axp_browser_host::NavigatedState {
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
        _frame_id: u64,
        url: &str,
    ) -> Result<axp_browser_host::NavigatedState, HostError> {
        self.open_url(tab_id, url).await
    }

    async fn watermark(
        &self,
        frame_id: u64,
    ) -> Result<axp_browser_host::WatermarkState, HostError> {
        Ok(axp_browser_host::WatermarkState {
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
    ) -> Result<axp_browser_host::SettledState, HostError> {
        Ok(axp_browser_host::SettledState {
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
        Ok(WireObservation::Patch(WireProjectionPatch {
            frame_id,
            origin_id: 1,
            document_epoch: 1,
            cursor: 1,
            mutation_seq: 1,
            is_snapshot: true,
            omitted_nodes: 0,
            nodes: vec![WireNodeEntry {
                slot_index: 2,
                slot_generation: 1,
                parent_slot: NO_PARENT,
                role: "button".to_owned(),
                label: "Go".to_owned(),
                value: None,
                bounds: [0.0, 0.0, 50.0, 20.0],
                enabled: None,
                focused: None,
                selected: None,
                expanded: None,
            }],
            removed_slots: Vec::new(),
            geometry_scroll_deltas: Vec::new(),
        }))
    }

    async fn find(
        &self,
        _frame_id: u64,
        _q: &str,
        _l: u32,
    ) -> Result<Vec<axp_browser_ipc::WireNodeRef>, HostError> {
        Ok(Vec::new())
    }

    async fn act(&self, _req: ActRequest) -> Result<axp_browser_host::ActionResult, HostError> {
        Ok(axp_browser_host::ActionResult {
            applied: true,
            mutation_seq: 2,
            detail: None,
            dialogs: vec![axp_browser_ipc::WireDialogEvent {
                kind: axp_browser_ipc::WireDialogKind::Alert,
                message: "untrusted alert".to_owned(),
                default_value: None,
                accepted: true,
            }],
        })
    }

    async fn push_control_generation(&self, g: u64) -> Result<u64, HostError> {
        Ok(g)
    }

    async fn capture(
        &self,
        _f: u64,
        _w: u32,
        _h: u32,
    ) -> Result<axp_browser_host::CaptureResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn send_input(
        &self,
        _f: u64,
        _e: axp_browser_ipc::WireInputEvent,
    ) -> Result<axp_browser_host::InputResult, HostError> {
        Err(HostError::FaultInjected("unused".to_owned()))
    }

    async fn query_devtools(
        &self,
        _f: u64,
    ) -> Result<axp_browser_proto::DevToolsSnapshot, HostError> {
        Ok(axp_browser_proto::DevToolsSnapshot::default())
    }

    async fn close(&self, _t: u64) -> Result<(), HostError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unit3_act_and_batch_support_new_ops_and_surface_dialogs() -> TestResult {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::json;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("axp-host-u3-{}-{nonce}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let sock = dir.join("axp.sock");
    let app_state = axp_browser_host::build_browser_app_state(std::sync::Arc::new(DialogAdapter))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sp = sock.clone();
    let task = tokio::spawn(async move {
        axp_browser_host::serve_browser_unix_with_shutdown(&sp, app_state, async {
            let _ = rx.await;
        })
        .await
    });
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let (sid, tok) = open_v1_session(&sock).await?;
    let open = run_cap_job(
        &sock,
        &sid,
        &tok,
        "browser.open",
        json!({ "url": "https://example.test/u3" }),
    )
    .await?;
    let tab_id = open["result"]["tab_id"].as_u64().ok_or("missing tab_id")?;
    let obs = run_cap_job(
        &sock,
        &sid,
        &tok,
        "browser.observe",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    let oref = obs["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing ref")?;

    let act = run_cap_job(
        &sock,
        &sid,
        &tok,
        "browser.act",
        json!({ "opaque_ref": oref, "action": "select_option", "value": "opt-1" }),
    )
    .await?;
    assert_eq!(act["status"], "exited", "act failed: {act}");
    assert_eq!(act["result"]["dialogs"][0]["kind"], "alert");
    assert_eq!(
        act["result"]["dialogs"][0]["content_trust"],
        "untrusted_web"
    );

    let bad_key = unix_rpc(
        &sock,
        "job.start",
        json!({
            "session_id": sid,
            "cap_token": tok,
            "kind": "capability",
            "name": "browser.act",
            "params": { "opaque_ref": oref, "action": "key_down", "key": "" },
        }),
    )
    .await?;
    assert_eq!(bad_key["error"]["code"], -32602);

    let batch = run_cap_job(
        &sock,
        &sid,
        &tok,
        "browser.batch",
        json!({
            "batch_op_id": "b-u3",
            "op_seq": 1,
            "control_gen": 0,
            "steps": [
                { "tab": tab_id, "ref": oref, "action": "hover" },
                { "tab": tab_id, "ref": oref, "action": "scroll", "dx": 0, "dy": 50 }
            ]
        }),
    )
    .await?;
    assert_eq!(batch["status"], "exited", "batch failed: {batch}");

    let _ = tx.send(());
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn unit5_mcp_edge_requires_bootstrap_token_fail_closed() {
    use std::sync::Arc;

    use axp_browser_host::{BrowserServerOptions, build_browser_app_state_with_options};

    let missing = build_browser_app_state_with_options(
        Arc::new(InProcessTestAdapter::new()),
        BrowserServerOptions {
            mcp_edge: true,
            mcp_bootstrap_token: None,
            ..BrowserServerOptions::default()
        },
    );
    assert!(missing.is_err(), "mcp_edge without token must fail closed");

    let blank = build_browser_app_state_with_options(
        Arc::new(InProcessTestAdapter::new()),
        BrowserServerOptions {
            mcp_edge: true,
            mcp_bootstrap_token: Some("   ".to_owned()),
            ..BrowserServerOptions::default()
        },
    );
    assert!(blank.is_err(), "mcp_edge with blank token must fail closed");

    let ok = build_browser_app_state_with_options(
        Arc::new(InProcessTestAdapter::new()),
        BrowserServerOptions {
            mcp_edge: true,
            mcp_bootstrap_token: Some("test-bootstrap-token-xyz".to_owned()),
            ..BrowserServerOptions::default()
        },
    );
    assert!(ok.is_ok(), "mcp_edge with valid token must succeed");
    assert!(
        !axp_browser_host::MCP_DEFAULT_BROWSER_CAPABILITIES.contains(&"browser.cookies"),
        "MCP default capabilities must omit browser.cookies"
    );
    assert!(
        !axp_browser_host::MCP_DEFAULT_BROWSER_CAPABILITIES.contains(&"browser.transfer"),
        "MCP default capabilities must omit browser.transfer"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unit5_transfer_stage_and_commit_supports_base64_and_rejects_invalid() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let binary: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xFF];
    let encoded = axp_browser_net::base64_encode(binary);

    let ok = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({
            "action": "stage_and_commit",
            "transfer_id": "dl-b64-1",
            "filename": "image.png",
            "data": encoded,
            "encoding": "base64"
        }),
    )
    .await?;
    assert_eq!(ok["status"], "exited", "b64 transfer failed: {ok}");
    assert_eq!(ok["result"]["bytes"], binary.len() as u64);
    assert_eq!(
        ok["result"]["sha256_hex"],
        axp_browser_net::sha256_hex(binary)
    );
    let path = ok["result"]["path"].as_str().ok_or("missing path")?;
    assert_eq!(std::fs::read(path)?, binary);

    let bad = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({
            "action": "stage_and_commit",
            "transfer_id": "dl-b64-bad",
            "filename": "bad.bin",
            "data": "not!valid!b64",
            "encoding": "base64"
        }),
    )
    .await?;
    assert_eq!(bad["status"], "failed");

    if let Some(root) = std::path::Path::new(path).parent().and_then(|p| p.parent()) {
        let _ = std::fs::remove_dir_all(root);
    }
    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn unit5_navigate_and_tabs_list() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://example.test/start" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let start_epoch = opened["result"]["document_epoch"]
        .as_u64()
        .ok_or("missing epoch")?;

    let listed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.tabs",
        json!({ "action": "list" }),
    )
    .await?;
    assert_eq!(listed["status"], "exited", "tabs list failed: {listed}");
    assert_eq!(listed["result"]["total_count"], 1);
    assert_eq!(listed["result"]["tabs"][0]["tab_id"], tab_id);
    assert_eq!(
        listed["result"]["tabs"][0]["url"],
        "https://example.test/start"
    );

    let nav = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.navigate",
        json!({ "tab_id": tab_id, "url": "https://other.test/next" }),
    )
    .await?;
    assert_eq!(nav["status"], "exited", "navigate failed: {nav}");
    assert_eq!(nav["result"]["url"], "https://other.test/next");
    assert_eq!(nav["result"]["viewport_rev"], 1);
    let new_epoch = nav["result"]["document_epoch"]
        .as_u64()
        .ok_or("missing new epoch")?;
    assert!(new_epoch > start_epoch);

    let blocked = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.navigate",
        json!({ "tab_id": tab_id, "url": "file:///etc/passwd" }),
    )
    .await?;
    assert_eq!(blocked["status"], "failed");

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn navigate_history_back_forward_reload_and_truncation() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let nav = |params| run_cap_job(&srv.socket_path, &sid, &token, "browser.navigate", params);

    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_a = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    // Mutual exclusion and empty-boundary errors.
    assert_eq!(
        nav(json!({ "tab_id": tab_a, "url": "https://b.test/", "history": "back" })).await?["status"],
        "failed"
    );
    assert_eq!(nav(json!({ "tab_id": tab_a })).await?["status"], "failed");
    assert_eq!(
        nav(json!({ "tab_id": tab_a, "history": "back" })).await?["status"],
        "failed"
    );

    // open(A) -> nav(B) -> nav(C) -> back(B) -> back(A) -> forward(B) -> reload(B) -> nav(D)
    let nav_b = nav(json!({ "tab_id": tab_a, "url": "https://b.test/" })).await?;
    assert_eq!(nav_b["result"]["history_index"], 1);
    assert_eq!(nav_b["result"]["history_len"], 2);
    assert_eq!(nav_b["result"]["can_go_back"], true);
    assert_eq!(nav_b["result"]["can_go_forward"], false);

    let nav_c = nav(json!({ "tab_id": tab_a, "url": "https://c.test/" })).await?;
    assert_eq!(nav_c["result"]["history_index"], 2);
    assert_eq!(nav_c["result"]["history_len"], 3);
    assert_eq!(
        nav(json!({ "tab_id": tab_a, "history": "forward" })).await?["status"],
        "failed"
    );

    let back_b = nav(json!({ "tab_id": tab_a, "history": "back" })).await?;
    assert_eq!(back_b["result"]["url"], "https://b.test/");
    assert_eq!(back_b["result"]["history_index"], 1);
    assert_eq!(back_b["result"]["can_go_forward"], true);

    let back_a = nav(json!({ "tab_id": tab_a, "history": "back" })).await?;
    assert_eq!(back_a["result"]["url"], "https://a.test/");
    assert_eq!(back_a["result"]["history_index"], 0);
    assert_eq!(back_a["result"]["can_go_back"], false);

    let fwd_b = nav(json!({ "tab_id": tab_a, "history": "forward" })).await?;
    assert_eq!(fwd_b["result"]["url"], "https://b.test/");
    assert_eq!(fwd_b["result"]["history_index"], 1);

    let reload_b = nav(json!({ "tab_id": tab_a, "history": "reload" })).await?;
    assert_eq!(reload_b["result"]["url"], "https://b.test/");
    assert_eq!(reload_b["result"]["history_index"], 1);
    assert_eq!(reload_b["result"]["history_len"], 3);

    let nav_d = nav(json!({ "tab_id": tab_a, "url": "https://d.test/" })).await?;
    assert_eq!(nav_d["result"]["url"], "https://d.test/");
    assert_eq!(nav_d["result"]["history_index"], 2);
    assert_eq!(nav_d["result"]["history_len"], 3);
    assert_eq!(nav_d["result"]["can_go_forward"], false);

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn tabs_list_new_switch_and_close_active_tab() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let tabs = |params| run_cap_job(&srv.socket_path, &sid, &token, "browser.tabs", params);

    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(opened["status"], "exited", "open failed: {opened}");
    let tab_a = opened["result"]["tab_id"].as_u64().ok_or("missing tab_a")?;

    let new_blank = tabs(json!({ "action": "new" })).await?;
    assert_eq!(
        new_blank["status"], "exited",
        "tabs new failed: {new_blank}"
    );
    assert_eq!(new_blank["result"]["url"], "about:blank");
    let tab_b = new_blank["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_b")?;

    let new_explicit = tabs(json!({ "action": "new", "url": "https://new.test/" })).await?;
    assert_eq!(new_explicit["status"], "exited");
    assert_eq!(new_explicit["result"]["url"], "https://new.test/");
    let tab_c = new_explicit["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_c")?;

    let listed = tabs(json!({ "action": "list" })).await?;
    assert_eq!(listed["result"]["total_count"], 3);
    assert_eq!(listed["result"]["active_tab_id"], tab_c);

    let switched = tabs(json!({ "action": "switch", "tab_id": tab_b })).await?;
    assert_eq!(switched["status"], "exited", "switch failed: {switched}");
    assert_eq!(switched["result"]["active_tab_id"], tab_b);
    assert_eq!(switched["result"]["tab"]["tab_id"], tab_b);

    let closed = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.close",
        json!({ "tab_id": tab_b }),
    )
    .await?;
    assert_eq!(closed["status"], "exited");
    let listed_after = tabs(json!({ "action": "list" })).await?;
    assert_eq!(listed_after["result"]["total_count"], 2);
    assert_eq!(listed_after["result"]["active_tab_id"], tab_a);

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn act_input_opts_set_date_and_observe_challenge_detected() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://form.test/" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;

    let obs = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    assert_eq!(obs["status"], "exited", "observe failed: {obs}");
    assert_eq!(obs["result"]["challenge_detected"], false);
    assert!(obs["result"].get("challenge_kind").is_none());

    let opaque_ref = obs["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?;

    let input_res = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": opaque_ref,
            "action": "input_text",
            "text": "new value",
            "clear_first": true,
            "submit_enter": true
        }),
    )
    .await?;
    assert_eq!(
        input_res["status"], "exited",
        "input_text failed: {input_res}"
    );

    let date_res = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": opaque_ref,
            "action": "set_date",
            "value": "2026-12-21"
        }),
    )
    .await?;
    assert_eq!(date_res["status"], "exited", "set_date failed: {date_res}");

    let bad_bool = unix_rpc(
        &srv.socket_path,
        "job.start",
        json!({
            "session_id": sid,
            "cap_token": token,
            "kind": "capability",
            "name": "browser.act",
            "params": {
                "opaque_ref": opaque_ref,
                "action": "input_text",
                "text": "x",
                "clear_first": "yes"
            }
        }),
    )
    .await?;
    assert_eq!(bad_bool["error"]["code"], -32602);

    shutdown_test_unix_server(srv).await
}

async fn set_test_cookie(
    socket_path: &std::path::Path,
    sid: &str,
    token: &str,
    name: &str,
    value: &str,
    http_only: bool,
    same_site: &str,
) -> TestResult {
    let res = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.cookies",
        serde_json::json!({
            "action": "set",
            "url": "https://a.test/login",
            "name": name,
            "value": value,
            "secure": true,
            "http_only": http_only,
            "same_site": same_site
        }),
    )
    .await?;
    assert_eq!(res["status"], "exited", "set cookie {name} failed: {res}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_set_get_and_clear_origin_scoped() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    set_test_cookie(
        &srv.socket_path,
        &sid,
        &token,
        "session",
        "alpha-123",
        true,
        "strict",
    )
    .await?;
    set_test_cookie(
        &srv.socket_path,
        &sid,
        &token,
        "theme",
        "dark",
        false,
        "lax",
    )
    .await?;

    let get_a = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.cookies",
        json!({ "action": "get", "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(get_a["status"], "exited");
    let cookies_a = get_a["result"]["cookies"]
        .as_array()
        .ok_or("missing cookies array")?;
    assert_eq!(cookies_a.len(), 2);
    let session_cookie = cookies_a
        .iter()
        .find(|c| c["name"] == "session")
        .ok_or("missing session cookie")?;
    assert_eq!(session_cookie["value"], "[REDACTED]");
    assert_eq!(session_cookie["redacted"], true);
    assert_eq!(session_cookie["same_site"], "strict");
    let theme_cookie = cookies_a
        .iter()
        .find(|c| c["name"] == "theme")
        .ok_or("missing theme cookie")?;
    assert_eq!(theme_cookie["value"], "dark");
    assert_eq!(theme_cookie["redacted"], false);

    let get_b = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.cookies",
        json!({ "action": "get", "url": "https://b.test/" }),
    )
    .await?;
    assert_eq!(get_b["status"], "exited");
    assert_eq!(
        get_b["result"]["cookies"]
            .as_array()
            .ok_or("missing cookies array")?
            .len(),
        0
    );

    let cleared = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.cookies",
        json!({ "action": "clear", "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(cleared["status"], "exited");
    assert_eq!(cleared["result"]["removed"], 2);

    let get_after = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.cookies",
        json!({ "action": "get", "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(
        get_after["result"]["cookies"]
            .as_array()
            .ok_or("missing cookies array")?
            .len(),
        0
    );

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn cookies_rejects_missing_grant_and_invalid_scheme() -> TestResult {
    use axp_browser_host::BrowserServerOptions;
    use serde_json::json;

    let (srv, _state) = spawn_test_unix_server_with_options(BrowserServerOptions {
        enforce_agent_grants: true,
        ..BrowserServerOptions::default()
    })
    .await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let denied = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.cookies",
        json!({ "action": "get", "url": "https://a.test/" }),
    )
    .await?;
    assert_eq!(
        denied["status"], "failed",
        "expected grant denial: {denied}"
    );
    shutdown_test_unix_server(srv).await?;

    let srv2 = spawn_test_unix_server().await?;
    let (sid2, token2) = open_v1_session(&srv2.socket_path).await?;
    for bad_url in ["file:///etc/passwd", "javascript:alert(1)"] {
        let res = run_cap_job(
            &srv2.socket_path,
            &sid2,
            &token2,
            "browser.cookies",
            json!({ "action": "get", "url": bad_url }),
        )
        .await?;
        assert_eq!(
            res["status"], "failed",
            "expected reject for {bad_url}: {res}"
        );
    }
    shutdown_test_unix_server(srv2).await
}

#[tokio::test(flavor = "multi_thread")]
async fn host_drag_and_drop_same_frame_and_cross_origin_rejection() -> TestResult {
    use serde_json::json;

    let srv = spawn_test_unix_server().await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;

    let tab_a = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://a.test/dnd" }),
    )
    .await?;
    let tab_a_id = tab_a["result"]["tab_id"].as_u64().ok_or("missing tab_a")?;
    let obs_a = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_a_id }),
    )
    .await?;
    let ref_a1 = obs_a["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing ref_a1")?
        .to_owned();

    let tab_b = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://b.test/dnd" }),
    )
    .await?;
    let tab_b_id = tab_b["result"]["tab_id"].as_u64().ok_or("missing tab_b")?;
    let obs_b = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_b_id }),
    )
    .await?;
    let ref_b1 = obs_b["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing ref_b1")?
        .to_owned();

    let cross = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_a1,
            "target_opaque_ref": ref_b1,
            "action": "drag_and_drop"
        }),
    )
    .await?;
    assert_eq!(
        cross["status"], "failed",
        "cross-origin/cross-tab drag_and_drop must fail: {cross}"
    );

    let same = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_a1,
            "target_opaque_ref": ref_a1,
            "action": "drag_and_drop"
        }),
    )
    .await?;
    assert_eq!(
        same["status"], "exited",
        "same-frame drag_and_drop failed: {same}"
    );
    assert_eq!(same["result"]["applied"], true);

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn fill_secret_injects_value_and_redacts_response_and_receipt() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::{BrowserServerOptions, CredentialVault};
    use serde_json::json;
    use zeroize::Zeroizing;

    let (srv, state) = spawn_test_unix_server_with_options(BrowserServerOptions::default()).await?;
    let vault = Arc::new(CredentialVault::in_memory(Zeroizing::new([0x42u8; 32]))?);
    let secret_pw = "super-secret-password-98765!";
    vault.put(
        state.default_profile_id(),
        "https://login.test",
        "entry-1",
        "alice",
        secret_pw,
    )?;
    state.subsystems().set_vault(Some(vault))?;

    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://login.test/signin" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let obs = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    let elem_ref = obs["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();

    let filled = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": elem_ref,
            "action": "fill_secret",
            "vault_entry_id": "entry-1",
            "op_id": "op-secret-1",
            "op_seq": 1
        }),
    )
    .await?;
    assert_eq!(filled["status"], "exited", "fill_secret failed: {filled}");
    assert_eq!(filled["result"]["applied"], true);
    assert_eq!(filled["result"]["detail"], "secret filled");
    assert_eq!(filled["result"]["receipt"]["reason"], "secret filled");

    let serialized = filled.to_string();
    assert!(
        !serialized.contains(secret_pw),
        "plaintext secret leaked in response: {serialized}"
    );
    let stored = state
        .receipts()
        .get("op-secret-1")?
        .ok_or("missing stored receipt")?;
    assert_eq!(stored.reason.as_deref(), Some("secret filled"));

    shutdown_test_unix_server(srv).await
}

async fn open_and_observe_first_ref(
    socket_path: &std::path::Path,
    sid: &str,
    token: &str,
    url: &str,
) -> TestResult<String> {
    use serde_json::json;

    let opened = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.open",
        json!({ "url": url }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let obs = run_cap_job(
        socket_path,
        sid,
        token,
        "browser.observe",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    obs["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "missing opaque_ref".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn fill_secret_fails_closed_on_locked_vault_and_missing_entry() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::{BrowserServerOptions, CredentialVault};
    use serde_json::json;
    use zeroize::Zeroizing;

    let (srv, state) = spawn_test_unix_server_with_options(BrowserServerOptions::default()).await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let ref_https =
        open_and_observe_first_ref(&srv.socket_path, &sid, &token, "https://login.test/signin")
            .await?;

    let locked = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_https,
            "action": "fill_secret",
            "vault_entry_id": "entry-1"
        }),
    )
    .await?;
    assert_eq!(
        locked["status"], "failed",
        "locked vault must fail: {locked}"
    );

    let vault = Arc::new(CredentialVault::in_memory(Zeroizing::new([0x55u8; 32]))?);
    vault.put(
        state.default_profile_id(),
        "https://login.test",
        "entry-1",
        "alice",
        "pw",
    )?;
    state.subsystems().set_vault(Some(vault))?;

    let missing = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_https,
            "action": "fill_secret",
            "vault_entry_id": "no-such-entry"
        }),
    )
    .await?;
    assert_eq!(
        missing["status"], "failed",
        "missing entry must fail: {missing}"
    );

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn fill_secret_fails_closed_on_http_and_origin_mismatch() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::{BrowserServerOptions, CredentialVault};
    use serde_json::json;
    use zeroize::Zeroizing;

    let (srv, state) = spawn_test_unix_server_with_options(BrowserServerOptions::default()).await?;
    let vault = Arc::new(CredentialVault::in_memory(Zeroizing::new([0x55u8; 32]))?);
    vault.put(
        state.default_profile_id(),
        "https://login.test",
        "entry-1",
        "alice",
        "pw",
    )?;
    state.subsystems().set_vault(Some(vault))?;

    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let ref_sub = open_and_observe_first_ref(
        &srv.socket_path,
        &sid,
        &token,
        "https://sub.login.test/signin",
    )
    .await?;
    let mismatch = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_sub,
            "action": "fill_secret",
            "vault_entry_id": "entry-1"
        }),
    )
    .await?;
    assert_eq!(
        mismatch["status"], "failed",
        "subdomain mismatch must fail: {mismatch}"
    );

    let ref_http =
        open_and_observe_first_ref(&srv.socket_path, &sid, &token, "http://login.test/signin")
            .await?;
    let http_res = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": ref_http,
            "action": "fill_secret",
            "vault_entry_id": "entry-1"
        }),
    )
    .await?;
    assert_eq!(
        http_res["status"], "failed",
        "http origin must fail: {http_res}"
    );

    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn act_upload_file_consumes_approved_upload_fd_once_and_rejects_missing() -> TestResult {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    use axp_browser_host::BrowserServerOptions;
    use serde_json::json;

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let root = std::env::temp_dir().join(format!("axp-act-upload-{}-{nonce}", std::process::id()));
    let uploads = root.join("uploads");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&uploads)?;
    std::fs::write(uploads.join("note.txt"), b"approved-content")?;

    let (srv, _state) = spawn_test_unix_server_with_options(BrowserServerOptions {
        transfer_root: Some(root.clone()),
        ..BrowserServerOptions::default()
    })
    .await?;
    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let elem_ref =
        open_and_observe_first_ref(&srv.socket_path, &sid, &token, "https://upload.test/").await?;

    let staged = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.transfer",
        json!({ "action": "check_upload", "rel_path": "note.txt" }),
    )
    .await?;
    assert_eq!(staged["status"], "exited", "check_upload failed: {staged}");
    let transfer_id = staged["result"]["transfer_id"]
        .as_str()
        .ok_or("missing transfer_id")?
        .to_owned();

    let first = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": elem_ref,
            "action": "upload_file",
            "transfer_id": transfer_id
        }),
    )
    .await?;
    assert_eq!(first["status"], "exited", "upload_file failed: {first}");
    assert_eq!(first["result"]["applied"], true);

    // Second consume of the same transfer_id must fail closed.
    let replay = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.act",
        json!({
            "opaque_ref": elem_ref,
            "action": "upload_file",
            "transfer_id": transfer_id
        }),
    )
    .await?;
    assert_eq!(
        replay["status"], "failed",
        "reused transfer_id must fail: {replay}"
    );

    let _ = std::fs::remove_dir_all(&root);
    shutdown_test_unix_server(srv).await
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_invalidates_cache_supports_drag_and_redacts_fill_secret() -> TestResult {
    use std::sync::Arc;

    use axp_browser_host::{BrowserServerOptions, CredentialVault};
    use serde_json::json;
    use zeroize::Zeroizing;

    let (srv, state) = spawn_test_unix_server_with_options(BrowserServerOptions::default()).await?;
    let vault = Arc::new(CredentialVault::in_memory(Zeroizing::new([0x77u8; 32]))?);
    let secret_pw = "batch-super-secret-42!";
    vault.put(
        state.default_profile_id(),
        "https://batch.test",
        "entry-batch",
        "alice",
        secret_pw,
    )?;
    state.subsystems().set_vault(Some(vault))?;

    let (sid, token) = open_v1_session(&srv.socket_path).await?;
    let opened = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.open",
        json!({ "url": "https://batch.test/form" }),
    )
    .await?;
    let tab_id = opened["result"]["tab_id"]
        .as_u64()
        .ok_or("missing tab_id")?;
    let frame_id = opened["result"]["frame_id"]
        .as_u64()
        .ok_or("missing frame_id")?;
    let obs = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.observe",
        json!({ "tab_id": tab_id }),
    )
    .await?;
    let elem_ref = obs["result"]["nodes"][0]["opaque_ref"]
        .as_str()
        .ok_or("missing opaque_ref")?
        .to_owned();
    let batch = run_cap_job(
        &srv.socket_path,
        &sid,
        &token,
        "browser.batch",
        json!({
            "batch_op_id": "batch-hardening-1",
            "op_seq": 1,
            "control_gen": 0,
            "steps": [
                {
                    "tab": tab_id,
                    "ref": elem_ref,
                    "action": "fill_secret",
                    "vault_entry_id": "entry-batch"
                },
                {
                    "tab": tab_id,
                    "ref": elem_ref,
                    "action": "drag_and_drop",
                    "target_opaque_ref": elem_ref
                }
            ]
        }),
    )
    .await?;
    assert_eq!(batch["status"], "exited", "batch failed: {batch}");
    assert_eq!(batch["result"]["stopped_early"], false);
    assert_eq!(batch["result"]["steps"][0]["reason"], "secret filled");
    assert!(!batch.to_string().contains(secret_pw));
    {
        let cache = state
            .observation_cache()
            .lock()
            .map_err(|_| "cache lock poisoned")?;
        assert!(
            cache.lookup(frame_id).is_none(),
            "browser.batch must invalidate observation cache for touched frames"
        );
    }

    shutdown_test_unix_server(srv).await
}
