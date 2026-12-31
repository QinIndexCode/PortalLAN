use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Semaphore};

const MAX_IPC_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IPC_CONNS: usize = 64;
const IPC_PRE_AUTH_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IpcConfigFile {
    port: u16,
    token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcWireMessage {
    pub token: String,
    pub action: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum IpcCommand {
    SendPaths(Vec<String>),
    ShowMain,
}

pub struct IpcServerHandle {
    cfg_path: PathBuf,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl IpcServerHandle {
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_file(&self.cfg_path);
    }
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

fn ipc_path(cfg_root: &Path) -> PathBuf {
    cfg_root.join("ipc.json")
}

/// Attempts to forward a command (`send_paths` or `show_main`) to the already-running instance.
pub fn try_send_ipc(cfg_root: &Path, action: &str, paths: &[String]) -> bool {
    let raw = match std::fs::read(ipc_path(cfg_root)) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let cfg: IpcConfigFile = match serde_json::from_slice(&raw) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let addr: SocketAddr = ([127, 0, 0, 1], cfg.port).into();
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(450)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));

    let msg = IpcWireMessage {
        token: cfg.token,
        action: action.to_string(),
        paths: paths.to_vec(),
    };
    let line = match serde_json::to_string(&msg) {
        Ok(s) => format!("{s}\n"),
        Err(_) => return false,
    };
    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    if reader.read_line(&mut reply).is_err() {
        return false;
    }
    reply.trim() == "OK"
}

/// Starts a loopback authenticated single-instance IPC server and writes `ipc.json` atomically.
pub async fn start_ipc_server(
    cfg_root: PathBuf,
    tx: mpsc::UnboundedSender<IpcCommand>,
) -> Result<IpcServerHandle, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("IPC bind failed: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("IPC local_addr failed: {e}"))?
        .port();
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    let cfg_path = ipc_path(&cfg_root);
    let tmp_path = cfg_root.join("ipc.json.tmp");
    let cfg_bytes = serde_json::to_vec_pretty(&IpcConfigFile {
        port,
        token: token.clone(),
    })
    .map_err(|e| e.to_string())?;
    std::fs::write(&tmp_path, cfg_bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp_path, &cfg_path).map_err(|e| e.to_string())?;

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let conn_sem = Arc::new(Semaphore::new(MAX_IPC_CONNS));
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let expected = token.clone();
                    let cmd_tx = tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let (rh, mut wh) = stream.into_split();
                        let mut limited = rh.take((MAX_IPC_LINE_BYTES + 1) as u64);
                        let mut reader = TokioBufReader::new(&mut limited);
                        let mut line = String::new();
                        let read_res =
                            tokio::time::timeout(IPC_PRE_AUTH_TIMEOUT, reader.read_line(&mut line))
                                .await;
                        match read_res {
                            Ok(Ok(n)) if n > 0 && line.len() <= MAX_IPC_LINE_BYTES => {}
                            Err(_) => {
                                // Drop idle unauthenticated connection promptly without writing.
                                return;
                            }
                            _ => {
                                let _ = wh.write_all(b"ERR\n").await;
                                return;
                            }
                        }
                        let Ok(msg) = serde_json::from_str::<IpcWireMessage>(line.trim()) else {
                            let _ = wh.write_all(b"ERR\n").await;
                            return;
                        };
                        if !constant_time_eq(msg.token.as_bytes(), expected.as_bytes()) {
                            let _ = wh.write_all(b"ERR\n").await;
                            return;
                        }
                        let ok = match msg.action.as_str() {
                            "send_paths" => {
                                let clean: Vec<String> = msg
                                    .paths
                                    .into_iter()
                                    .filter(|p| !p.trim().is_empty())
                                    .collect();
                                !clean.is_empty()
                                    && cmd_tx.send(IpcCommand::SendPaths(clean)).is_ok()
                            }
                            "show_main" => cmd_tx.send(IpcCommand::ShowMain).is_ok(),
                            _ => false,
                        };
                        let _ = wh.write_all(if ok { b"OK\n" } else { b"ERR\n" }).await;
                    });
                }
            }
        }
    });

    Ok(IpcServerHandle {
        cfg_path,
        shutdown_tx: Some(shutdown_tx),
    })
}
