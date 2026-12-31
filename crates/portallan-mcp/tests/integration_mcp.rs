use async_trait::async_trait;
use portallan_core::storage::{db::StateDb, LocalFsReceiveStorage, RealSpaceProvider};
use portallan_core::{NodeConfig, PortalNode};
use portallan_crypto::MemoryVault;
use portallan_mcp::{
    matches_hard_blacklist, normalize_path, ConfirmCallback, ConfirmRequest, GuardPolicy,
    McpConfigFile, McpServer, McpState,
};
use portallan_mcp::guard::is_blocked_device_path;
use portallan_mcp::inbox::{list_inbox_files_bounded, read_inbox_file};
use portallan_mcp::tools::MAX_SEND_FILES;
use portallan_proto::message::DeviceKind;
use serde_json::{json, Value};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct ToggleConfirm(Arc<AtomicBool>);

#[async_trait]
impl ConfirmCallback for ToggleConfirm {
    async fn confirm_send(&self, _req: ConfirmRequest) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

struct CountingSlowConfirm {
    calls: Arc<AtomicUsize>,
    delay: Duration,
    result: bool,
}

#[async_trait]
impl ConfirmCallback for CountingSlowConfirm {
    async fn confirm_send(&self, _req: ConfirmRequest) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.result
    }
}

fn make_node(name: &str, recv_root: PathBuf) -> Arc<PortalNode> {
    let storage = Arc::new(
        LocalFsReceiveStorage::with_space_provider(recv_root, Arc::new(RealSpaceProvider))
            .unwrap(),
    );
    let cfg = NodeConfig {
        device_name: name.into(),
        device_kind: DeviceKind::Windows,
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        preferred_tcp_port: 0,
        enable_udp_discovery: false,
        udp_port: 0,
        guest_web_enabled: false,
    };
    Arc::new(
        PortalNode::new(
            cfg,
            Arc::new(MemoryVault::default()),
            StateDb::open_in_memory().unwrap(),
            storage,
        )
        .unwrap(),
    )
}

fn locate_bridge_bin() -> PathBuf {
    let bin_name = if cfg!(windows) {
        "portallan-mcp-bridge.exe"
    } else {
        "portallan-mcp-bridge"
    };
    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(deps_dir) = cur_exe.parent() {
            if let Some(profile_dir) = deps_dir.parent() {
                let candidate = profile_dir.join(bin_name);
                if candidate.exists() {
                    return candidate;
                }
            }
        }
    }
    let fallback = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(bin_name);
    assert!(
        fallback.exists(),
        "portallan-mcp-bridge binary not found at {}; run `cargo build -p portallan-mcp-bridge` first",
        fallback.display()
    );
    fallback
}

async fn http_post(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
    path: &str,
    accept: &str,
    body: &Value,
) -> (u16, String) {
    let payload = serde_json::to_string(body).unwrap();
    http_post_raw(addr, token, origin, path, accept, &payload, None).await
}

async fn http_post_raw(
    addr: std::net::SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
    path: &str,
    accept: &str,
    payload: &str,
    override_content_length: Option<&str>,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let cl = override_content_length
        .map(str::to_string)
        .unwrap_or_else(|| payload.len().to_string());
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: {accept}\r\nContent-Length: {cl}\r\nConnection: close\r\n"
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {o}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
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
    let body_str = resp
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("")
        .to_string();
    (status, body_str)
}

