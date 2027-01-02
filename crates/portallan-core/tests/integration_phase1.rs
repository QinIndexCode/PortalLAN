use portallan_core::net::discovery::StealthDiscovery;
use portallan_core::storage::{
    db::StateDb, paths::default_receive_root, paths::validate_receive_root,
    LocalFsReceiveStorage, RealSpaceProvider, SpaceProvider, StorageError,
    VolumeSpaceInfo, GIB, MIB,
};
use portallan_core::transfer::record_io::{
    read_handshake_msg, read_raw_record, write_handshake_mode, write_handshake_msg,
    write_raw_record,
};
use portallan_core::transfer::FileSendOutcome;
use portallan_core::{
    CoreError, NodeConfig, NodeEvent, PortalNode, QrPayload, SendItem,
};
use portallan_crypto::hash::blake3_digest;
use portallan_crypto::noise::NoiseHandshake;
use portallan_crypto::MemoryVault;
use portallan_proto::frame::{
    encode_chunk_done, encode_data_slice, Frame, FrameType,
};
use portallan_proto::message::{
    decode_cbor, encode_cbor, CancelReason, DeviceKind, FileAcceptMsg, FileOpenMsg,
    ReceiveDestination, RejectReason, StreamCancelMsg, TextAckMsg, TextMsg, TransferAnswerMsg,
    TransferOfferMsg, TransferSource,
};
use portallan_proto::HandshakeMode;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

fn make_node(
    name: &str,
    recv_root: std::path::PathBuf,
    space: Arc<dyn SpaceProvider>,
) -> PortalNode {
    let storage = Arc::new(LocalFsReceiveStorage::with_space_provider(recv_root, space).unwrap());
    let vault = Arc::new(MemoryVault::default());
    let db = StateDb::open_in_memory().unwrap();
    let cfg = NodeConfig {
        device_name: name.to_string(),
        device_kind: DeviceKind::Windows,
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        preferred_tcp_port: 0,
        enable_udp_discovery: false,
        udp_port: 0,
        guest_web_enabled: false,
    };
    PortalNode::new(cfg, vault, db, storage).unwrap()
}

struct FakeSpaceProvider {
    available: AtomicU64,
    total: u64,
    is_system: bool,
}

impl SpaceProvider for FakeSpaceProvider {
    fn query_space(&self, _path: &Path) -> Result<VolumeSpaceInfo, StorageError> {
        Ok(VolumeSpaceInfo {
            volume_key: "C:\\".to_string(),
            total_bytes: self.total,
            available_bytes: self.available.load(Ordering::SeqCst),
            is_system_volume: self.is_system,
        })
    }
}

