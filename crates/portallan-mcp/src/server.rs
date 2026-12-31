use crate::tools::{sanitize_client_label, McpState, RequestCancel};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, Semaphore};

pub const DEFAULT_MCP_PORT: u16 = 41_920;
const MCP_PORT_FALLBACK_RANGE: std::ops::RangeInclusive<u16> = 41_920..=41_930;
const MAX_CONCURRENT_CONNS: usize = 64;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);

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
    cleaned_up: AtomicBool,
}

impl McpServerHandle {
    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn shutdown(&self) {
        if !self.cleaned_up.swap(true, Ordering::SeqCst) {
            let _ = self.shutdown_tx.send(());
            // Only remove `mcp.json` if it still belongs to this server instance (never wipe a newer restart).
            let owns_file = std::fs::read(&self.config_path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<McpConfigFile>(&raw).ok())
                .is_some_and(|cfg| cfg.token == self.token && cfg.pid == std::process::id());
            if owns_file {
                let _ = std::fs::remove_file(&self.config_path);
            }
        }
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.shutdown();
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
        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sd_rx.recv() => break,
                    acc = listener.accept() => {
                        let (stream, _) = match acc {
                            Ok(pair) => pair,
                            Err(e) => {
                                tracing::warn!("MCP HTTP accept error (retrying): {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        };
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let st = state.clone();
                        let tk = tok_loop.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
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
            cleaned_up: AtomicBool::new(false),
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
    if preferred != 0 {
        ports.push(0);
    }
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
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "mcp.json".to_string());
    let tmp = path.with_file_name(format!(
        "{fname}.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let data = serde_json::to_vec_pretty(cfg).map_err(std::io::Error::other)?;

    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&data)?;
        f.flush()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res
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
    if lower == "http://127.0.0.1" || lower == "http://localhost" {
        return true;
    }
    if let Some(port) = lower
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| lower.strip_prefix("http://localhost:"))
    {
        return !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

enum BoundedLineError {
    TooLong,
    Timeout,
    InvalidUtf8,
    Io(std::io::Error),
}

async fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: tokio::time::Instant,
) -> Result<Option<String>, BoundedLineError> {
    let mut buf = Vec::new();
    loop {
        let fill = tokio::time::timeout_at(deadline, reader.fill_buf())
            .await
            .map_err(|_| BoundedLineError::Timeout)?
            .map_err(BoundedLineError::Io)?;
        if fill.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = fill.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len() + take > max_bytes {
                return Err(BoundedLineError::TooLong);
            }
            buf.extend_from_slice(&fill[..take]);
            reader.consume(take);
            break;
        } else {
            let avail = fill.len();
            if buf.len() + avail > max_bytes {
                return Err(BoundedLineError::TooLong);
            }
            buf.extend_from_slice(fill);
            reader.consume(avail);
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| BoundedLineError::InvalidUtf8)
}

async fn write_sse_chunk(sock: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, async {
        sock.write_all(data).await?;
        sock.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "sse write timed out"))?
}

async fn write_empty_accepted(sock: &mut TcpStream) -> std::io::Result<()> {
    let out = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    tokio::time::timeout(WRITE_TIMEOUT, async {
        sock.write_all(out.as_bytes()).await?;
        sock.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?
}

async fn handle_http_conn(
    stream: TcpStream,
    state: Arc<McpState>,
    expected_token: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let header_deadline = tokio::time::Instant::now() + HEADER_READ_TIMEOUT;

    let request_line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, header_deadline).await {
        Ok(Some(l)) => l,
        Ok(None) => return Ok(()),
        Err(BoundedLineError::Timeout) => {
            return write_json_response(reader.get_mut(), 408, &json!({"error": "header timeout"})).await;
        }
        Err(BoundedLineError::TooLong) => {
            return write_json_response(reader.get_mut(), 431, &json!({"error": "request line too long"})).await;
        }
        Err(BoundedLineError::InvalidUtf8) => {
            return write_json_response(reader.get_mut(), 400, &json!({"error": "invalid utf-8 header"})).await;
        }
        Err(BoundedLineError::Io(e)) => return Err(e),
    };

    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 {
        return write_json_response(reader.get_mut(), 400, &json!({"error": "bad request"})).await;
    }
    let method = parts[0];
    let path = parts[1];

    let mut headers = HashMap::<String, String>::new();
    let mut header_count: usize = 0;
    let mut content_length_header: Option<usize> = None;
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut auth_header: Option<String> = None;
    loop {
        let line = match read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, header_deadline).await {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(BoundedLineError::Timeout) => {
                return write_json_response(reader.get_mut(), 408, &json!({"error": "header timeout"})).await;
            }
            Err(BoundedLineError::TooLong) => {
                return write_json_response(reader.get_mut(), 431, &json!({"error": "header line too long"})).await;
            }
            Err(BoundedLineError::InvalidUtf8) => {
                return write_json_response(reader.get_mut(), 400, &json!({"error": "invalid utf-8 header"})).await;
            }
            Err(BoundedLineError::Io(e)) => return Err(e),
        };
        if line == "\r\n" || line == "\n" {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS {
            return write_json_response(reader.get_mut(), 431, &json!({"error": "too many headers"})).await;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                    return write_json_response(
                        reader.get_mut(),
                        400,
                        &json!({"error": "invalid content-length"}),
                    )
                    .await;
                }
                let parsed: usize = match val.parse() {
                    Ok(n) => n,
                    Err(_) => {
                        return write_json_response(
                            reader.get_mut(),
                            400,
                            &json!({"error": "invalid content-length"}),
                        )
                        .await;
                    }
                };
                if let Some(prev) = content_length_header {
                    if prev != parsed {
                        return write_json_response(
                            reader.get_mut(),
                            400,
                            &json!({"error": "conflicting content-length headers"}),
                        )
                        .await;
                    }
                }
                content_length_header = Some(parsed);
            } else if key == "host" {
                if host_header.is_some() {
                    return write_json_response(
                        reader.get_mut(),
                        400,
                        &json!({"error": "duplicate host header"}),
                    )
                    .await;
                }
                host_header = Some(val.clone());
            } else if key == "origin" {
                if origin_header.is_some() {
                    return write_json_response(
                        reader.get_mut(),
                        400,
                        &json!({"error": "duplicate origin header"}),
                    )
                    .await;
                }
                origin_header = Some(val.clone());
            } else if key == "authorization" {
                if auth_header.is_some() {
                    return write_json_response(
                        reader.get_mut(),
                        400,
                        &json!({"error": "duplicate authorization header"}),
                    )
                    .await;
                }
                auth_header = Some(val.clone());
            }
            headers.insert(key, val);
        }
    }

    if path != "/mcp" {
        return write_json_response(reader.get_mut(), 404, &json!({"error": "not found"})).await;
    }
    if method != "POST" {
        return write_json_response(reader.get_mut(), 405, &json!({"error": "method not allowed"})).await;
    }

    // DNS rebinding / browser CSRF defense.
    if let Some(host) = host_header.as_deref() {
        if !is_allowed_host(host) {
            return write_json_response(reader.get_mut(), 403, &json!({"error": "forbidden host"})).await;
        }
    }
    if let Some(origin) = origin_header.as_deref() {
        if !is_allowed_origin(origin) {
            return write_json_response(reader.get_mut(), 403, &json!({"error": "forbidden origin"})).await;
        }
    }

    // Mandatory Bearer token authentication.
    let auth_ok = auth_header
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()));
    if !auth_ok {
        return write_json_response(reader.get_mut(), 401, &json!({"error": "unauthorized"})).await;
    }

    if headers.contains_key("transfer-encoding") {
        return write_json_response(
            reader.get_mut(),
            501,
            &json!({"error": "transfer-encoding not supported; send Content-Length"}),
        )
        .await;
    }

    let Some(content_len) = content_length_header else {
        return write_json_response(
            reader.get_mut(),
            411,
            &json!({"error": "content-length header required"}),
        )
        .await;
    };
    if content_len > MAX_BODY_BYTES {
        return write_json_response(reader.get_mut(), 413, &json!({"error": "payload too large"})).await;
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        let read_res = tokio::time::timeout(BODY_READ_TIMEOUT, reader.read_exact(&mut body)).await;
        match read_res {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                return write_json_response(reader.get_mut(), 408, &json!({"error": "body timeout"})).await;
            }
        }
    }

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
    if !rpc.is_object() {
        return write_json_response(
            reader.get_mut(),
            400,
            &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}),
        )
        .await;
    }

    let wants_sse = headers
        .get("accept")
        .is_some_and(|a| a.to_ascii_lowercase().contains("text/event-stream"));
    let has_id = rpc.get("id").is_some();
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let rpc_method = rpc.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or_else(|| json!({}));
    let client_label = headers
        .get("x-portallan-client")
        .map(|s| sanitize_client_label(s))
        .unwrap_or_else(|| "mcp-client".to_string());

    // Any JSON-RPC notification (no `id`) must NOT receive an error response.
    if !has_id {
        return write_empty_accepted(reader.get_mut()).await;
    }

    if rpc_method == "ping" {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        });
        return write_json_response(reader.get_mut(), 200, &resp).await;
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
            if write_sse_chunk(sock, head.as_bytes()).await.is_err() {
                return Ok(());
            }

            let req_cancel = RequestCancel::new();
            let rc_call = req_cancel.clone();
            let st_call = state.clone();
            let mut call_fut = tokio::spawn(async move {
                st_call
                    .call_tool_with_cancel(
                        &tool_name,
                        arguments,
                        progress_token,
                        Some(ptx),
                        &client_label,
                        Some(rc_call),
                    )
                    .await
            });

            let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
            keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            keepalive.tick().await;

            let mut client_gone = false;
            let call_res = loop {
                tokio::select! {
                    res = &mut call_fut => break Some(res),
                    ev = prx.recv() => {
                        match ev {
                            Some(notif) => {
                                let sse = format!(
                                    "data: {}\n\n",
                                    serde_json::to_string(&notif).unwrap_or_default()
                                );
                                if write_sse_chunk(sock, sse.as_bytes()).await.is_err() {
                                    client_gone = true;
                                    req_cancel.cancel();
                                    break None;
                                }
                            }
                            None => break None,
                        }
                    }
                    _ = keepalive.tick() => {
                        if write_sse_chunk(sock, b": keepalive\n\n").await.is_err() {
                            client_gone = true;
                            req_cancel.cancel();
                            break None;
                        }
                    }
                }
            };

            if client_gone {
                return Ok(());
            }

            while let Ok(notif) = prx.try_recv() {
                let sse = format!(
                    "data: {}\n\n",
                    serde_json::to_string(&notif).unwrap_or_default()
                );
                if write_sse_chunk(sock, sse.as_bytes()).await.is_err() {
                    req_cancel.cancel();
                    return Ok(());
                }
            }

            let result = match call_res {
                Some(Ok(r)) => r,
                Some(Err(e)) => Err(e.to_string()),
                None => call_fut.await.unwrap_or_else(|e| Err(e.to_string())),
            };
            let resp = format_tool_rpc_response(id, result);
            let sse = format!(
                "data: {}\n\n",
                serde_json::to_string(&resp).unwrap_or_default()
            );
            let _ = write_sse_chunk(sock, sse.as_bytes()).await;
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

fn is_allowed_host(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return false;
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        addr
    } else if let Some((h, port)) = trimmed.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        trimmed
    };
    host_only.eq_ignore_ascii_case("localhost")
        || host_only
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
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
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "Error",
    };
    let data = serde_json::to_vec(body).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        sock.write_all(header.as_bytes()).await?;
        sock.write_all(&data).await?;
        sock.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "response write timed out"))?
}