#[test]
fn hard_blacklist_blocks_sensitive_paths_ads_and_device_namespaces() {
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
        Path::new(r"C:\Users\demo\AppData\Local\Google\Chrome\User Data\Local State"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\AppData\Roaming\Mozilla\Firefox\Profiles\abc\cookies.sqlite"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\.docker\config.json"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\infra\terraform.tfstate"),
        Some(cfg)
    )
    .is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\Users\demo\.ssh\id_dsa.bak"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(
        Path::new(r"C:\Users\demo\AppData\Local\PortalLAN\vault.bin"),
        Some(cfg)
    )
    .is_some());

    // NTFS ADS bypass attempts must be blocked.
    assert!(matches_hard_blacklist(Path::new(r"C:\allowed\secret.pem:stream"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\allowed\id_rsa:foo"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\allowed\.env:bak"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\allowed\.env.:$DATA"), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"C:\allowed\notes.txt:hidden"), Some(cfg)).is_some());

    // Extended/device prefix normalization checks.
    assert_eq!(
        normalize_path(Path::new(r"\\?\C:\Users\demo\notes.txt")),
        PathBuf::from(r"C:\Users\demo\notes.txt")
    );
    assert_eq!(
        normalize_path(Path::new(r"\\.\C:\Users\demo\notes.txt")),
        PathBuf::from(r"C:\Users\demo\notes.txt")
    );
    assert_eq!(
        normalize_path(Path::new(r"\\?\UNC\server\share\notes.txt")),
        PathBuf::from(r"\\server\share\notes.txt")
    );
    // Preserve raw Volume{GUID} and GLOBALROOT prefixes instead of corrupting into relative paths.
    let vol = r"\\?\Volume{12345678-1234-1234-1234-1234567890ab}\Windows\System32\config\SAM";
    assert_eq!(normalize_path(Path::new(vol)), PathBuf::from(vol));
    assert!(matches_hard_blacklist(Path::new(vol), Some(cfg)).is_some());
    let global = r"\\?\GLOBALROOT\Device\HarddiskVolume1\Windows\System32\config\SAM";
    assert_eq!(normalize_path(Path::new(global)), PathBuf::from(global));
    assert!(matches_hard_blacklist(Path::new(global), Some(cfg)).is_some());
    assert!(matches_hard_blacklist(Path::new(r"\\.\pipe\portallan"), Some(cfg)).is_some());
    assert!(is_blocked_device_path(Path::new("//?/GLOBALROOT/Device/HarddiskVolume1/SAM")));
    assert!(is_blocked_device_path(Path::new("//./pipe/portallan")));
    assert!(!is_blocked_device_path(Path::new(r"\\.\C:\Users\demo\notes.txt")));

    // PortalLAN secret filenames remain blacklisted even without config_root prefix match.
    assert!(matches_hard_blacklist(Path::new(r"D:\backup\vault.bin"), None).is_some());
    assert!(matches_hard_blacklist(Path::new(r"D:\backup\mcp.json"), None).is_some());
    assert!(matches_hard_blacklist(Path::new(r"D:\backup\portallan.db"), None).is_some());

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
    let qr = node_b
        .create_qr_pairing(Some(vec![addr_b.ip()]), 60)
        .await
        .unwrap();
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

    // 1. Auth, Origin, malformed Content-Length, and notification handling.
    let init_req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
    let (st, _) = http_post(handle.addr, None, None, "/mcp", "application/json", &init_req).await;
    assert_eq!(st, 401);
    let (st, _) = http_post(
        handle.addr,
        Some("bad"),
        None,
        "/mcp",
        "application/json",
        &init_req,
    )
    .await;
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
    let (st, _) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/other",
        "application/json",
        &init_req,
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = http_post_raw(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        "{}",
        Some("not-a-number"),
    )
    .await;
    assert_eq!(st, 400);
    // Unknown notification without `id` gets 202 Accepted, never -32601.
    let notif = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}});
    let (st, nbody) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &notif,
    )
    .await;
    assert_eq!(st, 202);
    assert!(nbody.is_empty());

    // 2. Hard blacklist blocks `.ssh/id_rsa`, `.env.prod`, and `cfg_dir/vault.bin` even inside whitelist!
    for blocked in [&fake_key, &fake_env, &vault_file] {
        let req = json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"send_file","arguments":{"paths":[blocked.to_string_lossy()]}}
        });
        let (st, body) = http_post(
            handle.addr,
            Some(&handle.token),
            None,
            "/mcp",
            "application/json",
            &req,
        )
        .await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("blocked_sensitive_path"));
    }

    // 2b. Invalid destination typo rejected instead of silently defaulting.
    let bad_dest = json!({
        "jsonrpc":"2.0","id":21,"method":"tools/call",
        "params":{"name":"send_file","arguments":{"paths":[ok_file.to_string_lossy()],"destination":"agent-inbox"}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &bad_dest,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("invalid 'destination'"));

    // 2c. Oversized send_text and send_file.note rejected cleanly WITHOUT killing live session!
    let huge_text = "A".repeat(70_000);
    let huge_text_req = json!({
        "jsonrpc":"2.0","id":22,"method":"tools/call",
        "params":{"name":"send_text","arguments":{"text":huge_text}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &huge_text_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("too large"));

    let huge_note_req = json!({
        "jsonrpc":"2.0","id":23,"method":"tools/call",
        "params":{"name":"send_file","arguments":{"paths":[ok_file.to_string_lossy()],"note":"N".repeat(70_000)}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &huge_note_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("too large"));

    // Verify peer session is still alive after oversized rejections.
    let small_text_req = json!({
        "jsonrpc":"2.0","id":24,"method":"tools/call",
        "params":{"name":"send_text","arguments":{"text":"still alive"}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &small_text_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], false);

    // 3. Outside whitelist denied when prompt returns false, allowed when prompt returns true.
    let out_req = json!({
        "jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"send_file","arguments":{"paths":[outside_file.to_string_lossy()]}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &out_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);
    assert!(v["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("denied_by_user"));

    allow_prompt.store(true, Ordering::SeqCst);
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &out_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], false);
    assert_eq!(
        std::fs::read(dir_b.path().join("outside.txt")).unwrap(),
        b"approved via popup"
    );

    // 4. Whitelisted send omitting target + SSE progress notification stream!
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
    assert_eq!(
        std::fs::read(dir_b.path().join("report.txt")).unwrap(),
        b"hello from mcp whitelist"
    );

    // 4b. cancel_transfer on already-completed task returns cancelling=false.
    let task_id = sse_body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|j| serde_json::from_str::<Value>(j).ok())
        .find_map(|v| {
            v["result"]["structuredContent"]["task_id"]
                .as_str()
                .map(str::to_string)
        })
        .expect("task_id missing in SSE final response");
    let cancel_done_req = json!({
        "jsonrpc":"2.0","id":41,"method":"tools/call",
        "params":{"name":"cancel_transfer","arguments":{"task_id":task_id}}
    });
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &cancel_done_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["structuredContent"]["cancelling"], false);
    assert_eq!(v["result"]["structuredContent"]["status"], "completed");

    // 5. Agent inbox isolation, large file capped read, multi-byte UTF-8 boundary, max_bytes=0, junction escape.
    std::fs::write(dir_a.path().join("private.txt"), b"private secret").unwrap();
    let inbox_dir = dir_a.path().join("agent-inbox");
    std::fs::write(inbox_dir.join("note.md"), b"from phone agent").unwrap();

    // 2 MiB file capped read (must not read full buffer into preview or reject).
    let big_file = inbox_dir.join("big.txt");
    let big_data = vec![b'X'; 2 * 1024 * 1024];
    std::fs::write(&big_file, &big_data).unwrap();
    let read_big = json!({"jsonrpc":"2.0","id":51,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"big.txt","max_bytes":64}}});
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &read_big,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], false);
    let sc = &v["result"]["structuredContent"];
    assert_eq!(sc["size_bytes"], 2 * 1024 * 1024);
    assert_eq!(sc["truncated"], true);
    assert_eq!(sc["is_text"], true);
    assert_eq!(sc["text_preview"].as_str().unwrap().len(), 64);

    // Multi-byte UTF-8 truncation boundary (5 bytes cuts inside second 3-byte Chinese char).
    std::fs::write(inbox_dir.join("zh.txt"), "中文测试".as_bytes()).unwrap();
    let read_zh = json!({"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"zh.txt","max_bytes":5}}});
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &read_zh,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], false);
    let sc = &v["result"]["structuredContent"];
    assert_eq!(sc["truncated"], true);
    assert_eq!(sc["is_text"], true);
    assert_eq!(sc["text_preview"], "中");

    // max_bytes == 0 rejected.
    let read_zero = json!({"jsonrpc":"2.0","id":53,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"note.md","max_bytes":0}}});
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &read_zero,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // NTFS directory junction escape inside agent-inbox must not leak listing or contents.
    #[cfg(windows)]
    {
        let secret_dir = sibling_dir.path().join("outside-secret-dir");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("top_secret.txt"), b"should not leak").unwrap();
        let junc_path = inbox_dir.join("evil-junction");
        let status = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &junc_path.to_string_lossy(),
                &secret_dir.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "failed to create NTFS junction for test");

        let list_req = json!({"jsonrpc":"2.0","id":54,"method":"tools/call","params":{"name":"list_agent_inbox","arguments":{}}});
        let (_, body) = http_post(
            handle.addr,
            Some(&handle.token),
            None,
            "/mcp",
            "application/json",
            &list_req,
        )
        .await;
        assert!(body.contains("note.md"));
        assert!(!body.contains("top_secret.txt"));

        let read_junc = json!({"jsonrpc":"2.0","id":55,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"evil-junction/top_secret.txt"}}});
        let (_, body) = http_post(
            handle.addr,
            Some(&handle.token),
            None,
            "/mcp",
            "application/json",
            &read_junc,
        )
        .await;
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["isError"], true);
        let _ = std::fs::remove_dir(&junc_path);
    }

    let list_req = json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_agent_inbox","arguments":{}}});
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &list_req,
    )
    .await;
    assert!(body.contains("note.md"));
    assert!(!body.contains("private.txt"));

    let trav_req = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read_agent_inbox_file","arguments":{"rel_path":"../private.txt"}}});
    let (_, body) = http_post(
        handle.addr,
        Some(&handle.token),
        None,
        "/mcp",
        "application/json",
        &trav_req,
    )
    .await;
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["result"]["isError"], true);

    // 6. Verify audit log recorded blacklist denials, allow events, and final transfer_result.
    let logs = node_a.db().list_audit_logs(50).unwrap();
    assert!(logs.iter().any(|l| l.decision == "deny_blacklist"));
    assert!(logs.iter().any(|l| l.decision == "allow_whitelist"));
    assert!(logs.iter().any(|l| l.decision == "allow_prompt"));
    assert!(logs.iter().any(|l| l.decision == "transfer_result"));

    // 7. Bridge regression tests (must never silently skip!).
    let bridge_bin = locate_bridge_bin();

    // 7a. Missing config -> -32001 not running.
    let missing_cfg = cfg_dir.path().join("nope.json");
    let mut child = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&missing_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let out_str = String::from_utf8_lossy(&output.stdout);
    assert!(out_str.contains("-32001"));
    assert!(out_str.contains("not running"));

    // 7b. Live forward + non-UTF-8 stdin recovery (emits -32700 and stays alive for next request!).
    let mut child2 = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&mcp_json)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child2.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
        stdin.write_all(&[0xff, 0xfe, b'\n']).unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"list_paired_devices","arguments":{}}})
        )
        .unwrap();
    }
    let out2 = child2.wait_with_output().unwrap();
    let out2_str = String::from_utf8_lossy(&out2.stdout);
    assert!(out2_str.contains("portallan-mcp"), "stdout: {out2_str}");
    assert!(out2_str.contains("-32700"), "stdout: {out2_str}");
    assert!(out2_str.contains("Invalid UTF-8"), "stdout: {out2_str}");
    assert!(out2_str.contains("我的手机"), "stdout: {out2_str}");

    // 7c. Stale dead-port mcp.json -> fast -32001 unreachable.
    let dead_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let stale_cfg = cfg_dir.path().join("stale.json");
    let stale = McpConfigFile {
        url: format!("http://127.0.0.1:{dead_port}/mcp"),
        token: "deadtoken".into(),
        pid: 999_999,
        version: "0.1.0".into(),
        updated_at_unix: 0,
    };
    std::fs::write(&stale_cfg, serde_json::to_vec(&stale).unwrap()).unwrap();
    let mut child3 = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&stale_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child3.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    }
    let out3 = child3.wait_with_output().unwrap();
    let out3_str = String::from_utf8_lossy(&out3.stdout);
    assert!(out3_str.contains("-32001"), "stdout: {out3_str}");
    assert!(
        out3_str.contains("unreachable")
            || out3_str.contains("no longer running")
            || out3_str.contains("Timed out connecting"),
        "stdout: {out3_str}"
    );

    // 7d. Non-loopback URL in tampered mcp.json refused without dialing out.
    let evil_cfg = cfg_dir.path().join("evil.json");
    let evil = McpConfigFile {
        url: "http://example.com:80/mcp".into(),
        token: "tok".into(),
        pid: std::process::id(),
        version: "0.1.0".into(),
        updated_at_unix: 0,
    };
    std::fs::write(&evil_cfg, serde_json::to_vec(&evil).unwrap()).unwrap();
    let mut child4 = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&evil_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child4.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&init_req).unwrap()).unwrap();
    }
    let out4 = child4.wait_with_output().unwrap();
    let out4_str = String::from_utf8_lossy(&out4.stdout);
    assert!(out4_str.contains("non-loopback"), "stdout: {out4_str}");

    // Drop cleanup removes mcp.json even without explicit shutdown().
    drop(handle);
    assert!(!mcp_json.exists());
    node_a.shutdown().await;
    node_b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_exact_alias_is_rejected_as_ambiguous() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();
    let node_a = make_node("PC", dir_a.path().into());
    let node_b = make_node("iPhone", dir_b.path().into());
    let node_c = make_node("iPhone", dir_c.path().into());
    let addr_b = node_b.start().await.unwrap();
    let addr_c = node_c.start().await.unwrap();
    node_a.start().await.unwrap();

    let qr_b = node_b
        .create_qr_pairing(Some(vec![addr_b.ip()]), 60)
        .await
        .unwrap();
    let qr_c = node_c
        .create_qr_pairing(Some(vec![addr_c.ip()]), 60)
        .await
        .unwrap();
    let rec_b = node_a.pair_via_qr(&qr_b.uri).await.unwrap();
    let rec_c = node_a.pair_via_qr(&qr_c.uri).await.unwrap();

    let state = McpState::new(node_a.clone(), GuardPolicy::default());
    let err = state
        .call_tool(
            "send_text",
            json!({"text": "hello", "target": "iphone"}),
            None,
            None,
            "test",
        )
        .await
        .unwrap_err();
    assert!(err.contains("ambiguous"), "err: {err}");
    assert!(err.contains(&rec_b.device_id), "err: {err}");
    assert!(err.contains(&rec_c.device_id), "err: {err}");

    node_a.shutdown().await;
    node_b.shutdown().await;
    node_c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_peer_skips_confirm_and_sse_disconnect_cancels_confirm() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("doc.txt");
    std::fs::write(&outside_file, b"hello").unwrap();

    let node_a = make_node("PC", dir_a.path().into());
    let node_b = make_node("Phone", dir_b.path().into());
    let addr_b = node_b.start().await.unwrap();
    node_a.start().await.unwrap();
    let qr = node_b
        .create_qr_pairing(Some(vec![addr_b.ip()]), 60)
        .await
        .unwrap();
    let peer = node_a.pair_via_qr(&qr.uri).await.unwrap();

    // 1. Offline check runs BEFORE confirm modal.
    node_a.disconnect_peer(&peer.device_id).await;
    node_b.shutdown().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let state = McpState::new(
        node_a.clone(),
        GuardPolicy {
            whitelist: vec![],
            portallan_config_root: Some(cfg_dir.path().to_path_buf()),
            confirm_callback: Arc::new(CountingSlowConfirm {
                calls: calls.clone(),
                delay: Duration::from_millis(50),
                result: true,
            }),
        },
    );
    let err = state
        .call_tool(
            "send_file",
            json!({"paths": [outside_file.to_string_lossy()]}),
            None,
            None,
            "test",
        )
        .await
        .unwrap_err();
    assert!(err.contains("offline"), "err: {err}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. Bridge concurrency + SSE disconnect test against a fresh online peer.
    let dir_b2 = tempfile::tempdir().unwrap();
    let node_b2 = make_node("Phone2", dir_b2.path().into());
    let addr_b2 = node_b2.start().await.unwrap();
    let qr2 = node_b2
        .create_qr_pairing(Some(vec![addr_b2.ip()]), 60)
        .await
        .unwrap();
    node_a.pair_via_qr(&qr2.uri).await.unwrap();

    let slow_calls = Arc::new(AtomicUsize::new(0));
    let mcp_state = McpState::new(
        node_a.clone(),
        GuardPolicy {
            whitelist: vec![],
            portallan_config_root: Some(cfg_dir.path().to_path_buf()),
            confirm_callback: Arc::new(CountingSlowConfirm {
                calls: slow_calls.clone(),
                delay: Duration::from_secs(5),
                result: true,
            }),
        },
    );
    let mcp_json = cfg_dir.path().join("mcp-sse.json");
    let handle = McpServer::start(mcp_state, mcp_json.clone(), Some(0))
        .await
        .unwrap();

    // Open SSE send_file and immediately drop TCP socket while confirm is pending.
    let req_body = serde_json::to_string(&json!({
        "jsonrpc":"2.0","id":100,"method":"tools/call",
        "params":{
            "name":"send_file",
            "_meta":{"progressToken":"pt-drop"},
            "arguments":{"paths":[outside_file.to_string_lossy()],"target":"Phone2"}
        }
    }))
    .unwrap();
    let mut sock = TcpStream::connect(handle.addr).await.unwrap();
    let raw = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        handle.addr,
        handle.token,
        req_body.len(),
        req_body
    );
    sock.write_all(raw.as_bytes()).await.unwrap();
    sock.flush().await.unwrap();
    let mut head_buf = [0u8; 128];
    let _ = sock.read(&mut head_buf).await.unwrap();
    // Wait briefly so confirm_send starts, then disconnect client.
    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(sock);

    // Wait long enough for 2s keepalive to fire and cancel confirm; file must NOT be sent.
    tokio::time::sleep(Duration::from_millis(5500)).await;
    assert_eq!(slow_calls.load(Ordering::SeqCst), 1);
    assert!(
        !dir_b2.path().join("doc.txt").exists(),
        "file must not be sent after SSE client disconnected during confirmation"
    );

    // Verify bridge processes list_paired_devices concurrently while slow send_file is waiting.
    let bridge_bin = locate_bridge_bin();
    let mut bridge = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&mcp_json)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let slow_req = json!({
        "jsonrpc":"2.0","id":200,"method":"tools/call",
        "params":{"name":"send_file","arguments":{"paths":[outside_file.to_string_lossy()],"target":"Phone2"}}
    });
    let fast_req = json!({
        "jsonrpc":"2.0","id":201,"method":"tools/call",
        "params":{"name":"list_paired_devices","arguments":{}}
    });
    {
        let stdin = bridge.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&slow_req).unwrap()).unwrap();
        writeln!(stdin, "{}", serde_json::to_string(&fast_req).unwrap()).unwrap();
        stdin.flush().unwrap();
    }
    let out = bridge.wait_with_output().unwrap();
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout_str
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(lines.len(), 2, "stdout: {stdout_str}");
    // Because send_file waits 5s in confirm and list_paired_devices is fast, id=201 must finish FIRST!
    assert_eq!(
        lines[0]["id"], 201,
        "fast call was blocked behind slow send_file: {stdout_str}"
    );
    assert_eq!(lines[1]["id"], 200);

    handle.shutdown();
    node_a.shutdown().await;
    node_b2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round2_server_drop_headers_limits_inbox_and_bridge_sse_eof() {
    let dir_a = tempfile::tempdir().unwrap();
    let cfg_dir = tempfile::tempdir().unwrap();
    let node_a = make_node("PC", dir_a.path().into());
    let state = McpState::new(node_a.clone(), GuardPolicy::default());
    let mcp_json = cfg_dir.path().join("mcp.json");

    // 1. McpServerHandle::Drop must NOT delete a newer server's mcp.json.
    let h1 = McpServer::start(state.clone(), mcp_json.clone(), Some(0))
        .await
        .unwrap();
    let h2 = McpServer::start(state.clone(), mcp_json.clone(), Some(0))
        .await
        .unwrap();
    let h2_token = h2.token.clone();
    drop(h1);
    assert!(mcp_json.exists(), "dropping old handle wiped newer mcp.json");
    let persisted: McpConfigFile =
        serde_json::from_slice(&std::fs::read(&mcp_json).unwrap()).unwrap();
    assert_eq!(persisted.token, h2_token);

    // 2. Duplicate Origin, duplicate Authorization, Content-Length: +50, missing Content-Length (411).
    async fn raw_send(addr: std::net::SocketAddr, raw: &str) -> u16 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        resp.lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .unwrap_or("0")
            .parse()
            .unwrap_or(0)
    }

    let dup_origin = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nOrigin: https://evil.example\r\nOrigin: http://127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
        h2.addr, h2.token
    );
    assert_eq!(raw_send(h2.addr, &dup_origin).await, 400);

    let dup_auth = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer bad\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
        h2.addr, h2.token
    );
    assert_eq!(raw_send(h2.addr, &dup_auth).await, 400);

    let plus_cl = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: +2\r\nConnection: close\r\n\r\n{{}}",
        h2.addr, h2.token
    );
    assert_eq!(raw_send(h2.addr, &plus_cl).await, 400);

    let missing_cl = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        h2.addr, h2.token
    );
    assert_eq!(raw_send(h2.addr, &missing_cl).await, 411);

    // 3. MAX_SEND_FILES cap & non-bool as_clipboard rejection.
    let too_many: Vec<String> = (0..=MAX_SEND_FILES)
        .map(|i| format!("file_{i}.txt"))
        .collect();
    let err = state
        .call_tool("send_file", json!({ "paths": too_many }), None, None, "test")
        .await
        .unwrap_err();
    assert!(err.contains("too many files"), "err: {err}");

    let err_cb = state
        .call_tool(
            "send_text",
            json!({ "text": "hi", "as_clipboard": "yes" }),
            None,
            None,
            "test",
        )
        .await
        .unwrap_err();
    assert!(err_cb.contains("as_clipboard"), "err: {err_cb}");

    // 4. inbox exact cap+1 truncation + non-mutated >180-char filename round-trip.
    let inbox_dir = dir_a.path().join("agent-inbox");
    std::fs::create_dir_all(&inbox_dir).unwrap();
    let exact_64 = "a".repeat(64);
    let over_65 = "b".repeat(65);
    std::fs::write(inbox_dir.join("exact64.txt"), exact_64.as_bytes()).unwrap();
    std::fs::write(inbox_dir.join("over65.txt"), over_65.as_bytes()).unwrap();
    let r64 = read_inbox_file(&inbox_dir, "exact64.txt", Some(64)).unwrap();
    assert!(!r64.truncated);
    assert_eq!(r64.text_preview.as_deref(), Some(exact_64.as_str()));
    let r65 = read_inbox_file(&inbox_dir, "over65.txt", Some(64)).unwrap();
    assert!(r65.truncated);
    assert_eq!(r65.text_preview.as_ref().unwrap().len(), 64);

    let long_name = format!("{}.txt", "L".repeat(186));
    std::fs::write(inbox_dir.join(&long_name), b"long filename ok").unwrap();
    let listed = list_inbox_files_bounded(&inbox_dir).unwrap();
    assert!(!listed.truncated);
    assert!(listed.files.iter().any(|e| e.rel_path == long_name));
    let read_long = read_inbox_file(&inbox_dir, &long_name, Some(64)).unwrap();
    assert_eq!(read_long.text_preview.as_deref(), Some("long filename ok"));

    // 5. Bridge connects via `localhost` URL cleanly to 127.0.0.1-only server.
    let bridge_bin = locate_bridge_bin();
    let localhost_cfg = cfg_dir.path().join("localhost.json");
    let lcfg = McpConfigFile {
        url: format!("http://localhost:{}/mcp", h2.addr.port()),
        token: h2.token.clone(),
        pid: std::process::id(),
        version: "0.1.0".into(),
        updated_at_unix: 0,
    };
    std::fs::write(&localhost_cfg, serde_json::to_vec(&lcfg).unwrap()).unwrap();
    let mut b_local = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&localhost_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = b_local.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":77,"method":"ping","params":{}})
        )
        .unwrap();
    }
    let out_local = b_local.wait_with_output().unwrap();
    let local_str = String::from_utf8_lossy(&out_local.stdout);
    assert!(local_str.contains("\"id\":77"), "stdout: {local_str}");
    assert!(local_str.contains("\"result\":{}"), "stdout: {local_str}");

    // 6. Bridge drops incomplete trailing SSE event lacking blank-line terminator on EOF.
    let mock_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let mock_thread = std::thread::spawn(move || {
        use std::io::Read;
        if let Ok((mut s, _)) = mock_listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let body = "data: {\"jsonrpc\":\"2.0\",\"id\":88,\"result\":{\"ok\":true}}\n\ndata: {\"truncated\":";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });
    let sse_cfg = cfg_dir.path().join("mock-sse.json");
    let scfg = McpConfigFile {
        url: format!("http://{mock_addr}/mcp"),
        token: "mocktok".into(),
        pid: std::process::id(),
        version: "0.1.0".into(),
        updated_at_unix: 0,
    };
    std::fs::write(&sse_cfg, serde_json::to_vec(&scfg).unwrap()).unwrap();
    let mut b_sse = Command::new(&bridge_bin)
        .arg("--config")
        .arg(&sse_cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = b_sse.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":88,"method":"ping","params":{}})
        )
        .unwrap();
    }
    let out_sse = b_sse.wait_with_output().unwrap();
    let _ = mock_thread.join();
    let sse_str = String::from_utf8_lossy(&out_sse.stdout);
    assert!(sse_str.contains("\"id\":88"), "stdout: {sse_str}");
    assert!(
        !sse_str.contains("truncated"),
        "incomplete SSE event must be dropped at EOF: {sse_str}"
    );

    drop(h2);
    assert!(!mcp_json.exists());
    node_a.shutdown().await;
}