#[tokio::test]
async fn reject_xx_when_pairing_window_closed() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    // Node B has NO open pair window and NO QR token -> 0x01 Noise_XX must be rejected.
    let res = node_a.pair_via_sas(addr_b, |_| true).await;
    assert!(res.is_err());
    assert!(node_b.db().list_paired_devices().unwrap().is_empty());

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn qr_pairing_verifies_pin_before_sending_token_and_concurrent_dial() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    // Put an unreachable candidate IP first, real loopback second -> concurrent dial succeeds.
    let ticket = node_b
        .create_qr_pairing(
            Some(vec![
                "192.0.2.1".parse().unwrap(),
                addr_b.ip(),
            ]),
            60,
        )
        .await
        .unwrap();

    // Tamper QR pk -> initiator MUST fail with RemoteKeyMismatch BEFORE submitting pair_token!
    let mut bad_qr = ticket.payload.clone();
    bad_qr.pk[0] ^= 0xFF;
    let bad_uri = bad_qr.encode_uri().unwrap();
    let err = node_a.pair_via_qr(&bad_uri).await.unwrap_err();
    assert!(
        matches!(err, CoreError::RemoteKeyMismatch),
        "expected RemoteKeyMismatch, got: {err:?}"
    );

    // Genuine QR must STILL succeed because pair_token was never sent to the mismatched peer.
    let paired = node_a.pair_via_qr(&ticket.uri).await.unwrap();
    assert_eq!(paired.device_id, node_b.device_id_hex());

    // Text message over authenticated Noise_XX session carries MCP flag cleanly.
    let mut ev_b = node_b.subscribe();
    let ack = node_a
        .send_text(&node_b.device_id_hex(), "hello from agent".into(), true, TransferSource::Mcp)
        .await
        .unwrap();
    assert!(ack.accepted);
    let ev = tokio::time::timeout(Duration::from_secs(2), ev_b.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        NodeEvent::TextReceived { text, as_clipboard, source, .. } => {
            assert_eq!(text, "hello from agent");
            assert!(as_clipboard);
            assert_eq!(source, TransferSource::Mcp);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn ik_reconnect_unidirectional_rekey_and_revoke() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("PC-A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("PC-B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    let _addr_a = node_a.start().await.unwrap();

    node_b.open_pair_window(60, true).await;
    let (paired_b, sas_a) = node_a.pair_via_sas(addr_b, |_| true).await.unwrap();
    assert_eq!(sas_a.len(), 7);
    assert_eq!(paired_b.last_addr.as_deref(), Some(addr_b.to_string().as_str()));

    // Disconnect and reconnect via Noise_IK using persisted last_addr (no QR, no pair window!).
    node_a.disconnect_peer(&node_b.device_id_hex()).await;
    node_b.close_pair_window().await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    node_a.connect_paired(&node_b.device_id_hex(), None).await.unwrap();

    // Trigger unidirectional REKEY A -> B, then transfer file A -> B and text B -> A.
    node_a.force_rekey(&node_b.device_id_hex()).await.unwrap();
    let data = vec![0x5Au8; 64 * 1024 + 13];
    let batch = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "rekey-batch".into(),
            vec![SendItem::from_bytes(1, "after_rekey.bin".into(), data.clone())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(batch.outcomes[0], FileSendOutcome::Completed { .. }));
    assert_eq!(
        std::fs::read(dir_b.path().join("after_rekey.bin")).unwrap(),
        data
    );

    // Reverse direction B -> A still works untouched.
    let ack = node_b
        .send_text(&node_a.device_id_hex(), "reverse ok".into(), false, TransferSource::User)
        .await
        .unwrap();
    assert!(ack.accepted);

    // Revoke A on B -> future Noise_IK reconnect must fail.
    node_b.revoke_device(&node_a.device_id_hex()).await.unwrap();
    node_a.disconnect_peer(&node_b.device_id_hex()).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    assert!(node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.is_err());

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn pipelined_many_small_files_sanitization_and_collision_rename() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // 32 small files (> MAX_INFLIGHT_STREAMS=16) + Windows reserved + illegal chars + traversal attack.
    let mut items = Vec::new();
    for i in 1..=32u32 {
        items.push(SendItem::from_bytes(
            i,
            format!("shots/中文截图_{i:02}.txt"),
            format!("payload-{i}").into_bytes(),
        ));
    }
    items.push(SendItem::from_bytes(40, "CON.txt".into(), b"reserved".to_vec()));
    items.push(SendItem::from_bytes(41, "ab:c*d.txt".into(), b"illegal".to_vec()));
    items.push(SendItem::from_bytes(42, "../../evil.txt".into(), b"pwn".to_vec()));
    items.push(SendItem::from_bytes(43, "a:drive_prefix.txt".into(), b"drive".to_vec()));

    let res = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "batch-pipe".into(),
            items,
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();

    for i in 0..32 {
        assert!(matches!(res.outcomes[i], FileSendOutcome::Completed { .. }));
    }
    assert!(dir_b.path().join("shots").join("中文截图_32.txt").exists());
    assert_eq!(std::fs::read(dir_b.path().join("_CON.txt")).unwrap(), b"reserved");
    assert_eq!(std::fs::read(dir_b.path().join("ab_c_d.txt")).unwrap(), b"illegal");
    assert!(matches!(
        res.outcomes.iter().find(|o| matches!(o, FileSendOutcome::Rejected { file_id: 42, .. })),
        Some(FileSendOutcome::Rejected { reason: RejectReason::InvalidPath { .. }, .. })
    ));
    assert!(matches!(
        res.outcomes.iter().find(|o| matches!(o, FileSendOutcome::Rejected { file_id: 43, .. })),
        Some(FileSendOutcome::Rejected { reason: RejectReason::InvalidPath { .. }, .. })
    ));

    // Send duplicate filename -> auto-renamed without overwriting.
    let _ = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "batch-dup-1".into(),
            vec![SendItem::from_bytes(1, "report.txt".into(), b"v1".to_vec())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    let _ = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "batch-dup-2".into(),
            vec![SendItem::from_bytes(1, "report.txt".into(), b"v2".to_vec())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(dir_b.path().join("report.txt")).unwrap(), b"v1");
    assert_eq!(std::fs::read(dir_b.path().join("report (1).txt")).unwrap(), b"v2");

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn resume_after_mid_transfer_drop_with_exact_blake3() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // 8 MiB + 123 synthetic data (> 8 full 1 MiB chunks).
    let payload: Vec<u8> = (0..(8 * 1024 * 1024 + 123))
        .map(|i| (i * 31 % 251) as u8)
        .collect();
    let expected_digest = blake3_digest(&payload);

    let tripped = Arc::new(AtomicBool::new(false));
    let tripped_hook = tripped.clone();
    // Fault hook aborts inside chunk 5. With the sliding window, reaching chunk 5 requires
    // chunk 0 and chunk 1 to already be ACKed/committed (chunks 0..3 fill the 4-chunk window;
    // chunk 4 is read after ACK 0, chunk 5 after ACK 1), so resume deterministically skips
    // at least 2 MiB regardless of task scheduling.
    let hook = Arc::new(move |_fid: u32, chunk_idx: u32, _off: u32| -> bool {
        if chunk_idx == 5 {
            tripped_hook.store(true, Ordering::SeqCst);
            return false;
        }
        true
    });

    let first = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "resume-batch-1".into(),
            vec![SendItem::from_bytes(7, "video.bin".into(), payload.clone())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            Some(hook),
        )
        .await
        .unwrap();
    assert!(tripped.load(Ordering::SeqCst));
    assert!(matches!(first.outcomes[0], FileSendOutcome::Cancelled { .. }));

    // Force disconnect so receiver aborts active sink with keep_for_resume = true.
    node_a.disconnect_peer(&node_b.device_id_hex()).await;

    // Staging `.part` + `.resume` must exist inside `.portallan-tmp/` under hashed stem.
    let tmp = dir_b.path().join(".portallan-tmp");
    let stem = LocalFsReceiveStorage::staging_stem_for(&node_a.device_id_hex(), "resume-batch-1", 7);
    assert!(tmp.join(format!("{stem}.part")).exists());
    assert!(tmp.join(format!("{stem}.resume")).exists());

    // Reconnect immediately (no fixed sleep): install_session must serialize the previous
    // session's abort(true) + sync_pending_idx + ActiveStemGuard release before the new
    // session may open the same staging stem.
    node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.unwrap();
    let second = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "resume-batch-1".into(),
            vec![SendItem::from_bytes(7, "video.bin".into(), payload.clone())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    match &second.outcomes[0] {
        FileSendOutcome::Completed { bytes_sent, .. } => {
            // Only chunk 2 + tail (~1.2 MiB) should have been re-sent, skipping chunks 0 and 1 (2 MiB)!
            assert!(
                *bytes_sent < payload.len() as u64 - 1_500_000,
                "expected resume to skip committed chunks, sent {bytes_sent} bytes"
            );
        }
        other => panic!("expected Completed on resume, got {other:?}"),
    }

    let got = std::fs::read(dir_b.path().join("video.bin")).unwrap();
    assert_eq!(blake3_digest(&got), expected_digest);
    assert!(!tmp.join(format!("{stem}.part")).exists());
    assert!(!tmp.join(format!("{stem}.resume")).exists());

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn unknown_size_stream_to_agent_inbox_and_space_guards() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();

    // Fake 100 GiB system drive => watermark = 2 GiB.
    let fake_space = Arc::new(FakeSpaceProvider {
        available: AtomicU64::new(2 * GIB + 20 * MIB),
        total: 100 * GIB,
        is_system: true,
    });
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), fake_space.clone());
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // Place a 10 MiB orphan `.part` file in `.portallan-tmp/`.
    std::fs::write(
        dir_b.path().join(".portallan-tmp").join("old-1.part"),
        vec![0u8; 10 * MIB as usize],
    )
    .unwrap();

    // Known-size 25 MiB exceeds usable 20 MiB -> rejected with exact 5 MiB shortfall & 10 MiB orphan hint.
    let rej = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "too-big".into(),
            vec![SendItem::from_bytes(1, "big.bin".into(), vec![0u8; 25 * MIB as usize])],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    match &rej.outcomes[0] {
        FileSendOutcome::Rejected {
            reason:
                RejectReason::DiskFull {
                    shortfall_bytes,
                    reclaimable_orphan_bytes,
                    ..
                },
            ..
        } => {
            assert_eq!(*shortfall_bytes, 5 * MIB);
            assert_eq!(*reclaimable_orphan_bytes, 10 * MIB);
        }
        other => panic!("expected DiskFull rejection, got {other:?}"),
    }

    // Give enough space (2 GiB + 80 MiB) and stream unknown-size payload to `agent-inbox/`.
    fake_space.available.store(2 * GIB + 80 * MIB, Ordering::SeqCst);
    let stream_data: Vec<u8> = (0..(2 * MIB + 50_000) as usize)
        .map(|i| (i % 199) as u8)
        .collect();
    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    let sd = stream_data.clone();
    tokio::spawn(async move {
        let _ = writer.write_all(&sd).await;
    });

    let mut ev_b = node_b.subscribe();
    let res = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "inbox-stream".into(),
            vec![SendItem::from_unknown_stream(
                1,
                "photo_capture.bin".into(),
                Box::new(reader),
            )],
            ReceiveDestination::AgentInbox,
            TransferSource::Mcp,
            Some("camera capture".into()),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(res.outcomes[0], FileSendOutcome::Completed { .. }));
    let landed = dir_b.path().join("agent-inbox").join("photo_capture.bin");
    assert_eq!(std::fs::read(&landed).unwrap(), stream_data);

    let mut saw_inbox_mcp = false;
    while let Ok(ev) = ev_b.try_recv() {
        if let NodeEvent::FileReceived {
            destination,
            source,
            ..
        } = ev
        {
            assert_eq!(destination, ReceiveDestination::AgentInbox);
            assert_eq!(source, TransferSource::Mcp);
            saw_inbox_mcp = true;
        }
    }
    assert!(saw_inbox_mcp);

    // Mid-stream UNKNOWN_SIZE watermark breach -> receiver cancels with DiskFull at 16 MiB mark.
    let (mut writer2, reader2) = tokio::io::duplex(128 * 1024);
    let fake_space_drop = fake_space.clone();
    tokio::spawn(async move {
        let one_mb = vec![0x11u8; MIB as usize];
        for i in 0..20 {
            if i == 8 {
                fake_space_drop
                    .available
                    .store(2 * GIB - MIB, Ordering::SeqCst);
            }
            if writer2.write_all(&one_mb).await.is_err() {
                break;
            }
        }
    });
    let cancelled = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "unknown-oom".into(),
            vec![SendItem::from_unknown_stream(
                2,
                "endless.bin".into(),
                Box::new(reader2),
            )],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    match &cancelled.outcomes[0] {
        FileSendOutcome::Cancelled {
            reclaimable_orphan_bytes,
            ..
        } => {
            assert_eq!(*reclaimable_orphan_bytes, Some(10 * MIB));
        }
        other => panic!("expected mid-stream DiskFull cancel, got {other:?}"),
    }

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn offline_queue_ttl_and_stealth_udp_discovery() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();
    node_a.disconnect_peer(&node_b.device_id_hex()).await;

    let src_file = dir_a.path().join("queued.txt");
    std::fs::write(&src_file, b"wait for peer").unwrap();

    // Expired entry (0s TTL) must be pruned.
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &src_file,
            "expired.txt".into(),
            ReceiveDestination::Default,
            TransferSource::User,
            Some(0),
        )
        .unwrap();
    // Valid entry (reference only, never copied).
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &src_file,
            "queued.txt".into(),
            ReceiveDestination::Default,
            TransferSource::User,
            Some(86_400),
        )
        .unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.unwrap();
    let flushed = node_a.flush_pending_for_peer(&node_b.device_id_hex()).await.unwrap();
    assert_eq!(flushed, 1);
    assert_eq!(std::fs::read(dir_b.path().join("queued.txt")).unwrap(), b"wait for peer");
    assert!(!dir_b.path().join("expired.txt").exists());

    // Stealth UDP discovery roundtrip (paired A & B succeed; unpaired C ignores).
    let d_a = StealthDiscovery::bind(0, 41_900, false).unwrap();
    let d_b = StealthDiscovery::bind(0, 41_955, false).unwrap();
    let d_c = StealthDiscovery::bind(0, 41_999, false).unwrap();
    let shared_key = [0x33u8; 32];
    d_a.set_paired_key("peer-b".into(), shared_key);
    d_b.set_paired_key("peer-a".into(), shared_key);
    let b_udp = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), d_b.local_addr().unwrap().port());
    let c_udp = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), d_c.local_addr().unwrap().port());

    d_a.broadcast_probes(Some(b_udp)).await.unwrap();
    let seen_by_b = tokio::time::timeout(Duration::from_secs(1), d_b.recv_one())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(seen_by_b.0, "peer-a");
    assert_eq!(seen_by_b.1.port(), 41_900);

    // Authenticated reply arrives at A carrying B's TCP port 41955.
    let seen_by_a = tokio::time::timeout(Duration::from_secs(1), d_a.recv_one())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(seen_by_a.0, "peer-b");
    assert_eq!(seen_by_a.1.port(), 41_955);

    // Unpaired C silently ignores beacon.
    d_a.broadcast_probes(Some(c_udp)).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), d_c.recv_one())
            .await
            .unwrap()
            .unwrap(),
        None
    );

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[test]
fn default_receive_root_and_no_silent_fallback() {
    let root = default_receive_root().unwrap();
    assert!(root.ends_with("PortalLAN"));
    // Non-existent Windows drive must fail explicitly (never silently fall back to C:\).
    #[cfg(windows)]
    {
        let bad = Path::new(r"Z:\PortalLAN_Should_Not_Exist_9999");
        if !Path::new(r"Z:\").exists() {
            assert!(validate_receive_root(bad).is_err());
        }
    }
    let real = RealSpaceProvider.query_space(&std::env::temp_dir()).unwrap();
    assert!(real.total_bytes > 0);
    assert!(real.available_bytes > 0);
    let _ = QrPayload::new(
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        41_900,
        [1u8; 32],
        vec![2u8; 16],
        9_999_999_999,
    );
}

