//! Consolidated integration tests for `axp-browser-ipc`.

use axp_browser_ipc::{
    FrameHeader, FramedTransport, Handshake, HostToRenderer, IpcError, MAX_FRAME_BYTES,
    MAX_NODES_PER_PATCH, MAX_SUBRESOURCE_CHUNK_BYTES, MAX_SUBRESOURCE_CREDITS, MAX_TREE_DEPTH,
    MessageTag, NO_PARENT_SLOT, RendererToHost, WireActionOp, WireNodeEntry, WireObservation,
    WireProjectionPatch, WireRequest, WireResponse, decode_checked_patch, encode_checked_patch,
};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

#[test]
fn handshake_and_frame_header_round_trip() -> Result<(), IpcError> {
    let handshake = Handshake::new("0.1.0", "renderer");
    let payload = handshake.encode()?;
    let header = FrameHeader::new(payload.len(), MessageTag::Handshake, 0)?;
    let decoded_header = FrameHeader::decode(header.encode(), 0)?;
    assert_eq!(decoded_header.tag, MessageTag::Handshake);
    assert_eq!(decoded_header.payload_len as usize, payload.len());

    let decoded_handshake = Handshake::decode_checked(&payload)?;
    decoded_handshake.check_against("0.1.0", "renderer")?;
    Ok(())
}

#[tokio::test]
async fn socketpair_handshake_and_request_response_round_trip() -> Result<(), IpcError> {
    let (mut host, mut renderer) = FramedTransport::pair()?;
    let renderer_task = tokio::spawn(async move {
        renderer.handshake_renderer("build-1").await?;
        let req = renderer.recv_request().await?;
        assert_eq!(req.request_id, 42);
        let resp = WireResponse {
            request_id: req.request_id,
            reply: RendererToHost::ActionOutcome {
                applied: true,
                mutation_seq: 7,
                detail: None,
                dialogs: Vec::new(),
            },
        };
        renderer.send_response(&resp).await?;
        Ok::<(), IpcError>(())
    });

    host.handshake_host("build-1").await?;
    let req = WireRequest {
        request_id: 42,
        command: HostToRenderer::Act {
            frame_id: 1,
            origin_id: 10,
            document_epoch: 2,
            control_generation: 3,
            slot_index: 5,
            slot_generation: 1,
            op: WireActionOp::InputText {
                text: "hello".to_string(),
            },
        },
    };
    host.send_request(&req).await?;
    let resp = host.recv_response().await?;
    assert_eq!(
        resp,
        WireResponse {
            request_id: 42,
            reply: RendererToHost::ActionOutcome {
                applied: true,
                mutation_seq: 7,
                detail: None,
                dialogs: Vec::new(),
            },
        }
    );
    renderer_task
        .await
        .map_err(|e| IpcError::Io(e.to_string()))??;
    Ok(())
}

