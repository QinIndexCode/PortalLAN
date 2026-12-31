use portallan_core::storage::paths::config_root;
use portallan_mcp::McpConfigFile;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;

const MAX_STDIN_LINE_BYTES: usize = 2 * 1024 * 1024 + 65_536;
const MAX_CONCURRENT_REQUESTS: usize = 32;
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
// Covers interactive confirm (30s) + TransferOffer (15s) + wait_ms (30s) + slack.
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(95);
const SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const NON_SSE_BODY_TIMEOUT: Duration = Duration::from_secs(95);

#[derive(Clone)]
struct StdoutWriter {
    tx: mpsc::Sender<String>,
    broken_pipe: Arc<AtomicBool>,
}

impl StdoutWriter {
    fn spawn() -> (Self, std::thread::JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<String>(256);
        let broken_pipe = Arc::new(AtomicBool::new(false));
        let bp = broken_pipe.clone();
        let handle = std::thread::spawn(move || {
            let mut out = std::io::stdout();
            while let Some(line) = rx.blocking_recv() {
                if writeln!(out, "{line}").is_err() || out.flush().is_err() {
                    bp.store(true, Ordering::SeqCst);
                    break;
                }
            }
        });
        (Self { tx, broken_pipe }, handle)
    }

    fn is_broken(&self) -> bool {
        self.broken_pipe.load(Ordering::SeqCst)
    }

    async fn write_line(&self, line: String) -> bool {
        if self.is_broken() {
            return false;
        }
        if self.tx.send(line).await.is_err() {
            self.broken_pipe.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    async fn write_json(&self, val: &Value) -> bool {
        let encoded = serde_json::to_string(val).unwrap_or_default();
        self.write_line(encoded).await
    }
}

enum StdinEvent {
    Line(String),
    InvalidUtf8,
    TooLong,
}

/// Lightweight stdio <-> 127.0.0.1 Streamable HTTP bridge.
/// Never starts a second core engine or listens on LAN ports.
/// Fails fast with clear structured errors when the desktop app is closed or `mcp.json` is stale.
#[tokio::main]
async fn main() {
    let (stdout, writer_handle) = StdoutWriter::spawn();

    let config_path = match parse_config_arg() {
        Ok(Some(p)) => p,
        Ok(None) => match config_root() {
            Ok(root) => root.join("mcp.json"),
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32001, "message": format!("Cannot locate PortalLAN config dir: {e}") }
                });
                stdout.write_json(&err).await;
                drop(stdout);
                let _ = writer_handle.join();
                return;
            }
        },
        Err(msg) => {
            let err = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32602, "message": msg }
            });
            stdout.write_json(&err).await;
            drop(stdout);
            let _ = writer_handle.join();
            return;
        }
    };

    let (tx, mut rx) = mpsc::channel::<StdinEvent>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        loop {
            match read_bounded_stdin_line(&mut lock, MAX_STDIN_LINE_BYTES) {
                Ok(Some(ev)) => {
                    if tx.blocking_send(ev).is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    });

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut tasks = JoinSet::new();

    while let Some(ev) = rx.recv().await {
        if stdout.is_broken() {
            break;
        }
        // Reap finished background request tasks without blocking new stdin reads.
        while tasks.try_join_next().is_some() {}

        let line = match ev {
            StdinEvent::InvalidUtf8 => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Invalid UTF-8 on stdin" }
                });
                if !stdout.write_json(&err).await {
                    break;
                }
                continue;
            }
            StdinEvent::TooLong => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Request line exceeds maximum size" }
                });
                if !stdout.write_json(&err).await {
                    break;
                }
                continue;
            }
            StdinEvent::Line(l) => l,
        };

        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Invalid JSON on stdin" }
                });
                if !stdout.write_json(&err).await {
                    break;
                }
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let is_notification = req.is_object() && req.get("id").is_none();

        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let cfg_path = config_path.clone();
        let out = stdout.clone();

        tasks.spawn(async move {
            let _permit = permit;
            let cfg = match load_config(&cfg_path) {
                Ok(c) => c,
                Err(msg) => {
                    if !is_notification {
                        let err = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32001, "message": msg }
                        });
                        out.write_json(&err).await;
                    }
                    return;
                }
            };

            if let Err(msg) = forward_http(&cfg, &trimmed, &out, is_notification).await {
                if !is_notification && !out.is_broken() {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32001, "message": msg }
                    });
                    out.write_json(&err).await;
                }
            }
        });
    }

    // Drain in-flight requests cleanly when stdin reaches EOF (unless stdout pipe broke).
    while !stdout.is_broken() && tasks.join_next().await.is_some() {}
    drop(stdout);
    let _ = writer_handle.join();
}

fn read_bounded_stdin_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<StdinEvent>> {
    let mut buf = Vec::new();
    let mut overflow = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if overflow {
                return Ok(Some(StdinEvent::TooLong));
            }
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !overflow && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&avail[..take]);
            } else {
                overflow = true;
            }
            reader.consume(take);
            break;
        } else {
            let len = avail.len();
            if !overflow && buf.len() + len <= max_bytes {
                buf.extend_from_slice(avail);
            } else {
                overflow = true;
                buf.clear();
            }
            reader.consume(len);
        }
    }
    if overflow {
        return Ok(Some(StdinEvent::TooLong));
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Some(StdinEvent::Line(s))),
        Err(_) => Ok(Some(StdinEvent::InvalidUtf8)),
    }
}