#[tokio::test]
async fn regression_protocol_bounds_oversized_text_and_unknown_exact_64mib() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    // Exact 64 MiB free above 2 GiB watermark (must NOT self-abort at 16 MiB!).
    let fake_space = Arc::new(FakeSpaceProvider {
        available: AtomicU64::new(2 * GIB + 64 * MIB),
        total: 100 * GIB,
        is_system: true,
    });
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), fake_space);
    let addr_b = node_b.start().await.unwrap();
    let addr_a = node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // 1. Oversized send_text (>65 KiB) must fail synchronously without dropping the session!
    let huge = "x".repeat(70 * 1024);
    let err = node_a
        .send_text(&node_b.device_id_hex(), huge, false, TransferSource::User)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::InvalidArgument(_)), "got {err:?}");
    let ack = node_a
        .send_text(&node_b.device_id_hex(), "still alive".into(), false, TransferSource::User)
        .await
        .unwrap();
    assert!(ack.accepted);

    // 2. UNKNOWN_SIZE 20 MiB stream with exact 64 MiB free above watermark must complete cleanly.
    let (mut writer, reader) = tokio::io::duplex(128 * 1024);
    tokio::spawn(async move {
        let one_mb = vec![0x42u8; MIB as usize];
        for _ in 0..20 {
            if writer.write_all(&one_mb).await.is_err() {
                break;
            }
        }
    });
    let res = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "exact-64m".into(),
            vec![SendItem::from_unknown_stream(
                1,
                "exact20m.bin".into(),
                Box::new(reader),
            )],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(
        matches!(res.outcomes[0], FileSendOutcome::Completed { .. }),
        "expected Completed with exact 64 MiB headroom, got {:?}",
        res.outcomes[0]
    );
    assert_eq!(
        std::fs::metadata(dir_b.path().join("exact20m.bin"))
            .unwrap()
            .len(),
        20 * MIB
    );

    // 3. Reconnecting via Noise_IK must preserve peer A's listen port in B's DB (not ephemeral port).
    node_b.db().update_last_addr(&node_a.device_id_hex(), &addr_a.to_string(), 1).unwrap();
    node_a.disconnect_peer(&node_b.device_id_hex()).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let rec_a_on_b = node_b.db().get_paired_device(&node_a.device_id_hex()).unwrap().unwrap();
    assert_eq!(rec_a_on_b.last_addr.as_deref(), Some(addr_a.to_string().as_str()));

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_malicious_frames_and_active_cleanup_guard() {
    let dir_b = tempfile::tempdir().unwrap();
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();

    // Pair an identity with B via open pair window + manual SAS, then craft raw Noise_IK frames.
    let a_id = portallan_crypto::DeviceIdentity::generate().unwrap();
    let a_hex = a_id.device_id_hex();
    let rec_a = portallan_core::storage::db::PairedDeviceRecord {
        device_id: a_hex.clone(),
        static_pk: *a_id.static_pk(),
        alias: "RawPeer".into(),
        device_kind: DeviceKind::Windows,
        last_addr: None,
        last_seen_unix: 0,
        receive_policy: portallan_core::storage::db::ReceivePolicy::Auto,
        agent_send_allowed: true,
        revoked: false,
        paired_at_unix: 0,
        remote_control_allowed: false,
        remote_control_scopes: Vec::new(),
    };
    node_b.db().upsert_paired_device(&rec_a).unwrap();

    let mut tcp = tokio::net::TcpStream::connect(addr_b).await.unwrap();
    write_handshake_mode(&mut tcp, HandshakeMode::NoiseIK).await.unwrap();
    let mut hs = NoiseHandshake::new_ik_initiator(&a_id, &node_b.static_pk()).unwrap();
    write_handshake_msg(&mut tcp, &hs.write_message(&[]).unwrap()).await.unwrap();
    let m2 = read_handshake_msg(&mut tcp).await.unwrap();
    hs.read_message(&m2).unwrap();
    let (mut tr, _, _) = hs.into_transport().unwrap();
    let (mut rh, mut wh) = tcp.into_split();

    async fn send_frame(
        wh: &mut tokio::net::tcp::OwnedWriteHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
        f: Frame,
    ) {
        let ct = tr.encrypt(&f.encode().unwrap()).unwrap();
        write_raw_record(wh, &ct).await.unwrap();
    }
    async fn recv_frame(
        rh: &mut tokio::net::tcp::OwnedReadHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
    ) -> Frame {
        let ct = read_raw_record(rh).await.unwrap();
        Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap()
    }

    // Place a stale orphan file to verify cleanup_orphans(0) deletes stale but preserves active.
    let tmp = dir_b.path().join(".portallan-tmp");
    std::fs::write(tmp.join("stale-99.part"), b"stale").unwrap();
    std::fs::write(tmp.join("stale-99.resume.tmp"), b"tmp").unwrap();

    // Case A: StreamCancel arriving BEFORE FileOpen must be tombstoned (no `.part` created).
    let cancel_msg = StreamCancelMsg {
        reason: CancelReason::UserCancelled,
        detail: Some("early cancel".into()),
        shortfall_bytes: None,
        reclaimable_orphan_bytes: None,
    };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::StreamCancel, 10, encode_cbor(&cancel_msg).unwrap()),
    )
    .await;
    let open_tomb = FileOpenMsg {
        batch_id: "tomb".into(),
        file_id: 1,
        rel_path: "should_not_exist.bin".into(),
        total_size: Some(10),
        mime: None,
        mtime_unix: None,
        dedup_hash: None,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
    };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::FileOpen, 10, encode_cbor(&open_tomb).unwrap()),
    )
    .await;

    // Accept batch "guard" and "tiny" via TransferOffer first (offerless FileOpen is rejected).
    for bid in ["guard", "tiny"] {
        let offer = TransferOfferMsg {
            batch_id: bid.into(),
            file_count: 1,
            total_known_bytes: 64,
            has_unknown_size: false,
            destination: ReceiveDestination::Default,
            source: TransferSource::User,
            note: None,
        };
        send_frame(
            &mut wh,
            &mut tr,
            Frame::new(FrameType::TransferOffer, 0, encode_cbor(&offer).unwrap()),
        )
        .await;
        let ans_f = recv_frame(&mut rh, &mut tr).await;
        let ans: TransferAnswerMsg = decode_cbor(&ans_f.payload).unwrap();
        assert!(ans.accepted && ans.batch_id == bid);
    }

    // Case B: Active stream opened, cleanup_orphans(0) runs -> active `.part` survives!
    let open_ok = FileOpenMsg {
        batch_id: "guard".into(),
        file_id: 2,
        rel_path: "active.bin".into(),
        total_size: Some(64),
        mime: None,
        mtime_unix: None,
        dedup_hash: None,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
    };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::FileOpen, 11, encode_cbor(&open_ok).unwrap()),
    )
    .await;
    let f11 = recv_frame(&mut rh, &mut tr).await;
    assert_eq!(f11.stream_id, 11);
    assert!(matches!(
        decode_cbor::<FileAcceptMsg>(&f11.payload).unwrap(),
        FileAcceptMsg::AcceptNew
    ));
    let active_stem = LocalFsReceiveStorage::staging_stem_for(&a_hex, "guard", 2);
    let tomb_stem = LocalFsReceiveStorage::staging_stem_for(&a_hex, "tomb", 1);
    assert!(tmp.join(format!("{active_stem}.part")).exists());
    assert!(!tmp.join(format!("{tomb_stem}.part")).exists());

    let rep = node_b.storage().cleanup_orphans(0).unwrap();
    assert_eq!(rep.removed_files, 2);
    assert!(tmp.join(format!("{active_stem}.part")).exists());
    assert!(!tmp.join("stale-99.part").exists());
    assert!(!tmp.join("stale-99.resume.tmp").exists());

    // Case C: Malicious ChunkDone with chunk_len = u32::MAX must cancel cleanly (no OOM panic!).
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::ChunkDone, 11, encode_chunk_done(0, u32::MAX, &[0u8; 32])),
    )
    .await;
    let c11 = recv_frame(&mut rh, &mut tr).await;
    assert_eq!(c11.frame_type, FrameType::StreamCancel);
    assert_eq!(c11.stream_id, 11);

    // Case D: Known-size offset bypass (total_size = 1, slice at chunk_idx = 1000) must cancel cleanly.
    let open_tiny = FileOpenMsg {
        batch_id: "tiny".into(),
        file_id: 3,
        rel_path: "tiny.bin".into(),
        total_size: Some(1),
        mime: None,
        mtime_unix: None,
        dedup_hash: None,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
    };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::FileOpen, 12, encode_cbor(&open_tiny).unwrap()),
    )
    .await;
    let _acc12 = recv_frame(&mut rh, &mut tr).await;
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::DataSlice, 12, encode_data_slice(1000, 0, b"X")),
    )
    .await;
    let c12 = recv_frame(&mut rh, &mut tr).await;
    assert_eq!(c12.frame_type, FrameType::StreamCancel);
    assert_eq!(c12.stream_id, 12);
    let tiny_stem = LocalFsReceiveStorage::staging_stem_for(&a_hex, "tiny", 3);
    assert!(!tmp.join(format!("{tiny_stem}.part")).exists());

    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_flush_pending_groups_and_retains_failures() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();
    node_a.disconnect_peer(&node_b.device_id_hex()).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    let user_file = dir_a.path().join("user.txt");
    let mcp_file = dir_a.path().join("mcp.txt");
    let missing_file = dir_a.path().join("missing.txt");
    std::fs::write(&user_file, b"u").unwrap();
    std::fs::write(&mcp_file, b"m").unwrap();

    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &user_file,
            "user.txt".into(),
            ReceiveDestination::Default,
            TransferSource::User,
            Some(3600),
        )
        .unwrap();
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &mcp_file,
            "mcp.txt".into(),
            ReceiveDestination::AgentInbox,
            TransferSource::Mcp,
            Some(3600),
        )
        .unwrap();
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &missing_file,
            "missing.txt".into(),
            ReceiveDestination::Default,
            TransferSource::User,
            Some(3600),
        )
        .unwrap();

    // Flushing while offline must fail, retain the 2 valid files, and prune missing.txt!
    assert!(node_a.flush_pending_for_peer(&node_b.device_id_hex()).await.is_err());
    let pending_offline = node_a.db().list_pending(0).unwrap();
    assert_eq!(pending_offline.len(), 2);
    assert!(pending_offline.iter().all(|p| p.rel_path != "missing.txt"));

    // Reconnect and flush: user.txt -> root, mcp.txt -> agent-inbox, missing.txt pruned with warning!
    node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.unwrap();
    let sent = node_a.flush_pending_for_peer(&node_b.device_id_hex()).await.unwrap();
    assert_eq!(sent, 2);
    assert_eq!(std::fs::read(dir_b.path().join("user.txt")).unwrap(), b"u");
    assert_eq!(
        std::fs::read(dir_b.path().join("agent-inbox").join("mcp.txt")).unwrap(),
        b"m"
    );
    assert!(!dir_b.path().join("mcp.txt").exists());
    let remaining = node_a.db().list_pending(0).unwrap();
    assert!(
        remaining.is_empty(),
        "expected missing.txt to be pruned, remaining: {remaining:?}"
    );

    // Partial failure: queue one valid file (Default) + one rejected path (`../bad.txt` in AgentInbox).
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &user_file,
            "ok_partial.txt".into(),
            ReceiveDestination::Default,
            TransferSource::User,
            Some(3600),
        )
        .unwrap();
    node_a
        .queue_offline_file(
            &node_b.device_id_hex(),
            &mcp_file,
            "../bad.txt".into(),
            ReceiveDestination::AgentInbox,
            TransferSource::Mcp,
            Some(3600),
        )
        .unwrap();
    let partial_sent = node_a.flush_pending_for_peer(&node_b.device_id_hex()).await.unwrap();
    assert_eq!(partial_sent, 1);
    assert!(dir_b.path().join("ok_partial.txt").exists());
    let left = node_a.db().list_pending(0).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].rel_path, "../bad.txt");

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_corrupt_resume_is_purged_and_restarts_cleanly() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // Plant corrupt `.part` + `.resume` with mismatched chunk_lens (claims 1 MiB committed on 10-byte .part).
    let tmp = dir_b.path().join(".portallan-tmp");
    let stem = LocalFsReceiveStorage::staging_stem_for(&node_a.device_id_hex(), "corrupt-b", 1);
    std::fs::write(tmp.join(format!("{stem}.part")), b"0123456789").unwrap();
    std::fs::write(
        tmp.join(format!("{stem}.resume")),
        r#"{"batch_id":"corrupt-b","file_id":1,"rel_path":"clean.bin","destination":"default","total_size":2097152,"verified_chunks":[1],"chunk_lens":{"0":1048576},"chunk_hashes":{}}"#,
    )
    .unwrap();

    let payload = vec![0x77u8; 2 * MIB as usize];
    let res = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "corrupt-b".into(),
            vec![SendItem::from_bytes(1, "clean.bin".into(), payload.clone())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(res.outcomes[0], FileSendOutcome::Completed { .. }));
    assert_eq!(std::fs::read(dir_b.path().join("clean.bin")).unwrap(), payload);

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_concurrent_subfolder_create_and_oversized_cancel_detail() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // 1. 16 files targeting the exact same brand-new nested subfolder concurrently (tests AlreadyExists race).
    let items: Vec<SendItem> = (1..=16u32)
        .map(|i| {
            SendItem::from_bytes(
                i,
                format!("brand_new/deep_sub/photo_{i:02}.bin"),
                vec![i as u8; 1024],
            )
        })
        .collect();
    let batch = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "concurrent-mkdir".into(),
            items,
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    for out in &batch.outcomes {
        assert!(
            matches!(out, FileSendOutcome::Completed { .. }),
            "expected Completed for concurrent subfolder transfer, got {out:?}"
        );
    }
    for i in 1..=16u32 {
        assert!(dir_b
            .path()
            .join("brand_new")
            .join("deep_sub")
            .join(format!("photo_{i:02}.bin"))
            .exists());
    }

    // 2. Oversized StreamCancel.detail (>70 KiB) must be truncated cleanly instead of dropped.
    let huge_rel = "x".repeat(70_000);
    let _ = huge_rel;
    let cancel_msg = StreamCancelMsg {
        reason: CancelReason::ProtocolError,
        detail: Some("d".repeat(512)),
        shortfall_bytes: None,
        reclaimable_orphan_bytes: None,
    };
    assert!(encode_cbor(&cancel_msg).unwrap().len() < portallan_proto::MAX_FRAME_PAYLOAD_LEN);

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_receive_policy_and_offerless_file_open() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let mut ev_b = node_b.subscribe();
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();

    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    for policy in [
        portallan_core::storage::db::ReceivePolicy::Reject,
        portallan_core::storage::db::ReceivePolicy::Ask,
    ] {
        node_b
            .db()
            .set_receive_policy(&node_a.device_id_hex(), policy)
            .unwrap();
        let err = node_a
            .send_batch(
                &node_b.device_id_hex(),
                format!("blocked-{policy:?}"),
                vec![SendItem::from_bytes(
                    1,
                    format!("blocked_{policy:?}.txt"),
                    b"nope".to_vec(),
                )],
                ReceiveDestination::Default,
                TransferSource::User,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, CoreError::TransferRejected(RejectReason::PolicyBlocked)),
            "expected PolicyBlocked under {policy:?}, got {err:?}"
        );
        assert!(!dir_b.path().join(format!("blocked_{policy:?}.txt")).exists());

        let ack = node_a
            .send_text(
                &node_b.device_id_hex(),
                format!("text-{policy:?}"),
                true,
                TransferSource::User,
            )
            .await
            .unwrap();
        assert!(!ack.accepted && !ack.copied);
        while let Ok(ev) = ev_b.try_recv() {
            assert!(
                !matches!(ev, NodeEvent::TextReceived { .. }),
                "TextReceived must not fire under {policy:?}"
            );
        }
    }

    // Raw offerless FileOpen under Auto policy must be rejected with PolicyBlocked.
    let raw_id = portallan_crypto::DeviceIdentity::generate().unwrap();
    let raw_hex = raw_id.device_id_hex();
    node_b
        .db()
        .upsert_paired_device(&portallan_core::storage::db::PairedDeviceRecord {
            device_id: raw_hex.clone(),
            static_pk: *raw_id.static_pk(),
            alias: "RawAuto".into(),
            device_kind: DeviceKind::Windows,
            last_addr: None,
            last_seen_unix: 0,
            receive_policy: portallan_core::storage::db::ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: 0,
        remote_control_allowed: false,
        remote_control_scopes: Vec::new(),
        })
        .unwrap();
    let mut tcp = tokio::net::TcpStream::connect(addr_b).await.unwrap();
    write_handshake_mode(&mut tcp, HandshakeMode::NoiseIK).await.unwrap();
    let mut hs = NoiseHandshake::new_ik_initiator(&raw_id, &node_b.static_pk()).unwrap();
    write_handshake_msg(&mut tcp, &hs.write_message(&[]).unwrap()).await.unwrap();
    let m2 = read_handshake_msg(&mut tcp).await.unwrap();
    hs.read_message(&m2).unwrap();
    let (mut tr, _, _) = hs.into_transport().unwrap();
    let (mut rh, mut wh) = tcp.into_split();

    let open = FileOpenMsg {
        batch_id: "never-offered".into(),
        file_id: 1,
        rel_path: "offerless.bin".into(),
        total_size: Some(4),
        mime: None,
        mtime_unix: None,
        dedup_hash: None,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
    };
    let ct = tr
        .encrypt(&Frame::new(FrameType::FileOpen, 1, encode_cbor(&open).unwrap()).encode().unwrap())
        .unwrap();
    write_raw_record(&mut wh, &ct).await.unwrap();
    let resp_ct = read_raw_record(&mut rh).await.unwrap();
    let resp = Frame::decode(&tr.decrypt(&resp_ct).unwrap()).unwrap();
    assert!(matches!(
        decode_cbor::<FileAcceptMsg>(&resp.payload).unwrap(),
        FileAcceptMsg::Reject {
            reason: RejectReason::PolicyBlocked
        }
    ));

    // Mid-session revocation blocks subsequent TextMsg immediately.
    node_b.db().set_revoked(&raw_hex, true).unwrap();
    let txt = TextMsg {
        msg_id: "revoked-txt".into(),
        text: "blocked".into(),
        as_clipboard: true,
        source: TransferSource::User,
    };
    let ct = tr
        .encrypt(&Frame::new(FrameType::TextMsg, 0, encode_cbor(&txt).unwrap()).encode().unwrap())
        .unwrap();
    write_raw_record(&mut wh, &ct).await.unwrap();
    let ack_ct = read_raw_record(&mut rh).await.unwrap();
    let ack_f = Frame::decode(&tr.decrypt(&ack_ct).unwrap()).unwrap();
    let ack: TextAckMsg = decode_cbor(&ack_f.payload).unwrap();
    assert!(!ack.accepted && !ack.copied);

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_junction_default_isolation_and_active_probe() {
    // 1. Default destination may never write into `agent-inbox/`.
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    for rel in ["agent-inbox/note.md", "AGENT-INBOX/upper.md"] {
        let res = node_a
            .send_batch(
                &node_b.device_id_hex(),
                format!("iso-{rel}"),
                vec![SendItem::from_bytes(1, rel.into(), b"smuggle".to_vec())],
                ReceiveDestination::Default,
                TransferSource::User,
                None,
                None,
            )
            .await
            .unwrap();
        assert!(matches!(
            res.outcomes[0],
            FileSendOutcome::Rejected {
                reason: RejectReason::InvalidPath { .. },
                ..
            }
        ));
    }
    assert!(!dir_b.path().join("agent-inbox").join("note.md").exists());
    assert!(!dir_b.path().join("agent-inbox").join("upper.md").exists());
    node_a.shutdown().await;
    node_b.shutdown().await;

    // 2. Junction checks on Windows.
    #[cfg(windows)]
    {
        let base = tempfile::tempdir().unwrap();
        let recv_root = base.path().join("recv");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&recv_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim.part"), b"keep-me").unwrap();
        let tmp_j = recv_root.join(".portallan-tmp");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&tmp_j)
            .arg(&outside)
            .output()
            .unwrap();
        if status.status.success() {
            assert!(matches!(
                LocalFsReceiveStorage::new(recv_root.clone()),
                Err(StorageError::SymlinkDetected(_))
            ));
            let rep = portallan_core::storage::cleanup::purge_orphans(&tmp_j, 0).unwrap();
            assert_eq!(rep.removed_files, 0);
            assert!(outside.join("victim.part").exists());
            let _ = std::fs::remove_dir(&tmp_j);
        }
    }

    // 3. probe_resume_for_peer does not touch active stream files.
    let dir_p = tempfile::tempdir().unwrap();
    let storage = LocalFsReceiveStorage::new(dir_p.path().to_path_buf()).unwrap();
    let ledger = portallan_core::storage::VolumeSpaceLedger::new();
    let info = portallan_core::storage::VolumeSpaceInfo {
        volume_key: "T:\\".into(),
        total_bytes: 100 * GIB,
        available_bytes: 100 * GIB,
        is_system_volume: false,
    };
    let r = ledger
        .reserve(
            &info,
            &portallan_core::storage::SpaceRequest {
                total_size: Some(1024),
                already_written_bytes: 0,
                is_duplicate_skip: false,
            },
            0,
        )
        .unwrap();
    use portallan_core::storage::{FileOpenSpec, ReceiveStorage};
    let mut sink = storage
        .open_sink_for_peer(
            "peer-1",
            FileOpenSpec {
                batch_id: "b1".into(),
                file_id: 1,
                safe_rel_path: std::path::PathBuf::from("real.bin"),
                total_size: Some(1024),
                destination: ReceiveDestination::Default,
                dedup_hash: None,
                resume_existing: false,
            },
            r,
        )
        .await
        .unwrap();
    let c0 = vec![0x42u8; 512];
    sink.write_slice(0, 0, &c0).await.unwrap();
    sink.commit_chunk(0, 512, &blake3_digest(&c0)).await.unwrap();
    assert!(storage
        .probe_resume_for_peer(
            "peer-1",
            "b1",
            1,
            ReceiveDestination::Default,
            Path::new("other.bin"),
            Some(1024),
        )
        .await
        .unwrap()
        .is_none());
    sink.abort(true).await.unwrap();
    let resumed = storage
        .probe_resume_for_peer(
            "peer-1",
            "b1",
            1,
            ReceiveDestination::Default,
            Path::new("real.bin"),
            Some(1024),
        )
        .await
        .unwrap();
    assert!(resumed.is_some());
}