#[test]
fn oversized_and_too_deep_patches_rejected() {
    let too_many_nodes: Vec<WireNodeEntry> = (0..=MAX_NODES_PER_PATCH)
        .map(|i| WireNodeEntry {
            slot_index: i as u32,
            slot_generation: 1,
            parent_slot: NO_PARENT_SLOT,
            role: "generic".to_string(),
            label: String::new(),
            value: None,
            bounds: [0.0, 0.0, 1.0, 1.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        })
        .collect();
    let patch = WireProjectionPatch {
        frame_id: 1,
        origin_id: 1,
        document_epoch: 1,
        cursor: 1,
        mutation_seq: 1,
        is_snapshot: true,
        omitted_nodes: 0,
        nodes: too_many_nodes,
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    };
    assert!(matches!(
        encode_checked_patch(&patch),
        Err(IpcError::PatchTooLarge { .. })
    ));

    let too_deep_nodes: Vec<WireNodeEntry> = (0..=MAX_TREE_DEPTH)
        .map(|i| WireNodeEntry {
            slot_index: i as u32,
            slot_generation: 1,
            parent_slot: if i == 0 {
                NO_PARENT_SLOT
            } else {
                (i - 1) as u32
            },
            role: "group".to_string(),
            label: String::new(),
            value: None,
            bounds: [0.0, 0.0, 1.0, 1.0],
            enabled: None,
            focused: None,
            selected: None,
            expanded: None,
        })
        .collect();
    let deep_patch = WireProjectionPatch {
        frame_id: 1,
        origin_id: 1,
        document_epoch: 1,
        cursor: 1,
        mutation_seq: 1,
        is_snapshot: true,
        omitted_nodes: 0,
        nodes: too_deep_nodes,
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    };
    assert!(matches!(
        encode_checked_patch(&deep_patch),
        Err(IpcError::TreeTooDeep { .. })
    ));

    let valid_patch = WireProjectionPatch {
        frame_id: 1,
        origin_id: 1,
        document_epoch: 1,
        cursor: 1,
        mutation_seq: 1,
        is_snapshot: true,
        omitted_nodes: 0,
        nodes: vec![WireNodeEntry {
            slot_index: 0,
            slot_generation: 1,
            parent_slot: NO_PARENT_SLOT,
            role: "document".to_string(),
            label: "Home".to_string(),
            value: None,
            bounds: [0.0, 0.0, 800.0, 600.0],
            enabled: Some(true),
            focused: None,
            selected: None,
            expanded: None,
        }],
        removed_slots: Vec::new(),
        geometry_scroll_deltas: Vec::new(),
    };
    let encoded = encode_checked_patch(&valid_patch).expect("valid patch encodes");
    let decoded = decode_checked_patch(&encoded).expect("valid patch decodes");
    assert_eq!(decoded, valid_patch);

    let obs_resp = WireResponse {
        request_id: 9,
        reply: RendererToHost::Observation(WireObservation::Patch(valid_patch)),
    };
    let encoded_resp = obs_resp.encode_checked().expect("response encodes");
    let decoded_resp = WireResponse::decode_checked(&encoded_resp).expect("response decodes");
    assert_eq!(decoded_resp, obs_resp);
}

#[tokio::test]
async fn recv_frame_rejects_oversized_header_before_allocation() {
    let (host_stream, mut raw_peer) = UnixStream::pair().expect("socketpair");
    let mut host = FramedTransport::new(host_stream);

    let mut bad_header = [0u8; 8];
    let bad_len = (MAX_FRAME_BYTES + 1) as u32;
    bad_header[0..4].copy_from_slice(&bad_len.to_le_bytes());
    bad_header[4..8].copy_from_slice(&(MessageTag::RendererReply as u32).to_le_bytes());
    raw_peer.write_all(&bad_header).await.expect("write header");

    let err = host.recv_frame().await.expect_err("must reject oversized");
    assert!(matches!(err, IpcError::FrameTooLarge { .. }));
}

#[cfg(unix)]
#[tokio::test]
async fn scm_rights_round_trip_and_peer_uid() -> Result<(), IpcError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    use axp_browser_ipc::{MAX_FDS_PER_MSG, peer_uid, recv_with_fds, send_with_fds};

    let (sender, receiver) = UnixStream::pair().map_err(|e| IpcError::Io(e.to_string()))?;
    assert_eq!(peer_uid(&sender)?, peer_uid(&receiver)?);

    let mut file = tokio::task::spawn_blocking(|| {
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("axp-ipc-scm-rights-{pid}.tmp"));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create temp file");
        let _ = std::fs::remove_file(&path);
        f.write_all(b"scm-rights-payload-bytes").expect("write");
        f.seek(SeekFrom::Start(0)).expect("seek");
        f
    })
    .await
    .map_err(|e| IpcError::Io(e.to_string()))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| IpcError::Io(e.to_string()))?;

    let payload = b"frame-meta";
    let sent = send_with_fds(&sender, payload, &[file.as_raw_fd()]).await?;
    assert_eq!(sent, payload.len());

    let mut buf = [0u8; 64];
    let (n, mut fds) = recv_with_fds(&receiver, &mut buf).await?;
    assert_eq!(&buf[..n], payload);
    assert_eq!(fds.len(), 1);

    let received_fd = fds.pop().expect("one fd");
    let mut received_file = std::fs::File::from(received_fd);
    let mut contents = Vec::new();
    received_file
        .read_to_end(&mut contents)
        .map_err(|e| IpcError::Io(e.to_string()))?;
    assert_eq!(contents, b"scm-rights-payload-bytes");

    let excess = [file.as_raw_fd(); MAX_FDS_PER_MSG + 1];
    let err = send_with_fds(&sender, b"x", &excess)
        .await
        .expect_err("must reject excess fds");
    assert!(matches!(err, IpcError::TooManyFds { .. }));
    Ok(())
}

