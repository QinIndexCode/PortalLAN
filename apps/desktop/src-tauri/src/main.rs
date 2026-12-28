#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ipc;
mod platform_win;

use async_trait::async_trait;
use ipc::{IpcCommand, IpcServerHandle};
use portallan_core::net::firewall::windows_firewall_allow_command;
use portallan_core::net::nic::prioritized_candidate_ips;
use portallan_core::storage::db::{now_unix, ReceivePolicy, StateDb};
use portallan_core::storage::keystore_win::DpapiVault;
use portallan_core::storage::paths::{config_root, default_receive_root, validate_receive_root};
use portallan_core::storage::space::recommend_alternate_drive;
use portallan_core::storage::{LocalFsReceiveStorage, ReceiveStorage};
use portallan_core::transfer::session::ProgressCallback;
use portallan_core::transfer::{FileSendOutcome, SendItem};
use portallan_core::{NodeConfig, NodeEvent, PortalNode};
use portallan_crypto::identity::short_fingerprint_for_id;
use portallan_mcp::{
    ConfirmCallback, ConfirmRequest, GuardPolicy, McpServer, McpServerHandle, McpState,
};
use portallan_proto::message::{DeviceKind, ReceiveDestination, TransferSource};
use portallan_proto::{DEFAULT_TCP_PORT, DEFAULT_UDP_PORT, ORPHAN_PART_TTL_SECS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};