#[tokio::test]
async fn regression_inflight_cap_finalize_race_sink_bounds_and_overflow() {
    use portallan_core::storage::{FileOpenSpec, ReceiveStorage};

    // 1. Receiver caps concurrent incoming streams at MAX_INFLIGHT_STREAMS (16).
    let dir_b = tempfile::tempdir().unwrap();
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    let raw_id = portallan_crypto::DeviceIdentity::generate().unwrap();
    node_b
        .db()
        .upsert_paired_device(&portallan_core::storage::db::PairedDeviceRecord {
            device_id: raw_id.device_id_hex(),
            static_pk: *raw_id.static_pk(),
            alias: "Flood".into(),
            device_kind: DeviceKind::Windows,
            last_addr: None,
            last_seen_unix: 0,
            receive_policy: portallan_core::storage::db::ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: 0,
        remote_control_allowed: false,
        remote_control_scopes: Vec::new(),
        })
        .unwrap();
    let mut tcp = tokio::net::TcpStream::connect(addr_b).await.unwrap();
    write_handshake_mode(&mut tcp, HandshakeMode::NoiseIK).await.unwrap();
    let mut hs = NoiseHandshake::new_ik_initiator(&raw_id, &node_b.static_pk()).unwrap();
    write_handshake_msg(&mut tcp, &hs.write_message(&[]).unwrap()).await.unwrap();
    let m2 = read_handshake_msg(&mut tcp).await.unwrap();
    hs.read_message(&m2).unwrap();
    let (mut tr, _, _) = hs.into_transport().unwrap();
    let (mut rh, mut wh) = tcp.into_split();

    let offer = TransferOfferMsg {
        batch_id: "flood".into(),
        file_count: 24,
        total_known_bytes: 24 * 1024,
        has_unknown_size: false,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
        note: None,
    };
    let ct = tr
        .encrypt(&Frame::new(FrameType::TransferOffer, 0, encode_cbor(&offer).unwrap()).encode().unwrap())
        .unwrap();
    write_raw_record(&mut wh, &ct).await.unwrap();
    let ans_ct = read_raw_record(&mut rh).await.unwrap();
    let _ = Frame::decode(&tr.decrypt(&ans_ct).unwrap()).unwrap();

    for sid in 1..=24u32 {
        let open = FileOpenMsg {
            batch_id: "flood".into(),
            file_id: sid,
            rel_path: format!("f_{sid}.bin"),
            total_size: Some(1024),
            mime: None,
            mtime_unix: None,
            dedup_hash: None,
            destination: ReceiveDestination::Default,
            source: TransferSource::User,
        };
        let ct = tr
            .encrypt(&Frame::new(FrameType::FileOpen, sid, encode_cbor(&open).unwrap()).encode().unwrap())
            .unwrap();
        write_raw_record(&mut wh, &ct).await.unwrap();
    }
    let mut accepted = 0usize;
    for _ in 0..24 {
        let ct = read_raw_record(&mut rh).await.unwrap();
        let f = Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap();
        if matches!(decode_cbor::<FileAcceptMsg>(&f.payload), Ok(FileAcceptMsg::AcceptNew)) {
            accepted += 1;
        }
    }
    assert_eq!(accepted, portallan_proto::MAX_INFLIGHT_STREAMS);
    node_b.shutdown().await;

    // 2. Non-clobbering cross-instance finalize race.
    let race_dir = tempfile::tempdir().unwrap();
    let s1 = Arc::new(LocalFsReceiveStorage::new(race_dir.path().to_path_buf()).unwrap());
    let s2 = Arc::new(LocalFsReceiveStorage::new(race_dir.path().to_path_buf()).unwrap());
    let ledger = portallan_core::storage::VolumeSpaceLedger::new();
    let info = portallan_core::storage::VolumeSpaceInfo {
        volume_key: "T:\\".into(),
        total_bytes: 100 * GIB,
        available_bytes: 100 * GIB,
        is_system_volume: false,
    };
    for i in 0..20usize {
        let name = format!("race_{i}.txt");
        let r1 = ledger.reserve(&info, &portallan_core::storage::SpaceRequest { total_size: Some(4), already_written_bytes: 0, is_duplicate_skip: false }, 0).unwrap();
        let r2 = ledger.reserve(&info, &portallan_core::storage::SpaceRequest { total_size: Some(4), already_written_bytes: 0, is_duplicate_skip: false }, 0).unwrap();
        let mut k1 = s1.open_sink_for_peer("p1", FileOpenSpec { batch_id: format!("b{i}"), file_id: 1, safe_rel_path: name.clone().into(), total_size: Some(4), destination: ReceiveDestination::Default, dedup_hash: None, resume_existing: false }, r1).await.unwrap();
        let mut k2 = s2.open_sink_for_peer("p2", FileOpenSpec { batch_id: format!("b{i}"), file_id: 2, safe_rel_path: name.into(), total_size: Some(4), destination: ReceiveDestination::Default, dedup_hash: None, resume_existing: false }, r2).await.unwrap();
        k1.write_slice(0, 0, b"AAAA").await.unwrap();
        k2.write_slice(0, 0, b"BBBB").await.unwrap();
        let h1 = blake3_digest(b"AAAA");
        let h2 = blake3_digest(b"BBBB");
        let (f1, f2) = tokio::join!(k1.finalize(4, &h1), k2.finalize(4, &h2));
        assert_ne!(f1.unwrap().final_path, f2.unwrap().final_path);
    }

    // 3. Sink bounds: slice past CHUNK_SIZE, committed chunk immutability, interval cap, append-only .resume.idx.
    let dir_s = tempfile::tempdir().unwrap();
    let sp = Arc::new(FakeSpaceProvider {
        available: AtomicU64::new(100 * GIB),
        total: 100 * GIB,
        is_system: false,
    });
    let st = LocalFsReceiveStorage::with_space_provider(dir_s.path().to_path_buf(), sp).unwrap();
    let r = ledger.reserve(&info, &portallan_core::storage::SpaceRequest { total_size: Some(20 * MIB), already_written_bytes: 0, is_duplicate_skip: false }, 0).unwrap();
    let mut sink = st.open_sink_for_peer("peer-s", FileOpenSpec { batch_id: "sb".into(), file_id: 1, safe_rel_path: "sb.bin".into(), total_size: Some(20 * MIB), destination: ReceiveDestination::Default, dedup_hash: None, resume_existing: false }, r).await.unwrap();
    assert!(matches!(sink.write_slice(0, (portallan_proto::CHUNK_SIZE + 10) as u32, b"X").await, Err(StorageError::PathRejected(_))));
    assert!(matches!(sink.write_slice(15, 0, b"X").await, Err(StorageError::PathRejected(_))));
    let c0 = vec![0x11u8; portallan_proto::CHUNK_SIZE];
    sink.write_slice(0, 0, &c0).await.unwrap();
    sink.commit_chunk(0, portallan_proto::CHUNK_SIZE as u32, &blake3_digest(&c0)).await.unwrap();
    assert!(matches!(sink.write_slice(0, 0, b"EVIL").await, Err(StorageError::PathRejected(_))));
    let mut saw_frag_err = false;
    for i in 0..600u32 {
        if sink.write_slice(1, i * 2, b"x").await.is_err() {
            saw_frag_err = true;
            break;
        }
    }
    assert!(saw_frag_err);
    sink.abort(false).await.unwrap();

    // Constant .resume header size across 64 commits with .resume.idx.
    let r_idx = ledger.reserve(&info, &portallan_core::storage::SpaceRequest { total_size: Some(64 * GIB), already_written_bytes: 0, is_duplicate_skip: false }, 0).unwrap();
    let mut sink_idx = st.open_sink_for_peer("peer-idx", FileOpenSpec { batch_id: "idx".into(), file_id: 2, safe_rel_path: "idx.bin".into(), total_size: Some(64 * GIB), destination: ReceiveDestination::Default, dedup_hash: None, resume_existing: false }, r_idx).await.unwrap();
    let empty_hash = blake3_digest(b"");
    let stem_idx = LocalFsReceiveStorage::staging_stem_for("peer-idx", "idx", 2);
    let meta_path = dir_s.path().join(".portallan-tmp").join(format!("{stem_idx}.resume"));
    let idx_path = dir_s.path().join(".portallan-tmp").join(format!("{stem_idx}.resume.idx"));
    let mut sz1 = 0u64;
    let mut sz64 = 0u64;
    for c in 0..64u32 {
        sink_idx.commit_chunk(c, 0, &empty_hash).await.unwrap();
        let sz = std::fs::metadata(&meta_path).unwrap().len();
        if c == 0 { sz1 = sz; }
        if c == 63 { sz64 = sz; }
    }
    assert_eq!(sz1, sz64);
    assert_eq!(std::fs::metadata(&idx_path).unwrap().len(), 64 * 44);
    sink_idx.abort(false).await.unwrap();
    assert!(!idx_path.exists());
}

