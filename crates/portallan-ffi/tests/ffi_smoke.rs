use portallan_ffi::{
    AndroidKeystoreBridge, AndroidSpaceBridge, ByteStreamReader, FfiError, FfiSpaceInfo,
    PortalLanClient, SasConfirmCallback,
};
use std::sync::{Arc, Mutex};

struct MemKeystore(Arc<Mutex<Option<Vec<u8>>>>);
impl AndroidKeystoreBridge for MemKeystore {
    fn load_wrapped_vault(&self) -> Result<Option<Vec<u8>>, FfiError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save_wrapped_vault(&self, data: Vec<u8>) -> Result<(), FfiError> {
        *self.0.lock().unwrap() = Some(data);
        Ok(())
    }
}

struct FailingKeystore;
impl AndroidKeystoreBridge for FailingKeystore {
    fn load_wrapped_vault(&self) -> Result<Option<Vec<u8>>, FfiError> {
        Err(FfiError::Core {
            msg: "vault corrupted".into(),
        })
    }
    fn save_wrapped_vault(&self, _data: Vec<u8>) -> Result<(), FfiError> {
        Ok(())
    }
}

struct FixedSas(bool);
impl SasConfirmCallback for FixedSas {
    fn confirm_sas(&self, sas_code: String, _peer_label: String) -> bool {
        assert_eq!(sas_code.len(), 7);
        assert_eq!(&sas_code[3..4], "-");
        self.0
    }
}

struct FakeSpace;
impl AndroidSpaceBridge for FakeSpace {
    fn query_space(&self, _path: String) -> FfiSpaceInfo {
        FfiSpaceInfo {
            volume_key: "internal".into(),
            total_bytes: 128 * 1024 * 1024 * 1024,
            available_bytes: 32 * 1024 * 1024 * 1024,
            is_system_volume: true,
        }
    }
}

struct MemStreamReader {
    data: Vec<u8>,
    pos: Mutex<usize>,
}
impl ByteStreamReader for MemStreamReader {
    fn read_chunk(&self, max_len: u32) -> Result<Vec<u8>, FfiError> {
        let mut p = self.pos.lock().unwrap();
        if *p >= self.data.len() {
            return Ok(Vec::new());
        }
        let end = (*p + max_len as usize).min(self.data.len());
        let out = self.data[*p..end].to_vec();
        *p = end;
        Ok(out)
    }
}