const MAX_EXPANDED_ITEMS: usize = 5000;
const TOAST_WIDTH_LOGICAL: f64 = 356.0;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppSettings {
    receive_root: Option<String>,
    stealth_mode: bool,
    history_retention_days: u32,
    whitelist: Vec<String>,
    device_name: String,
    #[serde(default = "default_true")]
    context_menu_enabled: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into());
        Self {
            receive_root: None,
            stealth_mode: true,
            history_retention_days: 30,
            whitelist: Vec::new(),
            device_name: host,
            context_menu_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct LocalNodeStatus {
    device_id: String,
    device_name: String,
    short_fingerprint: String,
    listen_port: u16,
    candidate_ips: Vec<String>,
    receive_root: String,
    agent_inbox_path: String,
    config_root: String,
    storage_error: Option<String>,
    volume_free_bytes: u64,
    volume_total_bytes: u64,
    watermark_bytes: u64,
    reclaimable_orphan_bytes: u64,
    alternate_drive_root: Option<String>,
    alternate_drive_free_bytes: Option<u64>,
    mcp_url: Option<String>,
    mcp_running: bool,
    mcp_config_path: String,
    firewall_command: String,
    auto_start_enabled: bool,
    context_menu_enabled: bool,
    stealth_mode: bool,
    history_retention_days: u32,
    whitelist: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PairedDeviceView {
    device_id: String,
    alias: String,
    device_kind: DeviceKind,
    short_fingerprint: String,
    online: bool,
    mcp_active: bool,
    last_addr: Option<String>,
    last_seen_unix: i64,
    receive_policy: ReceivePolicy,
    agent_send_allowed: bool,
}

#[derive(Debug, Clone, Serialize)]
struct TransferRowView {
    id: String,
    peer_device_id: String,
    peer_alias: String,
    direction: String,
    file_name: String,
    final_path: Option<String>,
    bytes_done: u64,
    bytes_total: Option<u64>,
    speed_bps: u64,
    eta_secs: Option<u64>,
    status: String,
    source: TransferSource,
    destination: ReceiveDestination,
    error: Option<String>,
    created_at_unix: i64,
}

#[derive(Debug, Clone, Serialize)]
struct QrTicketView {
    uri: String,
    candidate_ips: Vec<String>,
    port: u16,
    expires_at_unix: u64,
    duration_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
struct McpConfirmPayload {
    request_id: String,
    canonical_path: String,
    size_bytes: u64,
    target_alias: String,
    destination: String,
    timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
struct SasConfirmPayload {
    request_id: String,
    sas_code: String,
    peer_label: String,
    timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
struct ToastState {
    mode: String, // "idle" | "pick" | "progress"
    pending_paths: Vec<String>,
    summary_label: String,
    summary_count: usize,
    summary_bytes: u64,
    summary_size_capped: bool,
    error: Option<String>,
    transfers: Vec<TransferRowView>,
}

struct AppState {
    config_root: PathBuf,
    settings_path: PathBuf,
    settings: Arc<RwLock<AppSettings>>,
    node: Arc<PortalNode>,
    mcp_state: Arc<McpState>,
    mcp_handle: Arc<Mutex<Option<McpServerHandle>>>,
    ipc_handle: Arc<Mutex<Option<IpcServerHandle>>>,
    storage_error: Arc<RwLock<Option<String>>>,
    live_transfers: Arc<Mutex<Vec<TransferRowView>>>,
    toast_ids: Arc<Mutex<Vec<String>>>,
    toast_state: Arc<Mutex<ToastState>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    confirm_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    sas_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
}

fn parse_cli_args() -> (bool, Vec<String>) {
    let mut hidden = false;
    let mut send_paths = Vec::new();
    let mut in_send = false;
    for arg in std::env::args().skip(1) {
        if in_send {
            if !arg.is_empty() {
                send_paths.push(arg);
            }
            continue;
        }
        match arg.as_str() {
            "--hidden" => hidden = true,
            "--send" => in_send = true,
            _ => {}
        }
    }
    (hidden, send_paths)
}

fn position_near_tray(win: &tauri::WebviewWindow) {
    if let Ok(Some(mon)) = win.current_monitor() {
        let scale = mon.scale_factor();
        let size = mon.size();
        let outer = win.outer_size().unwrap_or(tauri::PhysicalSize {
            width: (420.0 * scale) as u32,
            height: (600.0 * scale) as u32,
        });
        let margin = (12.0 * scale) as i32;
        let taskbar = (48.0 * scale) as i32;
        let x = mon.position().x + size.width as i32 - outer.width as i32 - margin;
        let y = mon.position().y + size.height as i32 - outer.height as i32 - taskbar - margin;
        let _ = win.set_position(tauri::PhysicalPosition::new(x.max(0), y.max(0)));
    }
}

fn position_toast_bottom_right(win: &tauri::WebviewWindow, height_logical: f64) {
    let h = height_logical.clamp(112.0, 460.0);
    if let Ok(Some(mon)) = win.current_monitor().or_else(|_| win.primary_monitor()) {
        let scale = mon.scale_factor();
        let w_phys = (TOAST_WIDTH_LOGICAL * scale).round() as u32;
        let h_phys = (h * scale).round() as u32;
        let _ = win.set_size(tauri::PhysicalSize::new(w_phys, h_phys));
        let margin = (14.0 * scale).round() as i32;
        let taskbar = (50.0 * scale).round() as i32;
        let x = mon.position().x + mon.size().width as i32 - w_phys as i32 - margin;
        let y = mon.position().y + mon.size().height as i32 - h_phys as i32 - taskbar - margin;
        let _ = win.set_position(tauri::PhysicalPosition::new(x.max(0), y.max(0)));
    }
}

async fn emit_toast_snapshot(
    app: &AppHandle,
    toast_state: &Arc<Mutex<ToastState>>,
    toast_ids: &Arc<Mutex<Vec<String>>>,
    live_transfers: &Arc<Mutex<Vec<TransferRowView>>>,
    show: bool,
    focus: bool,
) {
    let ids = toast_ids.lock().await.clone();
    let live = live_transfers.lock().await;
    let transfers: Vec<TransferRowView> = ids
        .iter()
        .filter_map(|id| live.iter().find(|r| &r.id == id).cloned())
        .collect();
    drop(live);

    let payload = {
        let mut st = toast_state.lock().await;
        st.transfers = transfers;
        st.clone()
    };

    if let Some(win) = app.get_webview_window("toast") {
        if show {
            if !win.is_visible().unwrap_or(false) {
                let initial_h = if payload.mode == "pick" { 270.0 } else { 150.0 };
                position_toast_bottom_right(&win, initial_h);
            }
            let _ = win.show();
            if focus {
                let _ = win.set_focus();
            }
        }
    }
    let _ = app.emit("toast-state", payload);
}

fn summarize_shell_paths(paths: &[String]) -> (usize, u64, bool, String) {
    let mut total_bytes = 0u64;
    let mut scanned = 0usize;
    let mut capped = false;

    fn walk_size(p: &Path, total: &mut u64, scanned: &mut usize, capped: &mut bool) {
        if *scanned >= 400 {
            *capped = true;
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_file() {
            *total = total.saturating_add(meta.len());
            *scanned += 1;
        } else if meta.is_dir() {
            if let Ok(entries) = std::fs::read_dir(p) {
                for entry in entries.flatten() {
                    if *scanned >= 400 {
                        *capped = true;
                        break;
                    }
                    walk_size(&entry.path(), total, scanned, capped);
                }
            }
        }
    }

    for p in paths {
        walk_size(Path::new(p), &mut total_bytes, &mut scanned, &mut capped);
    }

    let label = if paths.len() == 1 {
        let pb = Path::new(&paths[0]);
        let name = pb
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| paths[0].clone());
        if pb.is_dir() {
            format!("{name} (文件夹)")
        } else {
            name
        }
    } else {
        let first = Path::new(&paths[0])
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "文件".into());
        format!("{first} 等 {} 项", paths.len())
    };
    (paths.len(), total_bytes, capped, label)
}

fn expand_send_paths(paths: &[String]) -> Result<(Vec<SendItem>, u64), String> {
    fn collect_dir(
        dir: &Path,
        rel_prefix: &str,
        out: &mut Vec<(PathBuf, String)>,
    ) -> Result<(), String> {
        if out.len() >= MAX_EXPANDED_ITEMS {
            return Err(format!("单次发送文件数超过上限 ({MAX_EXPANDED_ITEMS})"));
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("无法读取目录 {}：{e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let rel = format!("{rel_prefix}/{name}");
            if meta.is_file() {
                out.push((path, rel));
                if out.len() >= MAX_EXPANDED_ITEMS {
                    return Err(format!("单次发送文件数超过上限 ({MAX_EXPANDED_ITEMS})"));
                }
            } else if meta.is_dir() {
                collect_dir(&path, &rel, out)?;
            }
        }
        Ok(())
    }

    let mut pairs = Vec::<(PathBuf, String)>::new();
    for raw in paths {
        let pb = PathBuf::from(raw);
        let meta = std::fs::metadata(&pb)
            .map_err(|e| format!("无法访问 {}：{e}", pb.display()))?;
        let base_name = pb
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        if meta.is_dir() {
            collect_dir(&pb, &base_name, &mut pairs)?;
        } else if meta.is_file() {
            pairs.push((pb, base_name));
        }
    }

    if pairs.is_empty() {
        return Err("未找到可发送的文件（所选文件夹可能为空）".into());
    }

    let mut items = Vec::with_capacity(pairs.len());
    let mut total_bytes = 0u64;
    for (idx, (pb, rel)) in pairs.into_iter().enumerate() {
        let item = SendItem::from_path((idx + 1) as u32, pb, rel).map_err(|e| e.to_string())?;
        total_bytes = total_bytes.saturating_add(item.total_size.unwrap_or(0));
        items.push(item);
    }
    Ok((items, total_bytes))
}

async fn prompt_sas_dialog(
    app: &AppHandle,
    waiters: &Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    sas_code: String,
    peer_label: String,
) -> bool {
    let request_id = uuid::Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    waiters.lock().await.insert(request_id.clone(), tx);

    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.set_focus();
    }
    let _ = app.emit(
        "sas-confirm-request",
        SasConfirmPayload {
            request_id: request_id.clone(),
            sas_code,
            peer_label,
            timeout_secs: 30,
        },
    );

    let res = tokio::time::timeout(Duration::from_secs(30), rx).await;
    waiters.lock().await.remove(&request_id);
    matches!(res, Ok(Ok(true)))
}

struct TauriConfirmCallback {
    app: AppHandle,
    waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
}

#[async_trait]
impl ConfirmCallback for TauriConfirmCallback {
    async fn confirm_send(&self, req: ConfirmRequest) -> bool {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.waiters.lock().await.insert(request_id.clone(), tx);

        let payload = McpConfirmPayload {
            request_id: request_id.clone(),
            canonical_path: req.canonical_path.display().to_string(),
            size_bytes: req.size_bytes,
            target_alias: req.target_alias,
            destination: req.destination,
            timeout_secs: 30,
        };
        if let Some(win) = self.app.get_webview_window("main") {
            let _ = win.show();
            let _ = win.set_focus();
        }
        let _ = self.app.emit("mcp-confirm-request", payload);

        let res = tokio::time::timeout(Duration::from_secs(30), rx).await;
        self.waiters.lock().await.remove(&request_id);
        matches!(res, Ok(Ok(true)))
    }
}

fn load_settings(path: &PathBuf) -> AppSettings {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_settings(path: &PathBuf, s: &AppSettings) -> Result<(), String> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

async fn start_send_batch(
    app: AppHandle,
    node: Arc<PortalNode>,
    live_transfers: Arc<Mutex<Vec<TransferRowView>>>,
    toast_ids: Arc<Mutex<Vec<String>>>,
    toast_state: Arc<Mutex<ToastState>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    device_id: String,
    paths: Vec<String>,
    destination: ReceiveDestination,
) -> Result<String, String> {
    let (items, total_bytes) = tokio::task::spawn_blocking(move || expand_send_paths(&paths))
        .await
        .map_err(|e| e.to_string())??;

    let alias = node
        .db()
        .get_paired_device(&device_id)
        .ok()
        .flatten()
        .map(|d| d.alias)
        .unwrap_or_else(|| device_id.chars().take(8).collect());

    let batch_id = uuid::Uuid::new_v4().to_string();
    let label = if items.len() == 1 {
        Path::new(&items[0].rel_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| items[0].rel_path.clone())
    } else {
        let first = Path::new(&items[0].rel_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| items[0].rel_path.clone());
        format!("{first} 等 {} 个文件", items.len())
    };

    let created = now_unix();
    let row = TransferRowView {
        id: batch_id.clone(),
        peer_device_id: device_id.clone(),
        peer_alias: alias,
        direction: "send".into(),
        file_name: label,
        final_path: None,
        bytes_done: 0,
        bytes_total: Some(total_bytes),
        speed_bps: 0,
        eta_secs: None,
        status: "in_progress".into(),
        source: TransferSource::User,
        destination,
        error: None,
        created_at_unix: created,
    };

    live_transfers.lock().await.insert(0, row);
    {
        let mut ids = toast_ids.lock().await;
        ids.retain(|id| id != &batch_id);
        ids.insert(0, batch_id.clone());
        ids.truncate(4);
    }
    {
        let mut ts = toast_state.lock().await;
        ts.mode = "progress".into();
        ts.pending_paths.clear();
        ts.error = None;
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    cancel_flags
        .lock()
        .await
        .insert(batch_id.clone(), cancel_flag.clone());

    emit_toast_snapshot(&app, &toast_state, &toast_ids, &live_transfers, true, false).await;
    let _ = app.emit("state-updated", ());

    let bid = batch_id.clone();
    tokio::spawn(async move {
        // Attempt direct reconnection transparently if the paired peer isn't currently connected.
        if !node.is_peer_online(&device_id).await {
            let _ = node.connect_paired(&device_id, None).await;
        }

        let per_file = Arc::new(std::sync::Mutex::new(HashMap::<u32, u64>::new()));
        let last_emit = Arc::new(std::sync::Mutex::new(Instant::now() - Duration::from_secs(1)));
        let started = Instant::now();

        let pf_cb = per_file.clone();
        let le_cb = last_emit.clone();
        let live_cb = live_transfers.clone();
        let tids_cb = toast_ids.clone();
        let ts_cb = toast_state.clone();
        let app_cb = app.clone();
        let bid_cb = bid.clone();
        let total_cb = total_bytes;

        let progress_cb: ProgressCallback = Arc::new(move |file_id, file_bytes| {
            let done_total = {
                let mut map = pf_cb.lock().unwrap();
                map.insert(file_id, file_bytes);
                map.values().copied().sum::<u64>()
            };
            let should_emit = {
                let mut last = le_cb.lock().unwrap();
                if last.elapsed() >= Duration::from_millis(90) || done_total >= total_cb {
                    *last = Instant::now();
                    true
                } else {
                    false
                }
            };
            if !should_emit {
                return;
            }
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let speed = (done_total as f64 / elapsed) as u64;
            let eta = if speed > 0 && total_cb > done_total {
                Some(((total_cb - done_total) as f64 / speed as f64).ceil() as u64)
            } else {
                Some(0)
            };

            let app2 = app_cb.clone();
            let live2 = live_cb.clone();
            let tids2 = tids_cb.clone();
            let ts2 = ts_cb.clone();
            let bid2 = bid_cb.clone();
            tokio::spawn(async move {
                {
                    let mut guard = live2.lock().await;
                    if let Some(r) = guard.iter_mut().find(|r| r.id == bid2) {
                        if r.status == "in_progress" {
                            r.bytes_done = done_total.min(total_cb);
                            r.speed_bps = speed;
                            r.eta_secs = eta;
                        }
                    }
                }
                emit_toast_snapshot(&app2, &ts2, &tids2, &live2, false, false).await;
            });
        });

        let res = node
            .send_batch_controlled(
                &device_id,
                bid.clone(),
                items,
                destination,
                TransferSource::User,
                None,
                Some(cancel_flag.clone()),
                Some(progress_cb),
            )
            .await;

        cancel_flags.lock().await.remove(&bid);
        let elapsed = started.elapsed().as_secs_f64().max(0.05);
        {
            let mut guard = live_transfers.lock().await;
            if let Some(r) = guard.iter_mut().find(|r| r.id == bid) {
                if cancel_flag.load(Ordering::Relaxed) {
                    r.status = "cancelled".into();
                    r.speed_bps = 0;
                    r.eta_secs = None;
                    r.error = Some("已取消发送".into());
                } else {
                    match res {
                        Ok(b) => {
                            let ok = b.outcomes.iter().all(|o| {
                                matches!(
                                    o,
                                    FileSendOutcome::Completed { .. }
                                        | FileSendOutcome::SkippedDuplicate { .. }
                                )
                            });
                            if ok {
                                r.status = "completed".into();
                                r.bytes_done = total_bytes;
                                r.speed_bps = (total_bytes as f64 / elapsed) as u64;
                                r.eta_secs = Some(0);
                            } else {
                                let first_err = b.outcomes.iter().find_map(|o| match o {
                                    FileSendOutcome::Rejected { reason, .. } => {
                                        Some(format!("被对端拒绝：{reason:?}"))
                                    }
                                    FileSendOutcome::Cancelled { reason, .. } => {
                                        Some(format!("已取消：{reason}"))
                                    }
                                    FileSendOutcome::Failed { error, .. } => {
                                        Some(format!("传输失败：{error:?}"))
                                    }
                                    _ => None,
                                });
                                r.status = "failed".into();
                                r.speed_bps = 0;
                                r.eta_secs = None;
                                r.error = first_err.or_else(|| Some("部分文件发送失败".into()));
                            }
                        }
                        Err(e) => {
                            r.status = "failed".into();
                            r.speed_bps = 0;
                            r.eta_secs = None;
                            r.error = Some(e.to_string());
                        }
                    }
                }
            }
        }
        emit_toast_snapshot(&app, &toast_state, &toast_ids, &live_transfers, true, false).await;
        let _ = app.emit("state-updated", ());
    });

    Ok(batch_id)
}

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<LocalNodeStatus, String> {
    let settings = state.settings.read().await.clone();
    let recv_root = state.node.storage().root_path().to_path_buf();
    let space = state.node.storage().query_space().ok();
    let (free, total, watermark) = match space {
        Some(ref info) => (info.available_bytes, info.total_bytes, info.watermark_bytes()),
        None => (0, 0, 0),
    };
    let orphans = state.node.storage().reclaimable_orphan_bytes().unwrap_or(0);
    let alt = default_receive_root()
        .ok()
        .and_then(|def| recommend_alternate_drive(&def));
    let port = state
        .node
        .local_addr()
        .await
        .map(|a| a.port())
        .unwrap_or(DEFAULT_TCP_PORT);
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("PortalLAN.exe"));
    let mcp_guard = state.mcp_handle.lock().await;
    let mcp_url = mcp_guard.as_ref().map(|h| h.url());
    let mcp_running = mcp_guard.is_some();

    Ok(LocalNodeStatus {
        device_id: state.node.device_id_hex(),
        device_name: settings.device_name,
        short_fingerprint: state.node.short_fingerprint(),
        listen_port: port,
        candidate_ips: prioritized_candidate_ips()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect(),
        receive_root: recv_root.display().to_string(),
        agent_inbox_path: state.node.storage().agent_inbox_path().display().to_string(),
        config_root: state.config_root.display().to_string(),
        storage_error: state.storage_error.read().await.clone(),
        volume_free_bytes: free,
        volume_total_bytes: total,
        watermark_bytes: watermark,
        reclaimable_orphan_bytes: orphans,
        alternate_drive_root: alt
            .as_ref()
            .map(|a| a.suggested_drive_root.display().to_string()),
        alternate_drive_free_bytes: alt.as_ref().map(|a| a.suggested_free_bytes),
        mcp_url,
        mcp_running,
        mcp_config_path: state.config_root.join("mcp.json").display().to_string(),
        firewall_command: windows_firewall_allow_command(&exe, port, DEFAULT_UDP_PORT),
        auto_start_enabled: platform_win::is_auto_start_enabled(),
        context_menu_enabled: platform_win::is_context_menu_enabled(),
        stealth_mode: settings.stealth_mode,
        history_retention_days: settings.history_retention_days,
        whitelist: settings.whitelist,
    })
}

#[tauri::command]
async fn list_devices(state: State<'_, AppState>) -> Result<Vec<PairedDeviceView>, String> {
    let devs = state
        .node
        .db()
        .list_paired_devices()
        .map_err(|e| e.to_string())?;
    let live = state.live_transfers.lock().await;
    let mut out = Vec::with_capacity(devs.len());
    for d in devs {
        let online = state.node.is_peer_online(&d.device_id).await;
        let mcp_active = live.iter().any(|t| {
            t.peer_device_id == d.device_id
                && t.status == "in_progress"
                && t.source == TransferSource::Mcp
        });
        let fp = portallan_crypto::identity::from_hex(&d.device_id)
            .and_then(|b| b.try_into().ok())
            .map(|arr| short_fingerprint_for_id(&arr))
            .unwrap_or_else(|| d.device_id.chars().take(8).collect());
        out.push(PairedDeviceView {
            device_id: d.device_id,
            alias: d.alias,
            device_kind: d.device_kind,
            short_fingerprint: fp,
            online,
            mcp_active,
            last_addr: d.last_addr,
            last_seen_unix: d.last_seen_unix,
            receive_policy: d.receive_policy,
            agent_send_allowed: d.agent_send_allowed,
        });
    }
    Ok(out)
}

#[tauri::command]
async fn list_transfers(state: State<'_, AppState>) -> Result<Vec<TransferRowView>, String> {
    let mut rows = state.live_transfers.lock().await.clone();
    let devs = state.node.db().list_paired_devices().unwrap_or_default();
    let hist = state.node.db().list_history(40).unwrap_or_default();
    for h in hist {
        if rows.iter().any(|r| r.id == h.id) {
            continue;
        }
        let alias = devs
            .iter()
            .find(|d| d.device_id == h.peer_device_id)
            .map(|d| d.alias.clone())
            .unwrap_or_else(|| h.peer_device_id.chars().take(8).collect());
        let name = Path::new(&h.rel_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| h.rel_path.clone());
        rows.push(TransferRowView {
            id: h.id,
            peer_device_id: h.peer_device_id,
            peer_alias: alias,
            direction: h.direction,
            file_name: name,
            final_path: h.final_path,
            bytes_done: h.size_bytes,
            bytes_total: Some(h.size_bytes),
            speed_bps: 0,
            eta_secs: None,
            status: h.status,
            source: h.source,
            destination: h.destination,
            error: h.error,
            created_at_unix: h.created_at_unix,
        });
    }
    rows.sort_by(|a, b| b.created_at_unix.cmp(&a.created_at_unix));
    Ok(rows)
}

#[tauri::command]
async fn list_audit_logs(
    state: State<'_, AppState>,
) -> Result<Vec<portallan_core::storage::db::AgentAuditRecord>, String> {
    state.node.db().list_audit_logs(50).map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_pairing_qr(state: State<'_, AppState>) -> Result<QrTicketView, String> {
    let ticket = state
        .node
        .create_qr_pairing(None, 60)
        .await
        .map_err(|e| e.to_string())?;
    Ok(QrTicketView {
        uri: ticket.uri,
        candidate_ips: ticket.payload.ips,
        port: ticket.payload.port,
        expires_at_unix: ticket.payload.exp,
        duration_secs: 60,
    })
}

#[tauri::command]
async fn close_pairing(state: State<'_, AppState>) -> Result<(), String> {
    state.node.close_pair_window().await;
    Ok(())
}

#[tauri::command]
async fn connect_manual(
    app: AppHandle,
    state: State<'_, AppState>,
    addr: String,
    pair_if_new: bool,
) -> Result<String, String> {
    let sock: SocketAddr = addr.parse().map_err(|_| "地址格式应为 IP:Port".to_string())?;
    if pair_if_new {
        let waiters = state.sas_waiters.clone();
        let (rec, sas) = state
            .node
            .pair_via_sas_async(sock, move |code, peer| {
                let app2 = app.clone();
                let w2 = waiters.clone();
                async move { prompt_sas_dialog(&app2, &w2, code, peer).await }
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!("已配对 {} (校验码 {sas})", rec.alias))
    } else {
        Err("请先完成首次配对".into())
    }
}

#[tauri::command]
async fn reconnect_peer(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    state
        .node
        .connect_paired(&device_id, None)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn pick_files(app: AppHandle) -> Result<Vec<String>, String> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    tokio::task::spawn_blocking(move || platform_win::pick_files_dialog(hwnd))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_folder(
    app: AppHandle,
    initial_dir: Option<String>,
    title: Option<String>,
) -> Result<Option<String>, String> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    let label = title.unwrap_or_else(|| "选择文件夹".into());
    tokio::task::spawn_blocking(move || {
        platform_win::pick_folder_dialog(hwnd, initial_dir.as_deref(), &label)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn send_files_to_device(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    paths: Vec<String>,
    destination: ReceiveDestination,
) -> Result<String, String> {
    start_send_batch(
        app,
        state.node.clone(),
        state.live_transfers.clone(),
        state.toast_ids.clone(),
        state.toast_state.clone(),
        state.cancel_flags.clone(),
        device_id,
        paths,
        destination,
    )
    .await
}

#[tauri::command]
async fn cancel_transfer(
    app: AppHandle,
    state: State<'_, AppState>,
    batch_id: String,
) -> Result<(), String> {
    if let Some(flag) = state.cancel_flags.lock().await.get(&batch_id) {
        flag.store(true, Ordering::Relaxed);
    }
    let _ = app.emit("state-updated", ());
    Ok(())
}

#[tauri::command]
async fn get_toast_state(state: State<'_, AppState>) -> Result<ToastState, String> {
    let ids = state.toast_ids.lock().await.clone();
    let live = state.live_transfers.lock().await;
    let transfers: Vec<TransferRowView> = ids
        .iter()
        .filter_map(|id| live.iter().find(|r| &r.id == id).cloned())
        .collect();
    drop(live);
    let mut ts = state.toast_state.lock().await;
    ts.transfers = transfers;
    Ok(ts.clone())
}

#[tauri::command]
async fn toast_confirm_send(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    destination: ReceiveDestination,
) -> Result<String, String> {
    let paths = {
        let ts = state.toast_state.lock().await;
        ts.pending_paths.clone()
    };
    if paths.is_empty() {
        return Err("没有待发送的文件".into());
    }
    let res = start_send_batch(
        app.clone(),
        state.node.clone(),
        state.live_transfers.clone(),
        state.toast_ids.clone(),
        state.toast_state.clone(),
        state.cancel_flags.clone(),
        device_id,
        paths,
        destination,
    )
    .await;
    if let Err(ref e) = res {
        state.toast_state.lock().await.error = Some(e.clone());
        emit_toast_snapshot(
            &app,
            &state.toast_state,
            &state.toast_ids,
            &state.live_transfers,
            true,
            true,
        )
        .await;
    }
    res
}

#[tauri::command]
async fn toast_dismiss(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    {
        let mut ts = state.toast_state.lock().await;
        ts.mode = "idle".into();
        ts.pending_paths.clear();
        ts.error = None;
    }
    // Clear finished transfer cards so reopening the toast doesn't replay stale rows.
    let live = state.live_transfers.lock().await;
    state
        .toast_ids
        .lock()
        .await
        .retain(|id| live.iter().any(|r| &r.id == id && r.status == "in_progress"));
    drop(live);
    if let Some(win) = app.get_webview_window("toast") {
        let _ = win.hide();
    }
    Ok(())
}

#[tauri::command]
async fn toast_resize(app: AppHandle, height: f64) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("toast") {
        position_toast_bottom_right(&win, height);
    }
    Ok(())
}

#[tauri::command]
async fn send_clipboard_text(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    let text = platform_win::read_clipboard_text()?;
    state
        .node
        .send_text(&device_id, text, true, TransferSource::User)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn set_agent_send_allowed(
    state: State<'_, AppState>,
    device_id: String,
    allowed: bool,
) -> Result<(), String> {
    state
        .node
        .db()
        .set_agent_send_allowed(&device_id, allowed)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_receive_policy(
    state: State<'_, AppState>,
    device_id: String,
    policy: ReceivePolicy,
) -> Result<(), String> {
    state
        .node
        .db()
        .set_receive_policy(&device_id, policy)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn revoke_device(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    state.node.revoke_device(&device_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_receive_root(
    state: State<'_, AppState>,
    path: String,
) -> Result<LocalNodeStatus, String> {
    let pb = PathBuf::from(path.trim());
    // Strict validation: never silently fall back to C:\!
    validate_receive_root(&pb).map_err(|e| e.to_string())?;
    let new_storage = Arc::new(LocalFsReceiveStorage::new(pb.clone()).map_err(|e| e.to_string())?);
    state.node.swap_storage(new_storage);
    let mut s = state.settings.write().await;
    s.receive_root = Some(pb.display().to_string());
    save_settings(&state.settings_path, &s)?;
    drop(s);
    *state.storage_error.write().await = None;
    get_status(state).await
}

#[tauri::command]
async fn set_whitelist(
    state: State<'_, AppState>,
    app: AppHandle,
    dirs: Vec<String>,
) -> Result<(), String> {
    {
        let mut s = state.settings.write().await;
        s.whitelist = dirs.clone();
        save_settings(&state.settings_path, &s)?;
    }
    let policy = GuardPolicy {
        whitelist: dirs.into_iter().map(PathBuf::from).collect(),
        portallan_config_root: Some(state.config_root.clone()),
        confirm_callback: Arc::new(TauriConfirmCallback {
            app,
            waiters: state.confirm_waiters.clone(),
        }),
    };
    state.mcp_state.update_policy(policy).await;
    Ok(())
}

#[tauri::command]
async fn cleanup_orphans(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let rep = state
        .node
        .storage()
        .cleanup_orphans(0)
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "removed_files": rep.removed_files,
        "freed_bytes": rep.freed_bytes
    }))
}

#[tauri::command]
async fn clear_history(state: State<'_, AppState>) -> Result<(), String> {
    state.node.db().clear_history().map_err(|e| e.to_string())?;
    state.live_transfers.lock().await.clear();
    state.toast_ids.lock().await.clear();
    Ok(())
}

#[tauri::command]
async fn set_auto_start(enabled: bool) -> Result<bool, String> {
    platform_win::set_auto_start_enabled(enabled)
}

#[tauri::command]
async fn set_context_menu(state: State<'_, AppState>, enabled: bool) -> Result<bool, String> {
    let actual = platform_win::set_context_menu_enabled(enabled)?;
    let mut s = state.settings.write().await;
    s.context_menu_enabled = actual;
    save_settings(&state.settings_path, &s)?;
    Ok(actual)
}

#[tauri::command]
async fn set_stealth_mode(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let mut s = state.settings.write().await;
    s.stealth_mode = enabled;
    save_settings(&state.settings_path, &s)
}

#[tauri::command]
async fn open_path(path: String) -> Result<(), String> {
    platform_win::open_in_shell(Path::new(&path))
}

#[tauri::command]
async fn reveal_path(path: String) -> Result<(), String> {
    platform_win::reveal_in_shell(Path::new(&path))
}

#[tauri::command]
async fn respond_mcp_confirm(
    state: State<'_, AppState>,
    request_id: String,
    allow: bool,
) -> Result<(), String> {
    if let Some(tx) = state.confirm_waiters.lock().await.remove(&request_id) {
        let _ = tx.send(allow);
    }
    Ok(())
}

#[tauri::command]
async fn respond_sas_confirm(
    state: State<'_, AppState>,
    request_id: String,
    allow: bool,
) -> Result<(), String> {
    if let Some(tx) = state.sas_waiters.lock().await.remove(&request_id) {
        let _ = tx.send(allow);
    }
    Ok(())
}

#[tauri::command]
async fn get_bridge_config_snippet(state: State<'_, AppState>) -> Result<String, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let bridge = exe_dir.join("portallan-mcp-bridge.exe");
    let cfg = serde_json::json!({
        "mcpServers": {
            "portallan": {
                "command": bridge.display().to_string(),
                "args": ["--config", state.config_root.join("mcp.json").display().to_string()]
            }
        }
    });
    serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())
}

#[tauri::command]
async fn hide_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
    Ok(())
}

fn main() {
    let (hidden_flag, cli_send_paths) = parse_cli_args();
    let hidden_start = hidden_flag || !cli_send_paths.is_empty();

    let cfg_root = config_root().expect("failed to resolve %LOCALAPPDATA%\\PortalLAN");
    std::fs::create_dir_all(&cfg_root).expect("failed to create config root");

    // Single-instance enforcement: Explorer multi-select spawns one `--send` process per file.
    let _instance_guard = platform_win::SingleInstanceGuard::acquire();
    if !_instance_guard.is_primary {
        let action = if !cli_send_paths.is_empty() {
            "send_paths"
        } else {
            "show_main"
        };
        for _ in 0..25 {
            if ipc::try_send_ipc(&cfg_root, action, &cli_send_paths) {
                return;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        return;
    }

    let settings_path = cfg_root.join("settings.json");
    let settings = load_settings(&settings_path);
    if settings.context_menu_enabled {
        let _ = platform_win::set_context_menu_enabled(true);
    }

    let default_root = default_receive_root().expect("failed to resolve Known Folder Downloads");
    let (recv_root, initial_storage_err) = match settings.receive_root.as_ref() {
        Some(custom) => {
            let p = PathBuf::from(custom);
            match validate_receive_root(&p) {
                Ok(()) => (p, None),
                Err(e) => {
                    // Never silently overwrite custom path or fall back to C:\!
                    (p, Some(format!("自定义接收目录不可用（未静默回退 C 盘）：{e}")))
                }
            }
        }
        None => {
            let err = validate_receive_root(&default_root)
                .err()
                .map(|e| e.to_string());
            (default_root, err)
        }
    };

    let storage: Arc<dyn ReceiveStorage> = Arc::new(
        LocalFsReceiveStorage::new(recv_root.clone()).unwrap_or_else(|_| {
            LocalFsReceiveStorage::new(cfg_root.join("staging-fallback")).unwrap()
        }),
    );
    let _ = storage.cleanup_orphans(ORPHAN_PART_TTL_SECS);

    let vault = Arc::new(DpapiVault::new(cfg_root.join("vault.bin")));
    let db = StateDb::open(&cfg_root.join("state.db")).expect("failed to open state.db");
    let cutoff = now_unix() - (settings.history_retention_days as i64) * 86_400;
    let _ = db.prune_history_older_than(cutoff);
    let _ = db.prune_expired_pending(now_unix());

    let node_cfg = NodeConfig {
        device_name: settings.device_name.clone(),
        device_kind: DeviceKind::Windows,
        bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        preferred_tcp_port: DEFAULT_TCP_PORT,
        enable_udp_discovery: true,
        udp_port: DEFAULT_UDP_PORT,
        guest_web_enabled: false,
    };
    let node = Arc::new(
        PortalNode::new(node_cfg, vault, db, storage).expect("failed to init PortalNode"),
    );
    let confirm_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let sas_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mcp_state = McpState::new(
        node.clone(),
        GuardPolicy {
            whitelist: settings.whitelist.iter().map(PathBuf::from).collect(),
            portallan_config_root: Some(cfg_root.clone()),
            confirm_callback: Arc::new(portallan_mcp::guard::DenyAllConfirm),
        },
    );
    let mcp_handle: Arc<Mutex<Option<McpServerHandle>>> = Arc::new(Mutex::new(None));
    let ipc_handle: Arc<Mutex<Option<IpcServerHandle>>> = Arc::new(Mutex::new(None));
    let live_transfers: Arc<Mutex<Vec<TransferRowView>>> = Arc::new(Mutex::new(Vec::new()));
    let toast_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let toast_state: Arc<Mutex<ToastState>> = Arc::new(Mutex::new(ToastState {
        mode: "idle".into(),
        ..Default::default()
    }));
    let cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let app_state = AppState {
        config_root: cfg_root.clone(),
        settings_path,
        settings: Arc::new(RwLock::new(settings)),
        node: node.clone(),
        mcp_state: mcp_state.clone(),
        mcp_handle: mcp_handle.clone(),
        ipc_handle: ipc_handle.clone(),
        storage_error: Arc::new(RwLock::new(initial_storage_err)),
        live_transfers: live_transfers.clone(),
        toast_ids: toast_ids.clone(),
        toast_state: toast_state.clone(),
        cancel_flags,
        confirm_waiters: confirm_waiters.clone(),
        sas_waiters: sas_waiters.clone(),
    };

    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            let handle = app.handle().clone();
            if hidden_start {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            } else if let Some(win) = app.get_webview_window("main") {
                position_near_tray(&win);
            }

            // Build system tray icon & menu.
            let show_item = MenuItemBuilder::with_id("show", "显示 PortalLAN").build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "退出").build(app)?;
            let menu = MenuBuilder::new(app)
                .items(&[&show_item, &quit_item])
                .build()?;
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().cloned().unwrap())
                .menu(&menu)
                .on_menu_event(move |app, ev| match ev.id().as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            position_near_tray(&w);
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            if w.is_visible().unwrap_or(false) {
                                let _ = w.hide();
                            } else {
                                position_near_tray(&w);
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                    }
                })
                .build(app)?;

            // Single-instance IPC receiver with 220ms batching debounce for Explorer multi-select.
            let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel::<IpcCommand>();
            if !cli_send_paths.is_empty() {
                let _ = ipc_tx.send(IpcCommand::SendPaths(cli_send_paths));
            }
            let cfg_ipc = cfg_root.clone();
            let ipc_handle_bg = ipc_handle.clone();
            let app_ipc = handle.clone();
            let ts_ipc = toast_state.clone();
            let tids_ipc = toast_ids.clone();
            let live_ipc = live_transfers.clone();

            tauri::async_runtime::spawn(async move {
                if let Ok(ih) = ipc::start_ipc_server(cfg_ipc, ipc_tx).await {
                    *ipc_handle_bg.lock().await = Some(ih);
                }
                let mut buffered = Vec::<String>::new();
                loop {
                    let next_cmd = if buffered.is_empty() {
                        ipc_rx.recv().await
                    } else {
                        match tokio::time::timeout(Duration::from_millis(220), ipc_rx.recv()).await {
                            Ok(v) => v,
                            Err(_) => {
                                let batch = std::mem::take(&mut buffered);
                                let summary = tokio::task::spawn_blocking({
                                    let b = batch.clone();
                                    move || summarize_shell_paths(&b)
                                })
                                .await
                                .unwrap_or((batch.len(), 0, false, format!("{} 项", batch.len())));
                                {
                                    let mut st = ts_ipc.lock().await;
                                    st.mode = "pick".into();
                                    st.pending_paths = batch;
                                    st.summary_count = summary.0;
                                    st.summary_bytes = summary.1;
                                    st.summary_size_capped = summary.2;
                                    st.summary_label = summary.3;
                                    st.error = None;
                                }
                                emit_toast_snapshot(&app_ipc, &ts_ipc, &tids_ipc, &live_ipc, true, true).await;
                                continue;
                            }
                        }
                    };

                    let Some(cmd) = next_cmd else { break };
                    match cmd {
                        IpcCommand::ShowMain => {
                            if let Some(w) = app_ipc.get_webview_window("main") {
                                position_near_tray(&w);
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        IpcCommand::SendPaths(paths) => {
                            for p in paths {
                                if !buffered.iter().any(|existing| existing == &p) {
                                    buffered.push(p);
                                }
                            }
                        }
                    }
                }
            });

            // Wire interactive MCP confirmation callback & start core + MCP server.
            let node_bg = node.clone();
            let mcp_state_bg = mcp_state.clone();
            let mcp_handle_bg = mcp_handle.clone();
            let cfg_root_bg = cfg_root.clone();
            let waiters_bg = confirm_waiters.clone();
            let sas_waiters_bg = sas_waiters.clone();
            let handle_bg = handle.clone();
            let live_ev = live_transfers.clone();
            let tids_ev = toast_ids.clone();
            let ts_ev = toast_state.clone();

            tauri::async_runtime::spawn(async move {
                let app_for_sas = handle_bg.clone();
                node_bg
                    .set_sas_verifier(Some(Arc::new(move |code, label| {
                        let a = app_for_sas.clone();
                        let w = sas_waiters_bg.clone();
                        Box::pin(async move { prompt_sas_dialog(&a, &w, code, label).await })
                    })))
                    .await;
                let _ = node_bg.start().await;
                let cur_whitelist = handle_bg
                    .state::<AppState>()
                    .settings
                    .read()
                    .await
                    .whitelist
                    .iter()
                    .map(PathBuf::from)
                    .collect();
                mcp_state_bg
                    .update_policy(GuardPolicy {
                        whitelist: cur_whitelist,
                        portallan_config_root: Some(cfg_root_bg.clone()),
                        confirm_callback: Arc::new(TauriConfirmCallback {
                            app: handle_bg.clone(),
                            waiters: waiters_bg,
                        }),
                    })
                    .await;
                if let Ok(mh) =
                    McpServer::start(mcp_state_bg, cfg_root_bg.join("mcp.json"), None).await
                {
                    *mcp_handle_bg.lock().await = Some(mh);
                }
                let mut rx = node_bg.subscribe();
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        NodeEvent::TextReceived {
                            text,
                            as_clipboard: true,
                            ..
                        } => {
                            let _ = platform_win::write_clipboard_text(&text);
                        }
                        NodeEvent::FileReceived {
                            peer_device_id,
                            batch_id,
                            final_path,
                            final_name,
                            bytes_received,
                            destination,
                            source,
                            ..
                        } => {
                            let alias = node_bg
                                .db()
                                .get_paired_device(&peer_device_id)
                                .ok()
                                .flatten()
                                .map(|d| d.alias)
                                .unwrap_or_else(|| peer_device_id.chars().take(8).collect());
                            let row = TransferRowView {
                                id: format!("recv-{batch_id}-{final_name}"),
                                peer_device_id,
                                peer_alias: alias,
                                direction: "recv".into(),
                                file_name: final_name,
                                final_path: Some(final_path.display().to_string()),
                                bytes_done: bytes_received,
                                bytes_total: Some(bytes_received),
                                speed_bps: 0,
                                eta_secs: Some(0),
                                status: "completed".into(),
                                source,
                                destination,
                                error: None,
                                created_at_unix: now_unix(),
                            };
                            let rid = row.id.clone();
                            live_ev.lock().await.insert(0, row);
                            // Show bottom-right receipt toast unless user is actively picking a target device.
                            let is_picking = ts_ev.lock().await.mode == "pick";
                            if !is_picking {
                                {
                                    let mut ids = tids_ev.lock().await;
                                    ids.insert(0, rid);
                                    ids.truncate(4);
                                }
                                ts_ev.lock().await.mode = "progress".into();
                                emit_toast_snapshot(
                                    &handle_bg,
                                    &ts_ev,
                                    &tids_ev,
                                    &live_ev,
                                    true,
                                    false,
                                )
                                .await;
                            }
                        }
                        _ => {}
                    }
                    let _ = handle_bg.emit("state-updated", ());
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            list_devices,
            list_transfers,
            list_audit_logs,
            open_pairing_qr,
            close_pairing,
            connect_manual,
            reconnect_peer,
            pick_files,
            pick_folder,
            send_files_to_device,
            cancel_transfer,
            get_toast_state,
            toast_confirm_send,
            toast_dismiss,
            toast_resize,
            send_clipboard_text,
            set_agent_send_allowed,
            set_receive_policy,
            revoke_device,
            set_receive_root,
            set_whitelist,
            cleanup_orphans,
            clear_history,
            set_auto_start,
            set_context_menu,
            set_stealth_mode,
            open_path,
            reveal_path,
            respond_mcp_confirm,
            respond_sas_confirm,
            get_bridge_config_snippet,
            hide_window,
        ])
        .build(tauri::generate_context!())
        .expect("error while building PortalLAN desktop")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                let state = app.state::<AppState>();
                if let Ok(mut guard) = state.mcp_handle.try_lock() {
                    if let Some(mh) = guard.take() {
                        mh.shutdown();
                    }
                };
                if let Ok(mut guard) = state.ipc_handle.try_lock() {
                    if let Some(ih) = guard.take() {
                        ih.shutdown();
                    }
                };
            }
        });
}