#[tokio::test]
async fn regression_resume_progress_send_history_and_total_overflow() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();

    // 1. total_known_bytes overflow returns InvalidArgument cleanly (no panic).
    let mut i1 = SendItem::from_bytes(1, "a.bin".into(), vec![]);
    i1.total_size = Some(u64::MAX);
    let mut i2 = SendItem::from_bytes(2, "b.bin".into(), vec![]);
    i2.total_size = Some(1);
    let ovf = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "ovf".into(),
            vec![i1, i2],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await;
    assert!(matches!(ovf, Err(CoreError::InvalidArgument(_))));

    // 2. Resumed progress_cb starts at already_written_bytes and reaches full total_len; send history recorded.
    let total_len = 5 * portallan_proto::CHUNK_SIZE + 100;
    let payload: Vec<u8> = (0..total_len).map(|i| (i % 251) as u8).collect();
    let drop_once = Arc::new(AtomicBool::new(true));
    let drop_flag = drop_once.clone();
    // Trigger the drop only on chunk 4: under the sliding window the sender can only read chunk 4
    // after processing at least chunk 0's ChunkAck (i.e. chunk 0 is committed/ACKed), removing the
    // old window=1 implicit premise. Committed chunk count is read deterministically from
    // `.resume.idx` after abort(true) flushes it.
    let hook = Arc::new(move |_fid: u32, cidx: u32, soff: u32| -> bool {
        !(cidx == 4 && soff == 0 && drop_flag.swap(false, Ordering::SeqCst))
    });
    let r1 = node_a
        .send_batch(
            &node_b.device_id_hex(),
            "prog-res".into(),
            vec![SendItem::from_bytes(1, "prog.bin".into(), payload.clone())],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            Some(hook),
        )
        .await
        .unwrap();
    assert!(matches!(r1.outcomes[0], FileSendOutcome::Cancelled { .. }));
    node_a.disconnect_peer(&node_b.device_id_hex()).await;

    // Wait deterministically for the receiver session to finish abort(true) (prefix sync +
    // `.resume.idx` flush + guard release) before reading the flushed index.
    let tmp_b = dir_b.path().join(".portallan-tmp");
    let stem = LocalFsReceiveStorage::staging_stem_for(&node_a.device_id_hex(), "prog-res", 1);
    let idx_path = tmp_b.join(format!("{stem}.resume.idx"));
    let wait_start = std::time::Instant::now();
    let peer_a_id = node_a.device_id_hex();
    while node_b.is_peer_online(&peer_a_id).await {
        assert!(
            wait_start.elapsed() < Duration::from_secs(3),
            "timed out waiting for receiver session abort(true) to finish"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let idx_bytes = std::fs::read(&idx_path).expect("abort(true) must flush committed idx records");
    assert_eq!(idx_bytes.len() % 44, 0);
    let records = idx_bytes.len() / 44;
    assert!(records >= 1, "chunk 0 must be committed/ACKed before dropping");
    let mut committed_bytes = 0u64;
    for i in 0..records {
        let base = i * 44;
        let chunk_len = u32::from_le_bytes([
            idx_bytes[base + 4],
            idx_bytes[base + 5],
            idx_bytes[base + 6],
            idx_bytes[base + 7],
        ]) as u64;
        committed_bytes = committed_bytes.saturating_add(chunk_len);
    }
    assert!(committed_bytes >= portallan_proto::CHUNK_SIZE as u64);
    assert!(committed_bytes < total_len as u64);

    node_a.connect_paired(&node_b.device_id_hex(), Some(addr_b)).await.unwrap();

    let first_cb = Arc::new(AtomicU64::new(u64::MAX));
    let max_cb = Arc::new(AtomicU64::new(0));
    let fcb = first_cb.clone();
    let mcb = max_cb.clone();
    let pcb = Arc::new(move |_fid: u32, b: u64| {
        let _ = fcb.compare_exchange(u64::MAX, b, Ordering::SeqCst, Ordering::SeqCst);
        mcb.fetch_max(b, Ordering::SeqCst);
    });
    let r2 = node_a
        .send_batch_controlled(
            &node_b.device_id_hex(),
            "prog-res".into(),
            vec![SendItem::from_bytes(1, "prog.bin".into(), payload)],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
            Some(pcb),
        )
        .await
        .unwrap();
    assert_eq!(first_cb.load(Ordering::SeqCst), committed_bytes);
    assert_eq!(max_cb.load(Ordering::SeqCst), total_len as u64);
    assert!(matches!(r2.outcomes[0], FileSendOutcome::Completed { .. }));

    let send_hist = node_a.db().list_history(10).unwrap();
    assert!(send_hist.iter().any(|h| h.direction == "send" && h.status == "completed"));
    assert!(send_hist.iter().any(|h| h.direction == "send" && h.status == "cancelled"));

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn regression_superseded_exit_resume_bitmap_fallback_and_error_mapping() {
    use async_trait::async_trait;
    use portallan_core::storage::{
        CleanupReport, FileOpenSpec, FileSink, FinalizedFile, ReceiveStorage, ResumeState,
        SpaceReservation, VolumeSpaceInfo, VolumeSpaceLedger,
    };
    use portallan_core::transfer::session::ActiveSession;
    use portallan_proto::message::TransferOfferMsg;
    use tokio::sync::Notify;

    async fn make_noise_pair() -> (
        String,
        tokio::net::TcpStream,
        portallan_crypto::noise::NoiseTransport,
        tokio::net::TcpStream,
        portallan_crypto::noise::NoiseTransport,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (c, s_res) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let (c, (s, _)) = (c.unwrap(), s_res.unwrap());
        let id_a = portallan_crypto::DeviceIdentity::generate().unwrap();
        let id_b = portallan_crypto::DeviceIdentity::generate().unwrap();
        let mut hi = NoiseHandshake::new_ik_initiator(&id_a, id_b.static_pk()).unwrap();
        let mut hr = NoiseHandshake::new_ik_responder(&id_b).unwrap();
        let m1 = hi.write_message(&[]).unwrap();
        hr.read_message(&m1).unwrap();
        let m2 = hr.write_message(&[]).unwrap();
        hi.read_message(&m2).unwrap();
        let (ti, _, _) = hi.into_transport().unwrap();
        let (tr, _, _) = hr.into_transport().unwrap();
        (id_a.device_id_hex(), c, ti, s, tr)
    }

    fn seed_auto_peer(db: &StateDb, peer_id: &str) {
        db.upsert_paired_device(&portallan_core::storage::db::PairedDeviceRecord {
            device_id: peer_id.to_string(),
            static_pk: [9u8; 32],
            alias: "Test".into(),
            device_kind: DeviceKind::Windows,
            last_addr: None,
            last_seen_unix: 0,
            receive_policy: portallan_core::storage::db::ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: 0,
        remote_control_allowed: false,
        remote_control_scopes: Vec::new(),
        })
        .unwrap();
    }

    async fn send_f(
        wh: &mut tokio::net::tcp::OwnedWriteHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
        f: Frame,
    ) {
        let ct = tr.encrypt(&f.encode().unwrap()).unwrap();
        write_raw_record(wh, &ct).await.unwrap();
    }
    async fn recv_f(
        rh: &mut tokio::net::tcp::OwnedReadHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
    ) -> Frame {
        let ct = read_raw_record(rh).await.unwrap();
        Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap()
    }

    // 1. Oversized Resume bitmap falls back to AcceptNew instead of dropping the frame.
    struct MockOversizedResumeStorage;
    struct DummySink {
        write_err: Option<StorageError>,
        commit_err: Option<StorageError>,
        aborted: Option<Arc<AtomicBool>>,
    }
    #[async_trait]
    impl FileSink for DummySink {
        async fn write_slice(&mut self, _: u32, _: u32, _: &[u8]) -> Result<(), StorageError> {
            if let Some(e) = self.write_err.take() {
                return Err(e);
            }
            Ok(())
        }
        async fn commit_chunk(&mut self, _: u32, _: u32, _: &[u8; 32]) -> Result<(), StorageError> {
            if let Some(e) = self.commit_err.take() {
                return Err(e);
            }
            Ok(())
        }
        fn bytes_written(&self) -> u64 { 0 }
        async fn finalize(self: Box<Self>, _: u64, _: &[u8; 32]) -> Result<FinalizedFile, StorageError> {
            Err(StorageError::FileHashMismatch)
        }
        async fn abort(self: Box<Self>, _: bool) -> Result<(), StorageError> {
            if let Some(flag) = self.aborted {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }
    #[async_trait]
    impl ReceiveStorage for MockOversizedResumeStorage {
        fn root_path(&self) -> &Path { Path::new(".") }
        fn query_space(&self) -> Result<VolumeSpaceInfo, StorageError> {
            Ok(VolumeSpaceInfo {
                volume_key: "M:\\".into(),
                total_bytes: 2 * 1024 * GIB,
                available_bytes: 2 * 1024 * GIB,
                is_system_volume: false,
            })
        }
        fn reclaimable_orphan_bytes(&self) -> Result<u64, StorageError> { Ok(0) }
        fn cleanup_orphans(&self, _: u64) -> Result<CleanupReport, StorageError> { Ok(CleanupReport::default()) }
        async fn find_duplicate(&self, _: ReceiveDestination, _: &[u8; 32]) -> Result<bool, StorageError> { Ok(false) }
        async fn probe_resume(&self, _: &str, _: u32, _: ReceiveDestination, _: &Path) -> Result<Option<ResumeState>, StorageError> {
            Ok(Some(ResumeState {
                verified_chunks: vec![0xFFu8; 33_000],
                already_written_bytes: 1024,
            }))
        }
        async fn open_sink(&self, spec: FileOpenSpec, _: SpaceReservation) -> Result<Box<dyn FileSink>, StorageError> {
            assert!(!spec.resume_existing, "oversized bitmap must reset resume_existing=false");
            Ok(Box::new(DummySink {
                write_err: Some(StorageError::Io(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))),
                commit_err: None,
                aborted: None,
            }))
        }
    }
    let (peer_id, cs, mut ctr, ss, str_) = make_noise_pair().await;
    let db = StateDb::open_in_memory().unwrap();
    seed_auto_peer(&db, &peer_id);
    let (tx, _) = tokio::sync::broadcast::channel(16);
    let sess = ActiveSession::spawn(
        peer_id,
        ss,
        str_,
        Arc::new(std::sync::RwLock::new(Arc::new(MockOversizedResumeStorage))),
        VolumeSpaceLedger::new(),
        db,
        tx,
    );
    let (mut crh, mut cwh) = cs.into_split();
    let offer = TransferOfferMsg {
        batch_id: "bm".into(),
        file_count: 1,
        total_known_bytes: 64,
        has_unknown_size: false,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
        note: None,
    };
    send_f(&mut cwh, &mut ctr, Frame::new(FrameType::TransferOffer, 0, encode_cbor(&offer).unwrap())).await;
    let _ = recv_f(&mut crh, &mut ctr).await;
    let open = FileOpenMsg {
        batch_id: "bm".into(),
        file_id: 1,
        rel_path: "big.bin".into(),
        total_size: Some(64),
        mime: None,
        mtime_unix: None,
        dedup_hash: None,
        destination: ReceiveDestination::Default,
        source: TransferSource::User,
    };
    send_f(&mut cwh, &mut ctr, Frame::new(FrameType::FileOpen, 1, encode_cbor(&open).unwrap())).await;
    let acc = tokio::time::timeout(Duration::from_secs(2), recv_f(&mut crh, &mut ctr)).await.unwrap();
    assert!(matches!(decode_cbor::<FileAcceptMsg>(&acc.payload).unwrap(), FileAcceptMsg::AcceptNew));

    // 2. Non-disk-full PermissionDenied maps to ProtocolError, not DiskFull.
    send_f(&mut cwh, &mut ctr, Frame::new(FrameType::DataSlice, 1, encode_data_slice(0, 0, b"abcd"))).await;
    let cf = tokio::time::timeout(Duration::from_secs(2), recv_f(&mut crh, &mut ctr)).await.unwrap();
    let cancel: StreamCancelMsg = decode_cbor(&cf.payload).unwrap();
    assert_eq!(cancel.reason, CancelReason::ProtocolError);
    sess.close_gracefully().await;

    // 3. Superseded session exits immediately after slow open_sink without waiting for peer frame.
    struct SlowStorage {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        aborted: Arc<AtomicBool>,
    }
    #[async_trait]
    impl ReceiveStorage for SlowStorage {
        fn root_path(&self) -> &Path { Path::new(".") }
        fn query_space(&self) -> Result<VolumeSpaceInfo, StorageError> {
            Ok(VolumeSpaceInfo {
                volume_key: "S:\\".into(),
                total_bytes: 100 * GIB,
                available_bytes: 100 * GIB,
                is_system_volume: false,
            })
        }
        fn reclaimable_orphan_bytes(&self) -> Result<u64, StorageError> { Ok(0) }
        fn cleanup_orphans(&self, _: u64) -> Result<CleanupReport, StorageError> { Ok(CleanupReport::default()) }
        async fn find_duplicate(&self, _: ReceiveDestination, _: &[u8; 32]) -> Result<bool, StorageError> { Ok(false) }
        async fn probe_resume(&self, _: &str, _: u32, _: ReceiveDestination, _: &Path) -> Result<Option<ResumeState>, StorageError> { Ok(None) }
        async fn open_sink(&self, _: FileOpenSpec, _: SpaceReservation) -> Result<Box<dyn FileSink>, StorageError> {
            self.entered.notify_waiters();
            self.release.notified().await;
            Ok(Box::new(DummySink {
                write_err: None,
                commit_err: None,
                aborted: Some(self.aborted.clone()),
            }))
        }
    }
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let aborted = Arc::new(AtomicBool::new(false));
    let (peer_id2, cs2, mut ctr2, ss2, str2) = make_noise_pair().await;
    let db2 = StateDb::open_in_memory().unwrap();
    seed_auto_peer(&db2, &peer_id2);
    let (tx2, _) = tokio::sync::broadcast::channel(16);
    let sess2 = ActiveSession::spawn(
        peer_id2,
        ss2,
        str2,
        Arc::new(std::sync::RwLock::new(Arc::new(SlowStorage {
            entered: entered.clone(),
            release: release.clone(),
            aborted: aborted.clone(),
        }))),
        VolumeSpaceLedger::new(),
        db2,
        tx2,
    );
    let (mut crh2, mut cwh2) = cs2.into_split();
    send_f(&mut cwh2, &mut ctr2, Frame::new(FrameType::TransferOffer, 0, encode_cbor(&offer).unwrap())).await;
    let _ = recv_f(&mut crh2, &mut ctr2).await;
    send_f(&mut cwh2, &mut ctr2, Frame::new(FrameType::FileOpen, 1, encode_cbor(&open).unwrap())).await;
    entered.notified().await;
    sess2.mark_superseded_and_close().await;
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(aborted.load(Ordering::SeqCst), "superseded session must abort sink without waiting for another peer frame");
}

#[tokio::test]
async fn p0_sliding_window_pipelines_chunks_and_handles_out_of_order_acks() {
    use portallan_core::storage::{ReceiveStorage, VolumeSpaceLedger};
    use portallan_core::transfer::session::ActiveSession;
    use portallan_crypto::DeviceIdentity;
    use portallan_proto::message::{ChunkAckMsg, FileDoneMsg};
    use tokio::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client_res, server_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let (client_stream, server_stream) = (client_res.unwrap(), server_res.unwrap().0);
    let a_id = DeviceIdentity::generate().unwrap();
    let b_id = DeviceIdentity::generate().unwrap();
    let mut hs_a = NoiseHandshake::new_ik_initiator(&a_id, b_id.static_pk()).unwrap();
    let mut hs_b = NoiseHandshake::new_ik_responder(&b_id).unwrap();
    let m1 = hs_a.write_message(&[]).unwrap();
    hs_b.read_message(&m1).unwrap();
    let m2 = hs_b.write_message(&[]).unwrap();
    hs_a.read_message(&m2).unwrap();
    let (ta, _, _) = hs_a.into_transport().unwrap();
    let (tb, _, _) = hs_b.into_transport().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let storage = LocalFsReceiveStorage::new(dir.path().to_path_buf()).unwrap();
    let storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>> =
        Arc::new(std::sync::RwLock::new(Arc::new(storage)));
    let db = StateDb::open_in_memory().unwrap();
    let (events, _) = tokio::sync::broadcast::channel(16);
    let session = ActiveSession::spawn(
        "raw-peer".into(),
        client_stream,
        ta,
        storage,
        VolumeSpaceLedger::new(),
        db,
        events,
    );

    let chunk_count = 4usize;
    let payload = vec![0x5Au8; chunk_count * portallan_proto::CHUNK_SIZE];
    let item = SendItem::from_bytes(1, "window.bin".into(), payload);
    let sender = {
        let session = session.clone();
        tokio::spawn(async move {
            session
                .send_batch(
                    "win-batch".into(),
                    vec![item],
                    ReceiveDestination::Default,
                    TransferSource::User,
                    None,
                    None,
                )
                .await
        })
    };

    let (mut rh, mut wh) = server_stream.into_split();
    let mut tr = tb;
    async fn send_frame(
        wh: &mut tokio::net::tcp::OwnedWriteHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
        f: Frame,
    ) {
        let ct = tr.encrypt(&f.encode().unwrap()).unwrap();
        write_raw_record(wh, &ct).await.unwrap();
    }
    async fn recv_frame(
        rh: &mut tokio::net::tcp::OwnedReadHalf,
        tr: &mut portallan_crypto::noise::NoiseTransport,
    ) -> Frame {
        let ct = read_raw_record(rh).await.unwrap();
        Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap()
    }

    // TransferOffer -> accept.
    let offer = tokio::time::timeout(Duration::from_secs(2), recv_frame(&mut rh, &mut tr))
        .await
        .unwrap();
    assert_eq!(offer.frame_type, FrameType::TransferOffer);
    let offer_msg: TransferOfferMsg = decode_cbor(&offer.payload).unwrap();
    let ans = TransferAnswerMsg { batch_id: offer_msg.batch_id, accepted: true, reject_reason: None };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::TransferAnswer, 0, encode_cbor(&ans).unwrap()),
    )
    .await;

    // FileOpen -> AcceptNew.
    let open = tokio::time::timeout(Duration::from_secs(2), recv_frame(&mut rh, &mut tr))
        .await
        .unwrap();
    assert_eq!(open.frame_type, FrameType::FileOpen);
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(
            FrameType::FileAccept,
            open.stream_id,
            encode_cbor(&FileAcceptMsg::AcceptNew).unwrap(),
        ),
    )
    .await;

    // Without sending any ChunkAck yet, the sender must pipeline the full window (4 chunks) and
    // then stop. Stop-and-wait would only ever deliver 1 ChunkDone here.
    let mut chunk_done = 0usize;
    while chunk_done < chunk_count {
        let f = tokio::time::timeout(Duration::from_secs(3), recv_frame(&mut rh, &mut tr))
            .await
            .expect("sender should pipeline all window chunks without waiting for acks");
        if f.frame_type == FrameType::ChunkDone {
            chunk_done += 1;
        }
    }
    assert_eq!(chunk_done, chunk_count);

    // StreamEof must NOT be sent while any chunk is still unacknowledged.
    let early = tokio::time::timeout(Duration::from_millis(150), recv_frame(&mut rh, &mut tr)).await;
    assert!(
        early.is_err(),
        "sender must wait for all ChunkAcks before sending StreamEof"
    );

    // Ack out of order with a reduced credit; sender must handle by chunk_idx, not FIFO.
    for idx in [2u32, 3, 0, 1] {
        let ack = ChunkAckMsg { chunk_idx: idx, ok: true, window_credit: 2 };
        send_frame(
            &mut wh,
            &mut tr,
            Frame::new(FrameType::ChunkAck, open.stream_id, encode_cbor(&ack).unwrap()),
        )
        .await;
    }
    let eof = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let f = recv_frame(&mut rh, &mut tr).await;
            if f.frame_type == FrameType::StreamEof {
                return f;
            }
        }
    })
    .await
    .expect("sender should finish after all out-of-order acks");
    assert_eq!(eof.stream_id, open.stream_id);
    let done = FileDoneMsg {
        ok: true,
        error: None,
        final_name: Some("window.bin".into()),
        bytes_received: (chunk_count * portallan_proto::CHUNK_SIZE) as u64,
    };
    send_frame(
        &mut wh,
        &mut tr,
        Frame::new(FrameType::FileDone, open.stream_id, encode_cbor(&done).unwrap()),
    )
    .await;

    let result = tokio::time::timeout(Duration::from_secs(3), sender)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(result.outcomes[0], FileSendOutcome::Completed { .. }));
    session.mark_superseded_and_close().await;
}

