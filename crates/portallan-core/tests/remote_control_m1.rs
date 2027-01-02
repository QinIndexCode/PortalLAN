use portallan_core::remote::RemoteInputExecutor;
use portallan_core::storage::{
    db::{PairedDeviceRecord, ReceivePolicy, StateDb},
    LocalFsReceiveStorage, RealSpaceProvider,
};
use portallan_core::transfer::record_io::{
    read_handshake_msg, read_raw_record, write_handshake_mode, write_handshake_msg,
    write_raw_record,
};
use portallan_core::transfer::FileSendOutcome;
use portallan_core::{CoreError, NodeConfig, NodeEvent, PortalNode, SendItem};
use portallan_crypto::noise::NoiseHandshake;
use portallan_crypto::DeviceIdentity;
use portallan_proto::frame::{Frame, FrameType};
use portallan_proto::message::{
    encode_cbor, DeviceKind, PointerButtonAction, ReceiveDestination, RemoteCommand,
    RemoteControlCaps, RemoteErrorCode, RemotePointerMsg, RemoteScope, TransferSource,
};
use portallan_proto::HandshakeMode;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct RecordingExecutor {
    caps: RemoteControlCaps,
    cmds: Mutex<Vec<RemoteCommand>>,
    pointers: Mutex<Vec<RemotePointerMsg>>,
    releases: AtomicU32,
    held_buttons: AtomicI32,
}

impl RecordingExecutor {
    fn all() -> Arc<Self> {
        Arc::new(Self {
            caps: RemoteControlCaps::all(),
            ..Default::default()
        })
    }

    fn cmd_count(&self) -> usize {
        self.cmds.lock().unwrap().len()
    }

    fn pointer_count(&self) -> usize {
        self.pointers.lock().unwrap().len()
    }

    fn releases(&self) -> u32 {
        self.releases.load(Ordering::SeqCst)
    }

    fn held(&self) -> i32 {
        self.held_buttons.load(Ordering::SeqCst)
    }
}

impl RemoteInputExecutor for RecordingExecutor {
    fn capabilities(&self) -> RemoteControlCaps {
        self.caps
    }

    fn execute_cmd(&self, cmd: RemoteCommand) -> Result<(), RemoteErrorCode> {
        self.cmds.lock().unwrap().push(cmd);
        Ok(())
    }

    fn apply_pointer(&self, event: RemotePointerMsg) -> Result<(), RemoteErrorCode> {
        match event.button {
            Some(PointerButtonAction::LeftDown) => self.held_buttons.store(1, Ordering::SeqCst),
            Some(
                PointerButtonAction::LeftUp
                | PointerButtonAction::ReleaseAll,
            ) => self.held_buttons.store(0, Ordering::SeqCst),
            _ => {}
        }
        self.pointers.lock().unwrap().push(event);
        Ok(())
    }

    fn release_all_held(&self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
        self.held_buttons.store(0, Ordering::SeqCst);
    }
}

fn make_node(name: &str, dir: &std::path::Path, exec: Option<Arc<RecordingExecutor>>) -> PortalNode {
    let storage = Arc::new(
        LocalFsReceiveStorage::with_space_provider(dir.to_path_buf(), Arc::new(RealSpaceProvider))
            .unwrap(),
    );
    let vault = Arc::new(portallan_crypto::MemoryVault::default());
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
    let node = PortalNode::new(cfg, vault, db, storage).unwrap();
    if let Some(e) = exec {
        let dyn_exec: Arc<dyn RemoteInputExecutor> = e;
        node.set_remote_executor(dyn_exec);
    }
    node
}

async fn wait_until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if f().await {
            return;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn pair_via_qr(a: &PortalNode, b: &PortalNode, addr_b: SocketAddr) {
    let ticket = b
        .create_qr_pairing(Some(vec![addr_b.ip()]), 60)
        .await
        .unwrap();
    let rec = a.pair_via_qr(&ticket.uri).await.unwrap();
    assert_eq!(rec.device_id, b.device_id_hex());
}

async fn wait_caps(a: &PortalNode, b_id: &str) {
    wait_until("a sees b remote caps", || async {
        a.get_peer_remote_caps(b_id).await.is_some()
    })
    .await;
}

fn pointer(button: Option<PointerButtonAction>, dx: i16, dy: i16) -> RemotePointerMsg {
    RemotePointerMsg {
        seq: 0,
        dx,
        dy,
        scroll_x: 0,
        scroll_y: 0,
        button,
    }
}

struct LegacyHello {
    proto_version: u8,
    device_name: String,
    device_kind: DeviceKind,
    chunk_size: u32,
    slice_size: u32,
    max_inflight_streams: u16,
    supports_resume: bool,
    supports_dedup: bool,
    supports_padding: bool,
    listen_port: u16,
}

impl serde::Serialize for LegacyHello {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("HelloMsg", 10)?;
        s.serialize_field("proto_version", &self.proto_version)?;
        s.serialize_field("device_name", &self.device_name)?;
        s.serialize_field("device_kind", &self.device_kind)?;
        s.serialize_field("chunk_size", &self.chunk_size)?;
        s.serialize_field("slice_size", &self.slice_size)?;
        s.serialize_field("max_inflight_streams", &self.max_inflight_streams)?;
        s.serialize_field("supports_resume", &self.supports_resume)?;
        s.serialize_field("supports_dedup", &self.supports_dedup)?;
        s.serialize_field("supports_padding", &self.supports_padding)?;
        s.serialize_field("listen_port", &self.listen_port)?;
        s.end()
    }
}

