use portallan_core::storage::paths::config_root;
use portallan_mcp::McpConfigFile;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Lightweight stdio <-> 127.0.0.1 Streamable HTTP bridge.
/// Never starts a second core engine or listens on LAN ports.
/// Fails fast with clear structured errors when the desktop app is closed or `mcp.json` is stale.
#[tokio::main]
async fn main() {
    let config_path = parse_config_arg().unwrap_or_else(|| {
        config_root()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("mcp.json")
    });

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Invalid JSON on stdin" }
                });
                write_stdout_line(&mut stdout, &err);
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let is_notification = req.get("id").is_none();

        let cfg = match load_config(&config_path) {
            Ok(c) => c,
            Err(msg) => {
                if !is_notification {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32001, "message": msg }
                    });
                    write_stdout_line(&mut stdout, &err);
                }
                continue;
            }
        };

        if let Err(msg) = forward_http(&cfg, trimmed, &mut stdout, is_notification).await {
            if !is_notification {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32001, "message": msg }
                });
                write_stdout_line(&mut stdout, &err);
            }
        }
    }
}

fn parse_config_arg() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--config" {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

fn load_config(path: &PathBuf) -> Result<McpConfigFile, String> {
    if !path.exists() {
        return Err(format!(
            "PortalLAN desktop app is not running (missing {}). Please launch PortalLAN first.",
            path.display()
        ));
    }
    let raw = std::fs::read(path)
        .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    serde_json::from_slice(&raw).map_err(|e| {
        format!(
            "Invalid/stale PortalLAN MCP config ({}): {e}. Restart PortalLAN desktop app.",
            path.display()
        )
    })
}

async fn forward_http(
    cfg: &McpConfigFile,
    body: &str,
    stdout: &mut std::io::Stdout,
    is_notification: bool,
) -> Result<(), String> {
    let host_port = cfg
        .url
        .strip_prefix("http://")
        .and_then(|s| s.split('/').next())
        .ok_or_else(|| format!("Invalid MCP URL in mcp.json: {}", cfg.url))?;
    let path = cfg
        .url
        .strip_prefix("http://")
        .and_then(|s| s.find('/').map(|i| &s[i..]))
        .unwrap_or("/mcp");

    let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(host_port))
        .await
        .map_err(|_| {
            format!(
                "Timed out connecting to PortalLAN desktop app at {host_port}. Is PortalLAN running?"
            )
        })?
        .map_err(|e| {
            format!(
                "PortalLAN desktop app is unreachable at {host_port} ({e}). mcp.json may be stale — please restart PortalLAN."
            )
        })?;

    let http_req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nX-PortalLAN-Client: stdio-bridge\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        cfg.token,
        body.len()
    );
    stream
        .write_all(http_req.as_bytes())
        .await
        .map_err(|e| format!("Failed sending request to PortalLAN: {e}"))?;
    stream.flush().await.map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line).await.map_err(|e| e.to_string())? == 0 {
        return Err("PortalLAN desktop app closed connection unexpectedly".into());
    }
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let mut content_type = String::new();
    loop {
        let mut h = String::new();
        let n = reader.read_line(&mut h).await.map_err(|e| e.to_string())?;
        if n == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_ascii_lowercase();
            }
        }
    }

    if status_code == 202 || is_notification {
        return Ok(());
    }
    if status_code >= 400 {
        let mut err_body = String::new();
        let _ = reader.read_line(&mut err_body).await;
        return Err(format!(
            "PortalLAN MCP returned HTTP {status_code}: {}",
            err_body.trim()
        ));
    }

    if content_type.contains("text/event-stream") {
        let mut line = String::new();
        while reader.read_line(&mut line).await.map_err(|e| e.to_string())? > 0 {
            if let Some(data) = line.trim_end().strip_prefix("data:") {
                let payload = data.trim();
                if !payload.is_empty() {
                    let _ = writeln!(stdout, "{payload}");
                    let _ = stdout.flush();
                }
            }
            line.clear();
        }
    } else {
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut reader, &mut out)
            .await
            .map_err(|e| e.to_string())?;
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            let _ = writeln!(stdout, "{trimmed}");
            let _ = stdout.flush();
        }
    }
    Ok(())
}

fn write_stdout_line(stdout: &mut std::io::Stdout, val: &Value) {
    let _ = writeln!(stdout, "{}", serde_json::to_string(val).unwrap());
    let _ = stdout.flush();
}