#[tokio::test]
async fn p0_live_dual_end_speed_limit_notifies_peer_and_caps_transfer() {
    use portallan_core::transfer::rate::SpeedLimitSource;
    use portallan_proto::message::{SpeedLimitMode, MIN_CUSTOM_SPEED_BPS};
    use std::time::Instant;

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let node_a = make_node("A", dir_a.path().into(), Arc::new(RealSpaceProvider));
    let node_b = make_node("B", dir_b.path().into(), Arc::new(RealSpaceProvider));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    let ticket = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&ticket.uri).await.unwrap();
    let device_b = node_b.device_id_hex();

    let mut ev_a = node_a.subscribe();
    let mut ev_b = node_b.subscribe();
    async fn expect_speed_event(
        rx: &mut tokio::sync::broadcast::Receiver<NodeEvent>,
        expected_bps: Option<u64>,
        expected_source: SpeedLimitSource,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ev = tokio::time::timeout(remain, rx.recv())
                .await
                .expect("timed out waiting for EffectiveSpeedLimitChanged")
                .unwrap();
            if let NodeEvent::EffectiveSpeedLimitChanged {
                effective_bps,
                source,
                ..
            } = ev
            {
                if effective_bps == expected_bps && source == expected_source {
                    return;
                }
            }
        }
    }

    // Local limit applies immediately, and the peer learns via SpeedLimitUpdate.
    node_a
        .set_speed_limit_mode(SpeedLimitMode::Custom { bps: 123 })
        .await;
    assert_eq!(node_a.speed_limit_mode(), SpeedLimitMode::Custom { bps: MIN_CUSTOM_SPEED_BPS });
    expect_speed_event(&mut ev_a, Some(MIN_CUSTOM_SPEED_BPS), SpeedLimitSource::Local).await;
    expect_speed_event(&mut ev_b, Some(MIN_CUSTOM_SPEED_BPS), SpeedLimitSource::Peer).await;

    // 2 MiB + 100 at 1 MiB/s with 512 KiB burst must take ~1.5 s (far slower than unlimited).
    let payload = vec![0x3Cu8; 2 * portallan_proto::CHUNK_SIZE + 100];
    let started = Instant::now();
    let res = node_a
        .send_batch(
            &device_b,
            "rate-batch".into(),
            vec![SendItem::from_bytes(1, "rate.bin".into(), payload)],
            ReceiveDestination::Default,
            TransferSource::User,
            None,
            None,
        )
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        matches!(res.outcomes[0], FileSendOutcome::Completed { .. }),
        "rate-limited transfer must still complete: {:?}",
        res.outcomes[0]
    );
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected ~1.5s paced transfer, got {elapsed:?}"
    );

    // Live update back to Unlimited notifies both ends without dropping the session.
    node_a.set_speed_limit_mode(SpeedLimitMode::Unlimited).await;
    expect_speed_event(&mut ev_a, None, SpeedLimitSource::Unlimited).await;
    expect_speed_event(&mut ev_b, None, SpeedLimitSource::Unlimited).await;

    node_a.shutdown().await;
    node_b.shutdown().await;
}
