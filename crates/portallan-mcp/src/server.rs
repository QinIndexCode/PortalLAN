use crate::tools::McpState;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};

pub const DEFAULT_MCP_PORT: u16 = 41_920;
const MCP_PORT_FALLBACK_RANGE: std::ops::RangeInclusive<u16> = 41_920..=41_930;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConfigFile {
    pub url: String,
    pub token: String,
    pub pid: u32,
    pub version: String,
    pub updated_at_unix: i64,
}

pub struct McpServer;

pub struct McpServerHandle {
    pub addr: SocketAddr,
    pub token: String,
    pub config_path: PathBuf,
    shutdown_tx: broadcast::Sender<()>,
}

impl McpServerHandle {
    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
        let _ = std::fs::remove_file(&self.config_path);
    }
}

impl McpServer {
    /// Starts the Streamable HTTP MCP endpoint strictly bound to `127.0.0.1`
    /// and atomically persists `mcp.json` with a random CSPRNG Bearer token.
    pub async fn start(
        state: Arc<McpState>,
        config_path: PathBuf,
        preferred_port: Option<u16>,
    ) -> std::io::Result<McpServerHandle> {
        let listener = bind_loopback(preferred_port.unwrap_or(DEFAULT_MCP_PORT)).await?;
        let addr = listener.local_addr()?;

        let mut raw_tok = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw_tok);
        let token = portallan_crypto::identity::to_hex(&raw_tok);

        let cfg = McpConfigFile {
            url: format!("http://{addr}/mcp"),
            token: token.clone(),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            updated_at_unix: portallan_core::storage::db::now_unix(),
        };
        write_mcp_config(&config_path, &cfg)?;

        let (shutdown_tx, _) = broadcast::channel(4);
        let mut sd_rx = shutdown_tx.subscribe();
        let tok_loop = token.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sd_rx.recv() => break,
                    acc = listener.accept() => {
                        let Ok((stream, _)) = acc else { break };
                        let st = state.clone();
                        let tk = tok_loop.clone();
                        tokio::spawn(async move {
                            let _ = handle_http_conn(stream, st, &tk).await;
                        });
                    }
                }
            }
        });

        Ok(McpServerHandle {
            addr,
            token,
            config_path,
            shutdown_tx,
        })
    }
}

async fn bind_loopback(preferred: u16) -> std::io::Result<TcpListener> {
    let mut ports = vec![preferred];
    if preferred == DEFAULT_MCP_PORT {
        for p in MCP_PORT_FALLBACK_RANGE {
            if p != preferred {
                ports.push(p);
            }
        }
    }
    ports.push(0);
    let mut last = None;
    for p in ports {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p);
        match TcpListener::bind(addr).await {
            Ok(l) => return Ok(l),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::AddrInUse, "no free mcp port")))
}

fn write_mcp_config(path: &Path, cfg: &McpConfigFile) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(cfg).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_allowed_origin(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    lower == "http://127.0.0.1"
        || lower.starts_with("http://127.0.0.1:")
        || lower == "http://localhost"
        || lower.starts_with("http://localhost:")
}