#[cfg(unix)]
#[test]
fn inheritable_socketpair_and_adopt_inherited_stream_validation() -> std::io::Result<()> {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, IntoRawFd};

    use axp_browser_ipc::{adopt_inherited_stream, inheritable_socketpair};

    // Reject standard descriptors and negative values.
    for bad_fd in [-1, 0, 1, 2] {
        let err = adopt_inherited_stream(bad_fd).expect_err("must reject standard/negative fd");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    // Reject a non-socket descriptor (regular file/pipe).
    let (read_end, _write_end) = std::io::pipe()?;
    let err = adopt_inherited_stream(read_end.as_raw_fd()).expect_err("must reject pipe fd");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    // Round-trip a valid inheritable socketpair through adopt_inherited_stream.
    let (mut parent, child_fd) = inheritable_socketpair()?;
    let raw_child = child_fd.into_raw_fd();
    let mut child = adopt_inherited_stream(raw_child)?;
    parent.write_all(b"ping")?;
    let mut buf = [0u8; 4];
    child.read_exact(&mut buf)?;
    assert_eq!(&buf, b"ping");

    // configure_child_ipc_fd always appends `--ipc-fd 3`.
    let (_parent2, child_fd2) = inheritable_socketpair()?;
    let mut cmd = std::process::Command::new("axp-browser");
    axp_browser_ipc::configure_child_ipc_fd(&mut cmd, &child_fd2);
    let args: Vec<String> = cmd
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, vec!["--ipc-fd", "3"]);
    Ok(())
}

