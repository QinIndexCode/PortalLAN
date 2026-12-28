use portallan_core::net::discovery::StealthDiscovery;
use portallan_core::storage::{
    db::StateDb, paths::default_receive_root, paths::validate_receive_root,
    LocalFsReceiveStorage, RealSpaceProvider, SpaceProvider, StorageError, VolumeSpaceInfo, GIB,
    MIB,
};
use portallan_core::transfer::FileSendOutcome;
use portallan_core::{
    CoreError, NodeConfig, NodeEvent, PortalNode, QrPayload, SendItem,
};
use portallan_crypto::hash::blake3_digest;
use portallan_crypto::MemoryVault;
use portallan_proto::message::{DeviceKind, ReceiveDestination, RejectReason, TransferSource};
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

    // 3.2 MiB synthetic data (> 3 full 1 MiB chunks).
    let payload: Vec<u8> = (0..(3 * 1024 * 1024 + 200_000))
        .map(|i| (i * 31 % 251) as u8)
        .collect();
    let expected_digest = blake3_digest(&payload);

    let tripped = Arc::new(AtomicBool::new(false));
    let tripped_hook = tripped.clone();
    // Fault hook aborts inside chunk 2 (chunks 0 and 1 already committed and flushed!).
    let hook = Arc::new(move |_fid: u32, chunk_idx: u32, _off: u32| -> bool {
        if chunk_idx == 2 {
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
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Staging `.part` + `.resume` must exist inside `.portallan-tmp/`.
    let tmp = dir_b.path().join(".portallan-tmp");
    assert!(tmp.join("resume-batch-1-7.part").exists());
    assert!(tmp.join("resume-batch-1-7.resume").exists());

    // Reconnect via Noise_IK and resume the same batch/file.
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
    assert!(!tmp.join("resume-batch-1-7.part").exists());
    assert!(!tmp.join("resume-batch-1-7.resume").exists());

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
