use async_trait::async_trait;
use portallan_core::storage::{db::StateDb, LocalFsReceiveStorage, RealSpaceProvider};
use portallan_core::{NodeConfig, PortalNode};
use portallan_crypto::MemoryVault;
use portallan_mcp::{
    matches_hard_blacklist, ConfirmCallback, ConfirmRequest, GuardPolicy, McpServer, McpState,
};
use portallan_proto::message::DeviceKind;
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct ToggleConfirm(Arc<AtomicBool>);

#[async_trait]
impl ConfirmCallback for ToggleConfirm {
    async fn confirm_send(&self, _req: ConfirmRequest) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

fn make_node(name: &str, recv_root: PathBuf) -> Arc<PortalNode> {
    let storage =
        Arc::new(LocalFsReceiveStorage::with_space_provider(recv_root, Arc::new(RealSpaceProvider)).unwrap());
    let cfg = NodeConfig {
        device_name: name.into(),
        device_kind: DeviceKind::Windows,
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        preferred_tcp_port: 0,
        enable_udp_discovery: false,
        udp_port: 0,
        guest_web_enabled: false,
    };
    Arc::new(PortalNode::new(cfg, Arc::new(MemoryVault::default()), StateDb::open_in_memory().unwrap(), storage).unwrap())
}

async fn http_post(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
    path: &str,
    accept: &str,
    body: &Value,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let payload = serde_json::to_string(body).unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: {accept}\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {o}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&payload);
    s.write_all(req.as_bytes()).await.unwrap();
    s.flush().await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    let status: u16 = resp
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let body_str = resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("").to_string();
    (status, body_str)
}