fn parse_config_arg() -> Result<Option<PathBuf>, String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--config" {
            let next = args
                .next()
                .ok_or_else(|| "Missing path after --config".to_string())?;
            if next.is_empty() {
                return Err("Empty path after --config".to_string());
            }
            return Ok(Some(PathBuf::from(next)));
        }
        if let Some(rest) = a.strip_prefix("--config=") {
            if rest.is_empty() {
                return Err("Empty path in --config=".to_string());
            }
            return Ok(Some(PathBuf::from(rest)));
        }
    }
    Ok(None)
}

fn load_config(path: &PathBuf) -> Result<McpConfigFile, String> {
    if !path.exists() {
        return Err(format!(
            "PortalLAN desktop app is not running (missing {}). Please launch PortalLAN first.",
            path.display()
        ));
    }
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    if meta.len() > 64 * 1024 {
        return Err(format!(
            "Invalid/oversized PortalLAN MCP config ({})",
            path.display()
        ));
    }
    let raw = std::fs::read(path)
        .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    let cfg: McpConfigFile = serde_json::from_slice(&raw).map_err(|e| {
        format!(
            "Invalid/stale PortalLAN MCP config ({}): {e}. Restart PortalLAN desktop app.",
            path.display()
        )
    })?;
    validate_mcp_config(&cfg)?;
    Ok(cfg)
}

fn has_bad_header_chars(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn parse_loopback_url(url: &str) -> Result<(String, String), String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("Invalid MCP URL in mcp.json: contains whitespace or control chars".into());
    }
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("Invalid MCP URL scheme in mcp.json (must be http://): {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/mcp"),
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('#')
    {
        return Err(format!("Invalid MCP URL authority in mcp.json: {url}"));
    }
    if has_bad_header_chars(path) {
        return Err("Invalid MCP URL path in mcp.json".into());
    }

    let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (h, rem) = after_bracket
            .split_once(']')
            .ok_or_else(|| format!("Invalid IPv6 host in mcp.json: {url}"))?;
        let p = rem
            .strip_prefix(':')
            .ok_or_else(|| format!("Missing port in mcp.json URL: {url}"))?;
        (format!("[{h}]"), p)
    } else {
        let (h, p) = authority
            .rsplit_once(':')
            .ok_or_else(|| format!("Missing port in mcp.json URL: {url}"))?;
        (h.to_string(), p)
    };

    let host_lower = host.to_ascii_lowercase();
    if host_lower != "127.0.0.1" && host_lower != "localhost" && host_lower != "[::1]" {
        return Err(format!(
            "Refusing non-loopback MCP URL in mcp.json: {url}"
        ));
    }
    let port: u16 = port_str
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| format!("Invalid port in mcp.json URL: {url}"))?;
    Ok((format!("{host}:{port}"), path.to_string()))
}

fn validate_mcp_config(cfg: &McpConfigFile) -> Result<(), String> {
    let _ = parse_loopback_url(&cfg.url)?;
    if cfg.token.is_empty() || has_bad_header_chars(&cfg.token) {
        return Err("Invalid MCP token in mcp.json".into());
    }
    if cfg.pid == 0 {
        return Err("Invalid/stale PID in mcp.json".into());
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let proc_dir = format!("/proc/{}", cfg.pid);
        if !std::path::Path::new(&proc_dir).exists() {
            return Err(format!(
                "PortalLAN desktop app (pid {}) is no longer running (stale mcp.json).",
                cfg.pid
            ));
        }
    }
    Ok(())
}

async fn read_bounded_http_line(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let avail = tokio::time::timeout_at(deadline, reader.fill_buf())
            .await
            .map_err(|_| "Timed out waiting for PortalLAN MCP response".to_string())?
            .map_err(|e| format!("Failed reading PortalLAN MCP response: {e}"))?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len() + take > max_bytes {
                return Err("PortalLAN MCP response header line too large".into());
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        } else {
            let len = avail.len();
            if buf.len() + len > max_bytes {
                return Err("PortalLAN MCP response header line too large".into());
            }
            buf.extend_from_slice(avail);
            reader.consume(len);
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| "PortalLAN MCP returned invalid UTF-8".into())
}

async fn connect_loopback(host_port: &str) -> Result<TcpStream, String> {
    // Prefer IPv4 `127.0.0.1` when URL uses `localhost` because PortalLAN binds `127.0.0.1` only.
    let target = if let Some(port) = host_port
        .strip_prefix("localhost:")
        .or_else(|| host_port.strip_prefix("LOCALHOST:"))
    {
        format!("127.0.0.1:{port}")
    } else if host_port
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("localhost:"))
    {
        format!("127.0.0.1:{}", &host_port[10..])
    } else {
        host_port.to_string()
    };

    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&target))
        .await
        .map_err(|_| {
            format!(
                "Timed out connecting to PortalLAN desktop app at {target}. Is PortalLAN running?"
            )
        })?
        .map_err(|e| {
            format!(
                "PortalLAN desktop app is unreachable at {target} ({e}). mcp.json may be stale — please restart PortalLAN."
            )
        })
}