#[test]
fn ffi_client_pairing_stream_and_local_mcp() {
    let cfg_a = tempfile::tempdir().unwrap();
    let recv_a = tempfile::tempdir().unwrap();
    let cfg_b = tempfile::tempdir().unwrap();
    let recv_b = tempfile::tempdir().unwrap();

    let a = PortalLanClient::new(
        "Android-A".into(),
        cfg_a.path().display().to_string(),
        recv_a.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();
    let b = PortalLanClient::new(
        "PC-B".into(),
        cfg_b.path().display().to_string(),
        recv_b.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();

    a.start().unwrap();
    b.start().unwrap();

    let qr = b
        .create_qr_pairing(vec!["127.0.0.1".into()], 60)
        .unwrap();
    let paired = a.pair_via_qr(qr.uri).unwrap();
    assert_eq!(paired.device_id, b.device_id());

    // Unknown-length callback stream sent to PC Agent Inbox!
    let payload: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
    let res = a
        .send_byte_stream(
            b.device_id(),
            "camera_share.bin".into(),
            None,
            Box::new(MemStreamReader {
                data: payload.clone(),
                pos: Mutex::new(0),
            }),
            "agent_inbox".into(),
        )
        .unwrap();
    assert_eq!(res.completed_count, 1);
    assert_eq!(res.failed_count, 0);
    assert_eq!(
        std::fs::read(recv_b.path().join("agent-inbox").join("camera_share.bin")).unwrap(),
        payload
    );

    // Space summary reflects 2% of 128 GiB clamped to [2 GiB, 5 GiB].
    let space = a.volume_space_summary().unwrap();
    assert!(space.watermark_bytes >= 2 * 1024 * 1024 * 1024);

    // Android optional local 127.0.0.1 MCP server starts and stops cleanly.
    let mcp = a.start_local_mcp(0, vec![]).unwrap();
    assert!(mcp.url.starts_with("http://127.0.0.1:"));
    a.stop_local_mcp();

    a.stop();
    b.stop();
}

#[test]
fn ffi_keystore_load_error_propagates() {
    let cfg = tempfile::tempdir().unwrap();
    let recv = tempfile::tempdir().unwrap();
    let res = PortalLanClient::new(
        "Android-Fail".into(),
        cfg.path().display().to_string(),
        recv.path().display().to_string(),
        0,
        0,
        false,
        Box::new(FailingKeystore),
        Box::new(FakeSpace),
        None,
    );
    let err = match res {
        Ok(_) => panic!("expected vault load error to propagate"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("vault corrupted"));
}

#[test]
fn ffi_interactive_sas_pairing_reject_and_accept() {
    let cfg_a = tempfile::tempdir().unwrap();
    let recv_a = tempfile::tempdir().unwrap();
    let cfg_b = tempfile::tempdir().unwrap();
    let recv_b = tempfile::tempdir().unwrap();

    let a = PortalLanClient::new(
        "Android-A".into(),
        cfg_a.path().display().to_string(),
        recv_a.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();
    let b = PortalLanClient::new(
        "PC-B".into(),
        cfg_b.path().display().to_string(),
        recv_b.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();

    a.start().unwrap();
    b.start().unwrap();
    b.set_sas_verifier(Some(Box::new(FixedSas(true))));
    b.open_pair_window(30);

    let target = format!("127.0.0.1:{}", b.local_port());
    assert!(a
        .pair_via_manual_sas_interactive(target.clone(), Box::new(FixedSas(false)))
        .is_err());
    assert!(a.list_paired_devices().unwrap().is_empty());

    let paired = a
        .pair_via_manual_sas_interactive(target, Box::new(FixedSas(true)))
        .unwrap();
    assert_eq!(paired.device_id, b.device_id());

    a.stop();
    b.stop();
}

#[test]
fn ffi_speed_limit_five_modes_and_invalid_kind() {
    use portallan_proto::message::MIN_CUSTOM_SPEED_BPS;

    let cfg = tempfile::tempdir().unwrap();
    let recv = tempfile::tempdir().unwrap();
    let client = PortalLanClient::new(
        "Android-Speed".into(),
        cfg.path().display().to_string(),
        recv.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();

    assert_eq!(client.get_speed_limit_mode().kind, "unlimited");
    assert_eq!(client.get_speed_limit_mode().custom_bps, None);

    let cases: [(&str, u64, Option<u64>); 5] = [
        ("unlimited", 0, None),
        ("auto", 0, None),
        ("balanced", 0, None),
        ("gentle", 0, None),
        ("custom", 15_000_000, Some(15_000_000)),
    ];
    for (kind, input_bps, expected_custom) in cases {
        let mode = client
            .set_speed_limit_mode(kind.to_string(), input_bps)
            .unwrap();
        assert_eq!(mode.kind, kind);
        assert_eq!(mode.custom_bps, expected_custom);
        let roundtrip = client.get_speed_limit_mode();
        assert_eq!(roundtrip.kind, kind);
        assert_eq!(roundtrip.custom_bps, expected_custom);
    }

    // Custom tiny value is clamped by the core to the 1 MiB/s floor.
    let clamped = client
        .set_speed_limit_mode("custom".into(), 123)
        .unwrap();
    assert_eq!(clamped.kind, "custom");
    assert_eq!(clamped.custom_bps, Some(MIN_CUSTOM_SPEED_BPS));

    // Unknown peer returns None.
    assert!(client.get_effective_speed_limit("no-such-peer".into()).is_none());

    let err = client
        .set_speed_limit_mode("turbo".into(), 0)
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("unsupported speed limit mode") && msg.contains("turbo"),
        "unexpected error: {msg}"
    );
    // Failed setter must not mutate the active mode.
    assert_eq!(client.get_speed_limit_mode().kind, "custom");
    assert_eq!(client.get_speed_limit_mode().custom_bps, Some(MIN_CUSTOM_SPEED_BPS));

    client.stop();
}

#[test]
fn ffi_remote_control_validation_and_offline_errors() {
    let cfg = tempfile::tempdir().unwrap();
    let recv = tempfile::tempdir().unwrap();
    let client = PortalLanClient::new(
        "Android-Remote".into(),
        cfg.path().display().to_string(),
        recv.path().display().to_string(),
        0,
        0,
        false,
        Box::new(MemKeystore(Arc::new(Mutex::new(None)))),
        Box::new(FakeSpace),
        None,
    )
    .unwrap();

    assert!(client.get_peer_remote_caps("no-such-peer".into()).is_none());

    // Unknown command/button kinds are rejected before any session work.
    let err = client
        .send_remote_cmd("no-such-peer".into(), "shell".into())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unsupported remote command") && err.contains("shell"),
        "unexpected error: {err}"
    );
    let err = client
        .send_remote_pointer(
            "no-such-peer".into(),
            0,
            0,
            0,
            0,
            Some("macro".into()),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unsupported pointer button") && err.contains("macro"),
        "unexpected error: {err}"
    );

    // Whitelisted values parse and then fail only because the peer is offline.
    let err = client
        .send_remote_cmd("no-such-peer".into(), "lock_work_station".into())
        .unwrap_err()
        .to_string();
    assert!(err.contains("peer offline"), "unexpected error: {err}");
    let err = client
        .send_remote_pointer(
            "no-such-peer".into(),
            1,
            -2,
            0,
            0,
            Some("release_all".into()),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("peer offline"), "unexpected error: {err}");
    // Empty button string is treated as no button.
    let err = client
        .send_remote_pointer("no-such-peer".into(), 0, 0, 0, 0, Some("".into()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("peer offline"), "unexpected error: {err}");

    client.stop();
}