#[test]
fn hard_blacklist_blocks_sensitive_paths_and_own_config() {
    let cfg = Path::new(r"C:\Users\demo\AppData\Local\PortalLAN");
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\.ssh\id_ed25519"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\proj\.env"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\proj\.env.local"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\certs\server.pem"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\AppData\Local\Google\Chrome\User Data\Default\Login Data"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\AppData\Local\PortalLAN\vault.bin"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\Documents\notes.txt"), Some(cfg)).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_end_to_end_security_alias_progress_and_inbox() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let allowed_dir = tempfile::tempdir().unwrap();
    let sibling_dir = tempfile::tempdir().unwrap();

    // Put fake sensitive file INSIDE the whitelisted directory!
    std::fs::create_dir_all(allowed_dir.path().join(".ssh")).unwrap();
    let fake_key = allowed_dir.path().join(".ssh").join("id_rsa");
    std::fs::write(&fake_key, b"PRIVATE KEY").unwrap();
    let fake_env = allowed_dir.path().join(".env.prod");
    std::fs::write(&fake_env, b"SECRET=1").unwrap();
    let ok_file = allowed_dir.path().join("report.txt");
    std::fs::write(&ok_file, b"hello from mcp whitelist").unwrap();

    let outside_file = sibling_dir.path().join("outside.txt");
    std::fs::write(&outside_file, b"approved via popup").unwrap();

    // Own config secret file.
    let vault_file = cfg_dir.path().join("vault.bin");
    std::fs::write(&vault_file, b"dpapi").unwrap();

    // Start paired nodes A (sender / PC) and B (receiver / Phone).
    let node_a = make_node("PC", dir_a.path().into());
    let node_b = make_node("我的手机", dir_b.path().into());
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    let qr = node_b.create_qr_pairing(Some(vec![addr_b.ip()]), 60).await.unwrap();
    node_a.pair_via_qr(&qr.uri).await.unwrap();

    let allow_prompt = Arc::new(AtomicBool::new(false));
    let policy = GuardPolicy {
        whitelist: vec![allowed_dir.path().to_path_buf()],
        portallan_config_root: Some(cfg_dir.path().to_path_buf()),
        confirm_callback: Arc::new(ToggleConfirm(allow_prompt.clone())),
    };
    let mcp_state = McpState::new(node_a.clone(), policy);
    let mcp_json = cfg_dir.path().join("mcp.json");
    let handle = McpServer::start(mcp_state, mcp_json.clone(), Some(0))
        .await
        .unwrap();

    // 1. Auth & Origin defense.
    let init_req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
    let (st, _) = http_post(handle.addr, None, None, "/mcp", "application/json", &init_req).await;
    assert_eq!(st, 401);
    let (st, _) = http_post(handle.addr, Some("bad"), None, "/mcp", "application/json", &init_req).await;
    assert_eq!(st, 401);
    let (st, _) = http_post(
        handle.addr,
        Some(&handle.token),
        Some("https://evil.example"),
        "/mcp",
        "application/json",
        &init_req,
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = http_post(handle.addr, Some(&handle.token), None, "/other", "application/json", &init_req).await;
    assert_eq!(st, 404);

    // 2. Hard blacklist blocks `.ssh/id_rsa`, `.env.prod`, and `cfg_dir/vault.bin` even inside whitelist!
    for blocked in [&fake_key, &fake_env, &vault_file] {
        let req = json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"send_file","arguments":{"paths":[blocked.to_string_lossy()]}}
        });
        let (st, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &req).await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("blocked_sensitive_path"));
    }

    // 3. Outside whitelist denied when prompt returns false, allowed when prompt returns true.
    let out_req = json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"send_file","arguments":{"paths":[outside_file.to_string_lossy()]}}
    });
    let (_, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &out_req).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("denied_by_user"));

    allow_prompt.store(true, Ordering::SeqCst);
    let (_, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &out_req).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], false);
    assert_eq!(std::fs::read(dir_b.path().join("outside.txt")).unwrap(), b"approved via popup");

    // 4. Whitelisted send omitting target (single agent-allowed peer) + SSE progress notification stream!
    let sse_req = json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{
            "name":"send_file",
            "_meta":{"progressToken":"pt-1"},
            "arguments":{"paths":[ok_file.to_string_lossy()],"wait_ms":3000}
        }
    });
    let (st, sse_body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json, text/event-stream",
        &sse_req,
    )
    .await;
    assert_eq!(st, 200);
    assert!(sse_body.contains("notifications/progress"));
    assert!(sse_body.contains("\"completed\""));
    assert_eq!(std::fs::read(dir_b.path().join("report.txt")).unwrap(), b"hello from mcp whitelist");

    // 5. Agent inbox isolation: private file outside inbox invisible; file inside inbox readable; `..` blocked.
    std::fs::write(dir_a.path().join("private.txt"), b"private secret").unwrap();
    std::fs::write(dir_a.path().join("agent-inbox").join("note.md"), b"from phone agent").unwrap();

    let list_req = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_agent_inbox","arguments":{}}});
    let (_, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &list_req).await;
    assert!(body.contains("note.md"));
    assert!(!body.contains("private.txt"));

    let read_req = json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"note.md"}}});
    let (_, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &read_req).await;
    assert!(body.contains("from phone agent"));

    let trav_req = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"../private.txt"}}});
    let (_, body) = http_post(handle.addr, Some(&handle.token), None, "/mcp", "application/json", &trav_req).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // 6. Verify audit log recorded blacklist denials and allow events.
    let logs = node_a.db().list_audit_logs(20).unwrap();
    assert!(logs.iter().any(|l| l.decision == "deny_blacklist"));
    assert!(logs.iter().any(|l| l.decision == "allow_whitelist"));
    assert!(logs.iter().any(|l| l.decision == "allow_prompt"));

    // 7. Test `portallan-mcp-bridge` fast error on missing config & live forwarding!
    let bridge_bin = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug/portallan-mcp-bridge.exe");
    if bridge_bin.exists() {
        let missing_cfg = cfg_dir.path().join("nope.json");
        let mut child = Command::new(&bridge_bin)
            .arg("--config")
            .arg(&missing_cfg)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let stdin = child.stdin.as_mut().unwrap();
            writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let out_str = String::from_utf8_lossy(&output.stdout);
        assert!(out_str.contains("-32001"));
        assert!(out_str.contains("not running"));

        // Live forward through bridge.
        let mut child2 = Command::new(&bridge_bin)
            .arg("--config")
            .arg(&mcp_json)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        {
            use std::io::Write;
            let stdin = child2.stdin.as_mut().unwrap();
            writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
            writeln!(
                stdin,
                "{}",
                json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"list_paired_devices","arguments":{}}})
            )
            .unwrap();
        }
        let out2 = child2.wait_with_output().unwrap();
        let out2_str = String::from_utf8_lossy(&out2.stdout);
        assert!(out2_str.contains("portallan-mcp"));
        assert!(out2_str.contains("我的手机"));
    }

    handle.shutdown();
    assert!(!mcp_json.exists());
    node_a.shutdown().await;
    node_b.shutdown().await;
}