async fn forward_http(
    cfg: &McpConfigFile,
    body: &str,
    stdout: &StdoutWriter,
    is_notification: bool,
) -> Result<(), String> {
    let (host_port, path) = parse_loopback_url(&cfg.url)?;
    let mut stream = connect_loopback(&host_port).await?;

    let http_req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nX-PortalLAN-Client: stdio-bridge\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        cfg.token,
        body.len()
    );
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(http_req.as_bytes()).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| "Timed out sending request to PortalLAN desktop app".to_string())?
    .map_err(|e| format!("Failed sending request to PortalLAN: {e}"))?;

    let mut reader = BufReader::new(stream);
    let status_line = read_bounded_http_line(
        &mut reader,
        MAX_HEADER_LINE_BYTES,
        RESPONSE_HEADER_TIMEOUT,
    )
    .await?
    .ok_or_else(|| "PortalLAN desktop app closed connection unexpectedly".to_string())?;

    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let mut content_type = String::new();
    let mut header_count: usize = 0;
    let mut has_chunked_encoding = false;
    loop {
        let Some(h) = read_bounded_http_line(
            &mut reader,
            MAX_HEADER_LINE_BYTES,
            RESPONSE_HEADER_TIMEOUT,
        )
        .await?
        else {
            break;
        };
        if h == "\r\n" || h == "\n" {
            break;
        }
        header_count += 1;
        if header_count > MAX_HEADERS {
            return Err("PortalLAN MCP returned too many headers".into());
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_ascii_lowercase();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding") {
                has_chunked_encoding = true;
            }
        }
    }

    if is_notification && status_code == 202 {
        return Ok(());
    }
    if status_code == 202 {
        return Err("PortalLAN MCP returned HTTP 202 with no response for request".into());
    }
    if is_notification && status_code < 400 {
        return Ok(());
    }
    if status_code >= 400 {
        let mut err_buf = Vec::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            (&mut reader)
                .take(MAX_ERROR_BODY_BYTES as u64)
                .read_to_end(&mut err_buf),
        )
        .await;
        let err_body = String::from_utf8_lossy(&err_buf);
        return Err(format!(
            "PortalLAN MCP returned HTTP {status_code}: {}",
            err_body.trim()
        ));
    }

    if has_chunked_encoding {
        return Err("PortalLAN MCP returned unsupported Transfer-Encoding".into());
    }

    if content_type.contains("text/event-stream") {
        let mut data_lines: Vec<String> = Vec::new();
        let mut emitted_any = false;
        while let Some(line) = read_bounded_http_line(
            &mut reader,
            MAX_RESPONSE_BODY_BYTES,
            SSE_IDLE_TIMEOUT,
        )
        .await?
        {
            if stdout.is_broken() {
                break;
            }
            let stripped = line.trim_end_matches(&['\r', '\n'][..]);
            if stripped.is_empty() {
                if !data_lines.is_empty() {
                    let joined = data_lines.join("\n");
                    data_lines.clear();
                    emit_single_line_payload(stdout, &joined).await?;
                    emitted_any = true;
                }
                continue;
            }
            if stripped.starts_with(':') {
                continue; // SSE comment / keepalive
            }
            if let Some(data) = stripped.strip_prefix("data:") {
                data_lines.push(data.trim_start().to_string());
            }
        }
        if !emitted_any {
            return Err("PortalLAN MCP closed SSE stream without a response".into());
        }
        // Per SSE spec, drop incomplete trailing events without a blank-line terminator on EOF.
    } else {
        let mut out_buf = Vec::new();
        tokio::time::timeout(
            NON_SSE_BODY_TIMEOUT,
            (&mut reader)
                .take((MAX_RESPONSE_BODY_BYTES + 1) as u64)
                .read_to_end(&mut out_buf),
        )
        .await
        .map_err(|_| "Timed out reading PortalLAN MCP response body".to_string())?
        .map_err(|e| format!("Failed reading PortalLAN MCP response body: {e}"))?;
        if out_buf.len() > MAX_RESPONSE_BODY_BYTES {
            return Err("PortalLAN MCP response body exceeds maximum size".into());
        }
        let out = String::from_utf8(out_buf)
            .map_err(|_| "PortalLAN MCP returned invalid UTF-8 response body".to_string())?;
        let trimmed = out.trim();
        if trimmed.is_empty() {
            return Err("PortalLAN MCP returned empty response body".into());
        }
        emit_single_line_payload(stdout, trimmed).await?;
    }
    Ok(())
}

async fn emit_single_line_payload(stdout: &StdoutWriter, payload: &str) -> Result<(), String> {
    let val = serde_json::from_str::<Value>(payload)
        .map_err(|_| "PortalLAN MCP returned invalid JSON response".to_string())?;
    stdout.write_json(&val).await;
    Ok(())
}