#[test]
fn subresource_streaming_messages_round_trip_and_respect_frame_cap() -> Result<(), IpcError> {
    assert_eq!(MAX_SUBRESOURCE_CHUNK_BYTES, 1024 * 1024);
    assert_eq!(MAX_SUBRESOURCE_CREDITS, 4);

    let fetch_req = WireResponse {
        request_id: 100,
        reply: RendererToHost::SubresourceFetchRequest {
            stream_id: 7,
            frame_id: 3,
            control_generation: 2,
            url: "https://example.test/app.js".to_owned(),
            method: "GET".to_owned(),
            headers: vec![("accept".to_owned(), "*/*".to_owned())],
            max_body_bytes: MAX_SUBRESOURCE_CHUNK_BYTES as u32,
        },
    };
    let encoded = fetch_req.encode_checked()?;
    assert_eq!(WireResponse::decode_checked(&encoded)?, fetch_req);

    let cancel_req = WireResponse {
        request_id: 101,
        reply: RendererToHost::SubresourceCancel { stream_id: 7 },
    };
    let encoded = cancel_req.encode_checked()?;
    assert_eq!(WireResponse::decode_checked(&encoded)?, cancel_req);

    let headers_cmd = WireRequest {
        request_id: 102,
        command: HostToRenderer::SubresourceHeaders {
            stream_id: 7,
            status: 200,
            headers: vec![("content-type".to_owned(), "text/javascript".to_owned())],
            total_len: Some(MAX_SUBRESOURCE_CHUNK_BYTES as u64),
        },
    };
    let encoded = headers_cmd.encode_checked()?;
    assert_eq!(WireRequest::decode_checked(&encoded)?, headers_cmd);

    let chunk_cmd = WireRequest {
        request_id: 103,
        command: HostToRenderer::SubresourceChunk {
            stream_id: 7,
            seq: 0,
            bytes: vec![0xAB; MAX_SUBRESOURCE_CHUNK_BYTES],
            eof: true,
        },
    };
    let encoded = chunk_cmd.encode_checked()?;
    assert!(encoded.len() <= MAX_FRAME_BYTES);
    assert_eq!(WireRequest::decode_checked(&encoded)?, chunk_cmd);

    let oversized_chunk = WireRequest {
        request_id: 104,
        command: HostToRenderer::SubresourceChunk {
            stream_id: 7,
            seq: 1,
            bytes: vec![0u8; MAX_SUBRESOURCE_CHUNK_BYTES + 1],
            eof: false,
        },
    };
    assert!(matches!(
        oversized_chunk.encode_checked(),
        Err(IpcError::FrameTooLarge {
            limit: MAX_SUBRESOURCE_CHUNK_BYTES,
            ..
        })
    ));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shared_font_slab_seals_transfers_over_scm_rights_and_maps_read_only()
-> Result<(), IpcError> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use axp_browser_ipc::{SharedFontSlab, SharedFontSlabBuilder, recv_with_fds, send_with_fds};

    let font_a = b"FAKE-TTF-INTER-REGULAR-BYTES-0123456789";
    let font_b = b"FAKE-TTF-MONO-BOLD-ITALIC-BYTES-ABCDEF";

    let mut builder = SharedFontSlabBuilder::new();
    builder
        .add_font("Inter", 400, false, font_a)
        .map_err(|e| IpcError::Io(e.to_string()))?;
    builder
        .add_font("JetBrains Mono", 700, true, font_b)
        .map_err(|e| IpcError::Io(e.to_string()))?;
    let sealed_fd = builder
        .seal_to_memfd()
        .map_err(|e| IpcError::Io(e.to_string()))?;

    let (sender, receiver) = UnixStream::pair().map_err(|e| IpcError::Io(e.to_string()))?;
    let sent = send_with_fds(&sender, b"slab", &[sealed_fd.as_raw_fd()]).await?;
    assert_eq!(sent, 4);

    let mut buf = [0u8; 16];
    let (n, mut fds) = recv_with_fds(&receiver, &mut buf).await?;
    assert_eq!(&buf[..n], b"slab");
    assert_eq!(fds.len(), 1);
    let recv_fd = fds
        .pop()
        .ok_or_else(|| IpcError::Io("missing transferred slab fd".to_owned()))?;

    let slab = SharedFontSlab::from_fd(recv_fd).map_err(|e| IpcError::Io(e.to_string()))?;
    assert_eq!(slab.entries().len(), 2);
    assert!(slab.len_bytes() > font_a.len() + font_b.len());
    assert_eq!(slab.font_bytes(0), Some(font_a.as_slice()));
    assert_eq!(slab.font_bytes(1), Some(font_b.as_slice()));
    assert_eq!(slab.font_bytes(2), None);
    assert_eq!(slab.find_font("Inter", 400, false), Some(font_a.as_slice()));
    assert_eq!(slab.find_font("inter", 400, false), Some(font_a.as_slice()));
    assert_eq!(
        slab.find_font("JetBrains Mono", 700, true),
        Some(font_b.as_slice())
    );
    assert_eq!(slab.find_font("Inter", 700, false), None);

    // An unsealed memfd must be rejected.
    #[allow(unsafe_code)]
    let unsealed_fd: OwnedFd = {
        // SAFETY: static NUL-terminated literal.
        let raw = unsafe {
            libc::memfd_create(
                c"axp-unsealed-test".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        assert!(raw >= 0);
        // SAFETY: `raw` is a fresh fd returned by `memfd_create`.
        unsafe { OwnedFd::from_raw_fd(raw) }
    };
    let mut unsealed_file = std::fs::File::from(unsealed_fd);
    unsealed_file
        .write_all(b"AXPFONT1\x01\x00\x00\x00not-sealed")
        .map_err(|e| IpcError::Io(e.to_string()))?;
    let unsealed_fd: OwnedFd = unsealed_file.into();
    let err = SharedFontSlab::from_fd(unsealed_fd)
        .err()
        .ok_or_else(|| IpcError::Io("expected unsealed memfd rejection".to_owned()))?;
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn unit3_action_ops_and_dialog_events_round_trip() -> Result<(), IpcError> {
    use axp_browser_ipc::{
        WireDialogEvent, WireDialogKind, decode_checked_request, decode_checked_response,
        encode_checked_request, encode_checked_response,
    };

    let ops = [
        WireActionOp::Hover,
        WireActionOp::DoubleClick,
        WireActionOp::RightClick,
        WireActionOp::SelectOption {
            value: "opt-2".to_owned(),
        },
        WireActionOp::KeyDown {
            key: "Enter".to_owned(),
        },
        WireActionOp::DragAndDrop {
            target_slot_index: 9,
            target_slot_generation: 2,
        },
        WireActionOp::UploadFile {
            filename: "report.txt".to_owned(),
            bytes: b"hello upload".to_vec(),
        },
        WireActionOp::Scroll {
            dx: 10.0,
            dy: -25.5,
        },
    ];
    for (i, op) in ops.into_iter().enumerate() {
        let req = WireRequest {
            request_id: i as u64 + 100,
            command: HostToRenderer::Act {
                frame_id: 1,
                origin_id: 2,
                document_epoch: 3,
                control_generation: 4,
                slot_index: 5,
                slot_generation: 6,
                op,
            },
        };
        let encoded = encode_checked_request(&req)?;
        let decoded = decode_checked_request(&encoded)?;
        assert_eq!(decoded, req);
    }

    let resp = WireResponse {
        request_id: 200,
        reply: RendererToHost::ActionOutcome {
            applied: true,
            mutation_seq: 9,
            detail: None,
            dialogs: vec![
                WireDialogEvent {
                    kind: WireDialogKind::Alert,
                    message: "hi".to_owned(),
                    default_value: None,
                    accepted: true,
                },
                WireDialogEvent {
                    kind: WireDialogKind::Prompt,
                    message: "name?".to_owned(),
                    default_value: Some("anon".to_owned()),
                    accepted: false,
                },
            ],
        },
    };
    let enc_resp = encode_checked_response(&resp)?;
    let dec_resp = decode_checked_response(&enc_resp)?;
    assert_eq!(dec_resp, resp);
    Ok(())
}

#[test]
fn action_op_input_text_opts_and_set_date_round_trip() -> Result<(), IpcError> {
    use axp_browser_ipc::{decode_checked_request, encode_checked_request};

    for op in [
        WireActionOp::InputTextOpts {
            text: "2026 query".to_owned(),
            clear_first: true,
            submit_enter: true,
        },
        WireActionOp::SetDate {
            value: "2026-12-21".to_owned(),
        },
    ] {
        let req = WireRequest {
            request_id: 99,
            command: HostToRenderer::Act {
                frame_id: 1,
                origin_id: 2,
                document_epoch: 3,
                control_generation: 4,
                slot_index: 5,
                slot_generation: 6,
                op,
            },
        };
        let encoded = encode_checked_request(&req)?;
        let decoded = decode_checked_request(&encoded)?;
        assert_eq!(decoded, req);
    }
    Ok(())
}