#[tokio::test]
async fn remote_legacy_peer_receives_no_remote_frames_and_calls_report_unsupported() {
    let dir_b = tempfile::tempdir().unwrap();
    let exec_b = RecordingExecutor::all();
    let node_b = make_node("B", dir_b.path(), Some(exec_b.clone()));
    let addr_b = node_b.start().await.unwrap();

    // Raw v1.2-style peer: paired + policy enabled on B, but Hello omits remote support fields.
    let raw_id = DeviceIdentity::generate().unwrap();
    let raw_hex = raw_id.device_id_hex();
    node_b
        .db()
        .upsert_paired_device(&PairedDeviceRecord {
            device_id: raw_hex.clone(),
            static_pk: *raw_id.static_pk(),
            alias: "OldPeer".into(),
            device_kind: DeviceKind::Windows,
            last_addr: None,
            last_seen_unix: 0,
            receive_policy: ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: 0,
            remote_control_allowed: true,
            remote_control_scopes: RemoteScope::all().to_vec(),
        })
        .unwrap();

    let mut tcp = tokio::net::TcpStream::connect(addr_b).await.unwrap();
    write_handshake_mode(&mut tcp, HandshakeMode::NoiseIK).await.unwrap();
    let mut hs = NoiseHandshake::new_ik_initiator(&raw_id, &node_b.static_pk()).unwrap();
    write_handshake_msg(&mut tcp, &hs.write_message(&[]).unwrap())
        .await
        .unwrap();
    let m2 = read_handshake_msg(&mut tcp).await.unwrap();
    hs.read_message(&m2).unwrap();
    let (mut tr, _, _) = hs.into_transport().unwrap();
    let (mut rh, mut wh) = tcp.into_split();

    let send_raw = |f: Frame, tr: &mut portallan_crypto::noise::NoiseTransport| {
        let ct = tr.encrypt(&f.encode().unwrap()).unwrap();
        ct
    };
    // Confirm frame (Ping) then legacy Hello.
    let ct = send_raw(Frame::new(FrameType::Ping, 0, Vec::new()), &mut tr);
    write_raw_record(&mut wh, &ct).await.unwrap();
    let hello = LegacyHello {
        proto_version: 1,
        device_name: "OldPeer".into(),
        device_kind: DeviceKind::Windows,
        chunk_size: 1_048_576,
        slice_size: 32_768,
        max_inflight_streams: 16,
        supports_resume: true,
        supports_dedup: true,
        supports_padding: false,
        listen_port: 0,
    };
    let hello_frame = Frame::new(
        FrameType::Hello,
        0,
        encode_cbor(&hello).unwrap(),
    );
    let ct = send_raw(hello_frame, &mut tr);
    write_raw_record(&mut wh, &ct).await.unwrap();

    wait_until("raw peer session online", || async {
        node_b.is_peer_online(&raw_hex).await
    })
    .await;

    // Read Pong + Hello reply, then verify B's reply Hello doesn't matter; more importantly
    // B must refuse outbound remote calls (no 0x41..=0x44 emitted) despite allowing the peer.
    let mut seen = Vec::new();
    for _ in 0..2 {
        let ct = tokio::time::timeout(Duration::from_secs(3), read_raw_record(&mut rh))
            .await
            .unwrap()
            .unwrap();
        let f = Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap();
        seen.push(f.frame_type);
    }
    assert!(seen.contains(&FrameType::Pong));
    assert!(seen.contains(&FrameType::Hello));

    let err = node_b
        .send_remote_cmd(&raw_hex, RemoteCommand::MediaPlayPause)
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::RemoteNotSupported), "got {err:?}");
    let err = node_b
        .send_remote_pointer(
            &raw_hex,
            pointer(Some(PointerButtonAction::LeftClick), 0, 0),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::RemoteNotSupported), "got {err:?}");

    // Drain any frames briefly and assert no remote-control frame type was ever sent.
    let deadline = Instant::now() + Duration::from_millis(350);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, read_raw_record(&mut rh)).await {
            Ok(Ok(ct)) => {
                let f = Frame::decode(&tr.decrypt(&ct).unwrap()).unwrap();
                assert!(
                    !matches!(
                        f.frame_type,
                        FrameType::RemoteGrant
                            | FrameType::RemoteCmd
                            | FrameType::RemotePointer
                            | FrameType::RemoteAck
                    ),
                    "sent remote frame {:?} to legacy peer",
                    f.frame_type
                );
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert_eq!(exec_b.cmd_count(), 0);

    node_b.shutdown().await;
}

#[tokio::test]
async fn remote_policy_scopes_audit_and_high_risk_commands() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let exec_a = RecordingExecutor::all();
    let exec_b = RecordingExecutor::all();
    let node_a = make_node("A", dir_a.path(), Some(exec_a.clone()));
    let node_b = make_node("B", dir_b.path(), Some(exec_b.clone()));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    pair_via_qr(&node_a, &node_b, addr_b).await;
    let a_id = node_a.device_id_hex();
    let b_id = node_b.device_id_hex();
    wait_caps(&node_a, &b_id).await;
    wait_caps(&node_b, &a_id).await;

    // Default policy off: commands are denied with Unauthorized and executor untouched.
    let ack = node_a
        .send_remote_cmd(&b_id, RemoteCommand::MediaPlayPause)
        .await
        .unwrap();
    assert!(!ack.ok);
    assert_eq!(ack.error_code, Some(RemoteErrorCode::Unauthorized));
    assert_eq!(exec_b.cmd_count(), 0);
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(exec_b.pointer_count(), 0);
    assert_eq!(exec_b.held(), 0);

    // Grant only Media scope -> media works, presentation denied.
    node_b
        .set_peer_remote_control(&a_id, true, &[RemoteScope::Media])
        .await
        .unwrap();
    wait_until("peer grant media", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed && g.scopes == vec![RemoteScope::Media] && g.session_active)
    })
    .await;
    // Media grant does not include Pointer scope: pointer must still be rejected.
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftClick), 0, 0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(exec_b.pointer_count(), 0);
    let ack = node_a
        .send_remote_cmd(&b_id, RemoteCommand::VolumeUp)
        .await
        .unwrap();
    assert!(ack.ok, "ack: {ack:?}");
    assert_eq!(exec_b.cmd_count(), 1);
    let ack = node_a
        .send_remote_cmd(&b_id, RemoteCommand::KeyEsc)
        .await
        .unwrap();
    assert!(!ack.ok);
    assert_eq!(ack.error_code, Some(RemoteErrorCode::Unauthorized));
    assert_eq!(exec_b.cmd_count(), 1);

    // Grant all scopes -> high-risk commands execute and are audited.
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("peer grant all", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed && g.scopes.len() == 4)
    })
    .await;
    for cmd in [RemoteCommand::LockWorkStation, RemoteCommand::ScreenOff] {
        let ack = node_a.send_remote_cmd(&b_id, cmd).await.unwrap();
        assert!(ack.ok, "cmd {cmd:?} ack: {ack:?}");
    }
    assert_eq!(exec_b.cmd_count(), 3);

    let logs = node_b.db().list_audit_logs(500).unwrap();
    for cmd in ["lock_work_station", "screen_off"] {
        assert!(
            logs.iter().any(|r| r.target_device.as_deref() == Some(a_id.as_str())
                && r.tool_name == "remote_cmd"
                && r.path_or_item.as_deref() == Some(cmd)
                && r.outcome == "ok"),
            "missing audit row for {cmd}: {logs:?}"
        );
    }
    assert!(logs.iter().any(|r| r.tool_name == "remote_grant"));
    assert!(logs.iter().any(|r| r.tool_name == "remote_session_start"));

    // Pointer activity works but never adds SQLite audit rows.
    let audit_before = logs.len();
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftClick), 0, 0))
        .await
        .unwrap();
    wait_until("pointer delivered", || async { exec_b.pointer_count() >= 1 }).await;
    for _ in 0..200 {
        node_a
            .send_remote_pointer(&b_id, pointer(None, 1, -1))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(exec_b.pointer_count() >= 2);
    assert_eq!(
        node_b.db().list_audit_logs(500).unwrap().len(),
        audit_before,
        "pointer traffic must not write SQLite audit rows"
    );

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn remote_revocation_disconnect_and_supersede_release_held_inputs() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let exec_a = RecordingExecutor::all();
    let exec_b = RecordingExecutor::all();
    let node_a = make_node("A", dir_a.path(), Some(exec_a));
    let node_b = make_node("B", dir_b.path(), Some(exec_b.clone()));
    let addr_b = node_b.start().await.unwrap();
    let addr_a = node_a.start().await.unwrap();
    pair_via_qr(&node_a, &node_b, addr_b).await;
    let a_id = node_a.device_id_hex();
    let b_id = node_b.device_id_hex();
    wait_caps(&node_a, &b_id).await;
    wait_caps(&node_b, &a_id).await;
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("grant all", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed)
    })
    .await;

    // Press LeftDown, then revoke -> executor must release held state and notify peer.
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    wait_until("left down applied", || async {
        exec_b.pointer_count() == 1 && exec_b.held() == 1
    })
    .await;
    let releases_before = exec_b.releases();
    node_b
        .set_peer_remote_control(&a_id, false, &[])
        .await
        .unwrap();
    assert_eq!(exec_b.held(), 0);
    assert!(exec_b.releases() > releases_before);
    wait_until("peer grant revoked", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| !g.allowed && !g.session_active)
    })
    .await;
    // Further unauthorized button input must not reach executor or re-press anything.
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(exec_b.pointer_count(), 1);
    assert_eq!(exec_b.held(), 0);

    // Re-enable, press again, then disconnect -> teardown releases held state.
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("grant re-enabled", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed)
    })
    .await;
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    wait_until("second left down", || async {
        exec_b.pointer_count() == 2 && exec_b.held() == 1
    })
    .await;
    let releases_before_disconnect = exec_b.releases();
    node_b.disconnect_peer(&a_id).await;
    assert_eq!(exec_b.held(), 0);
    assert!(exec_b.releases() > releases_before_disconnect);
    wait_until("both offline", || async {
        !node_a.is_peer_online(&b_id).await && !node_b.is_peer_online(&a_id).await
    })
    .await;

    // Reconnect and press again, then supersede B's old session with a fresh pairing.
    node_a.connect_paired(&b_id, Some(addr_b)).await.unwrap();
    wait_caps(&node_a, &b_id).await;
    wait_until("grant after reconnect", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed)
    })
    .await;
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    wait_until("third left down", || async {
        exec_b.pointer_count() == 3 && exec_b.held() == 1
    })
    .await;
    let releases_before_supersede = exec_b.releases();
    let ticket = node_b
        .create_qr_pairing(Some(vec![addr_a.ip()]), 60)
        .await
        .unwrap();
    let rec = node_a.pair_via_qr(&ticket.uri).await.unwrap();
    assert_eq!(rec.device_id, b_id);
    wait_until("superseded session releases held", || async {
        exec_b.held() == 0 && exec_b.releases() > releases_before_supersede
    })
    .await;

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn remote_scope_removal_and_emergency_stop_release_and_persist_revocation() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let exec_a = RecordingExecutor::all();
    let exec_b = RecordingExecutor::all();
    let node_a = make_node("A", dir_a.path(), Some(exec_a));
    let node_b = make_node("B", dir_b.path(), Some(exec_b.clone()));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    pair_via_qr(&node_a, &node_b, addr_b).await;
    let a_id = node_a.device_id_hex();
    let b_id = node_b.device_id_hex();
    wait_caps(&node_a, &b_id).await;
    wait_caps(&node_b, &a_id).await;
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("grant all", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed)
    })
    .await;

    // Hold LeftDown, then shrink policy to Media (allowed stays true, Pointer scope removed).
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    wait_until("left down", || async {
        exec_b.pointer_count() == 1 && exec_b.held() == 1
    })
    .await;
    let releases_before = exec_b.releases();
    node_b
        .set_peer_remote_control(&a_id, true, &[RemoteScope::Media])
        .await
        .unwrap();
    assert_eq!(exec_b.held(), 0, "removing pointer scope must release held input");
    assert!(exec_b.releases() > releases_before);
    wait_until("peer grant shrunk", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed && g.scopes == vec![RemoteScope::Media])
    })
    .await;

    // Re-grant all, hold again, then emergency stop must release, clear persisted DB grants,
    // reject subsequent commands, and survive re-enabling a single peer only.
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("grant re-all", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed && g.scopes.len() == 4)
    })
    .await;
    node_a
        .send_remote_pointer(&b_id, pointer(Some(PointerButtonAction::LeftDown), 0, 0))
        .await
        .unwrap();
    wait_until("second left down", || async {
        exec_b.pointer_count() == 2 && exec_b.held() == 1
    })
    .await;
    let releases_before_stop = exec_b.releases();
    node_b.emergency_stop_remote_control().await;
    assert_eq!(exec_b.held(), 0);
    assert!(exec_b.releases() > releases_before_stop);
    let rec = node_b.db().get_paired_device(&a_id).unwrap().unwrap();
    assert!(!rec.remote_control_allowed);
    assert!(rec.remote_control_scopes.is_empty());
    wait_until("peer grant denied after emergency", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| !g.allowed && !g.session_active)
    })
    .await;
    let cmds_before = exec_b.cmd_count();
    let ack = node_a
        .send_remote_cmd(&b_id, RemoteCommand::MediaPlayPause)
        .await
        .unwrap();
    assert!(!ack.ok);
    assert_eq!(ack.error_code, Some(RemoteErrorCode::Unauthorized));
    assert_eq!(exec_b.cmd_count(), cmds_before);
    // Emergency stop also blocks the runtime switch even if a new session appears; granting this
    // peer again is the explicit re-enable and only re-enables this peer's policy.
    node_b
        .set_peer_remote_control(&a_id, true, &[RemoteScope::Media])
        .await
        .unwrap();
    wait_until("grant after emergency re-enable", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed && g.scopes == vec![RemoteScope::Media])
    })
    .await;
    let ack = node_a
        .send_remote_cmd(&b_id, RemoteCommand::MediaPlayPause)
        .await
        .unwrap();
    assert!(ack.ok);

    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test]