async fn handle_http_conn(
    stream: TcpStream,
    state: Arc<McpState>,
    expected_token: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return write_json_response(reader.get_mut(), 400, &json!({"error": "bad request"})).await;
    }
    let method = parts[0];
    let path = parts[1];

    let mut headers = HashMap::<String, String>::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if path != "/mcp" {
        return write_json_response(reader.get_mut(), 404, &json!({"error": "not found"})).await;
    }
    if method != "POST" {
        return write_json_response(reader.get_mut(), 405, &json!({"error": "method not allowed"})).await;
    }

    // DNS rebinding / browser CSRF defense.
    if let Some(origin) = headers.get("origin") {
        if !is_allowed_origin(origin) {
            return write_json_response(reader.get_mut(), 403, &json!({"error": "forbidden origin"})).await;
        }
    }

    // Mandatory Bearer token authentication.
    let auth_ok = headers
        .get("authorization")
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()));
    if !auth_ok {
        return write_json_response(reader.get_mut(), 401, &json!({"error": "unauthorized"})).await;
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if content_len > 2 * 1024 * 1024 {
        return write_json_response(reader.get_mut(), 413, &json!({"error": "payload too large"})).await;
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).await?;

    let rpc: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return write_json_response(
                reader.get_mut(),
                400,
                &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}),
            )
            .await;
        }
    };

    let wants_sse = headers
        .get("accept")
        .is_some_and(|a| a.to_ascii_lowercase().contains("text/event-stream"));
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let rpc_method = rpc.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or_else(|| json!({}));
    let client_label = headers
        .get("x-portallan-client")
        .map(String::as_str)
        .unwrap_or("mcp-client")
        .to_string();

    if rpc_method == "notifications/initialized" {
        let out = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        reader.get_mut().write_all(out.as_bytes()).await?;
        reader.get_mut().flush().await?;
        return Ok(());
    }

    if rpc_method == "initialize" {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "portallan-mcp", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        return write_json_response(reader.get_mut(), 200, &resp).await;
    }

    if rpc_method == "tools/list" {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": McpState::tool_definitions()
        });
        return write_json_response(reader.get_mut(), 200, &resp).await;
    }

    if rpc_method == "tools/call" {
        let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let progress_token = params
            .get("_meta")
            .and_then(|m| m.get("progressToken"))
            .cloned();

        if wants_sse && progress_token.is_some() {
            let (ptx, mut prx) = mpsc::channel::<Value>(32);
            let sock = reader.get_mut();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).await?;
            sock.flush().await?;

            let st_call = state.clone();
            let call_fut = tokio::spawn(async move {
                st_call
                    .call_tool(&tool_name, arguments, progress_token, Some(ptx), &client_label)
                    .await
            });

            loop {
                tokio::select! {
                    ev = prx.recv() => {
                        match ev {
                            Some(notif) => {
                                let sse = format!("data: {}\n\n", serde_json::to_string(&notif).unwrap());
                                let _ = sock.write_all(sse.as_bytes()).await;
                                let _ = sock.flush().await;
                            }
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(20)), if call_fut.is_finished() => {
                        break;
                    }
                }
            }
            while let Ok(notif) = prx.try_recv() {
                let sse = format!("data: {}\n\n", serde_json::to_string(&notif).unwrap());
                let _ = sock.write_all(sse.as_bytes()).await;
            }
            let result = call_fut.await.unwrap_or_else(|e| Err(e.to_string()));
            let resp = format_tool_rpc_response(id, result);
            let sse = format!("data: {}\n\n", serde_json::to_string(&resp).unwrap());
            let _ = sock.write_all(sse.as_bytes()).await;
            let _ = sock.flush().await;
            return Ok(());
        } else {
            let result = state
                .call_tool(&tool_name, arguments, None, None, &client_label)
                .await;
            let resp = format_tool_rpc_response(id, result);
            return write_json_response(reader.get_mut(), 200, &resp).await;
        }
    }

    let err = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": format!("method not found: {rpc_method}") }
    });
    write_json_response(reader.get_mut(), 200, &err).await
}

fn format_tool_rpc_response(id: Value, res: Result<Value, String>) -> Value {
    match res {
        Ok(val) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": serde_json::to_string(&val).unwrap_or_default() }],
                "structuredContent": val,
                "isError": false
            }
        }),
        Err(msg) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": msg }],
                "isError": true
            }
        }),
    }
}

async fn write_json_response(
    sock: &mut TcpStream,
    status: u16,
    body: &Value,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let data = serde_json::to_vec(body).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    );
    sock.write_all(header.as_bytes()).await?;
    sock.write_all(&data).await?;
    sock.flush().await
}