async fn remote_pointer_flood_does_not_starve_file_transfer_or_audit() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let exec_a = RecordingExecutor::all();
    let exec_b = RecordingExecutor::all();
    let node_a = make_node("A", dir_a.path(), Some(exec_a));
    let node_b = make_node("B", dir_b.path(), Some(exec_b.clone()));
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    pair_via_qr(&node_a, &node_b, addr_b).await;
    let a_id = node_a.device_id_hex();
    let b_id = node_b.device_id_hex();
    wait_caps(&node_a, &b_id).await;
    wait_caps(&node_b, &a_id).await;
    node_b
        .set_peer_remote_control(&a_id, true, &RemoteScope::all())
        .await
        .unwrap();
    wait_until("grant all", || async {
        node_a
            .get_peer_remote_grant(&b_id)
            .await
            .is_some_and(|g| g.allowed)
    })
    .await;
    // Drain events that were queued before the audit baseline.
    let mut ev_b = node_b.subscribe();
    while ev_b.try_recv().is_ok() {}
    let audit_before = node_b.db().list_audit_logs(500).unwrap().len();

    let payload = vec![0x5Au8; 2 * 1024 * 1024 + 77];
    let flood = async {
        for i in 0..500u32 {
            node_a
                .send_remote_pointer(&b_id, pointer(None, 1, 1))
                .await
                .unwrap();
            if i == 250 {
                node_a.force_rekey(&b_id).await.unwrap();
            }
        }
    };
    let transfer = node_a.send_batch(
        &b_id,
        "remote-flood".into(),
        vec![SendItem::from_bytes(1, "flood.bin".into(), payload)],
        ReceiveDestination::Default,
        TransferSource::User,
        None,
        None,
    );
    let (_, batch) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(flood, transfer)
    })
    .await
    .expect("file transfer / pointer flood timed out (control lane starved?)");
    let batch = batch.unwrap();
    assert!(
        matches!(batch.outcomes.first(), Some(FileSendOutcome::Completed { .. })),
        "unexpected transfer outcomes: {:?}",
        batch.outcomes
    );
    assert!(dir_b.path().join("flood.bin").exists());
    wait_until("coalesced pointer frames delivered", || async {
        exec_b.pointer_count() >= 1
    })
    .await;
    assert!(
        node_b.db().list_audit_logs(500).unwrap().len() == audit_before,
        "pointer flood must not add audit rows"
    );

    // Activity events correspond to throttled pointer frames, not one per raw call.
    let mut activity = 0usize;
    while let Ok(ev) = ev_b.try_recv() {
        if matches!(ev, NodeEvent::RemoteControlActivity { .. }) {
            activity += 1;
        }
    }
    assert!(
        activity <= exec_b.pointer_count(),
        "pointer activity events should not exceed delivered frames"
    );

    node_a.shutdown().await;
    node_b.shutdown().await;
}
