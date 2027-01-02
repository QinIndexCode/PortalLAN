#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod apk_share;
mod i18n;
mod ipc;
mod platform_win;
#[cfg(windows)]
mod remote_win;
mod updater;

use async_trait::async_trait;
use ipc::{IpcCommand, IpcServerHandle};
use portallan_core::net::firewall::windows_firewall_allow_command;
use portallan_core::net::nic::prioritized_candidate_ips;
use portallan_core::storage::db::{now_unix, ReceivePolicy, StateDb};
use portallan_core::storage::keystore_win::DpapiVault;
use portallan_core::storage::paths::{config_root, default_receive_root, validate_receive_root};
use portallan_core::storage::space::recommend_alternate_drive;
use portallan_core::storage::{
    FileOpenSpec, FileSink, LocalFsReceiveStorage, ReceiveStorage, ResumeState, SpaceReservation,
    StorageError, VolumeSpaceInfo,
};
use portallan_core::transfer::rate::SpeedLimitSource;
use portallan_core::transfer::session::ProgressCallback;
use portallan_core::transfer::{FileSendOutcome, SendItem};
use portallan_core::{NodeConfig, NodeEvent, PortalNode};
use portallan_crypto::identity::short_fingerprint_for_id;
use portallan_mcp::{
    ConfirmCallback, ConfirmRequest, GuardPolicy, McpServer, McpServerHandle, McpState,
};
use portallan_proto::message::{
    DeviceKind, ReceiveDestination, RemoteScope, SpeedLimitMode, TransferSource,
};
use portallan_proto::{DEFAULT_TCP_PORT, DEFAULT_UDP_PORT, ORPHAN_PART_TTL_SECS};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};

const MAX_EXPANDED_ITEMS: usize = 5000;
const MAX_WALK_DEPTH: usize = 64;
const MAX_LIVE_TERMINAL_ROWS: usize = 50;
const MAX_CLIPBOARD_UTF8_BYTES: usize = 64_000;
const TOAST_WIDTH_LOGICAL: f64 = 356.0;

struct UnavailableReceiveStorage {
    root: PathBuf,
    reason: String,
}

#[async_trait]
impl ReceiveStorage for UnavailableReceiveStorage {
    fn root_path(&self) -> &Path {
        &self.root
    }

    fn query_space(&self) -> Result<VolumeSpaceInfo, StorageError> {
        Err(StorageError::Unavailable(self.reason.clone()))
    }

    fn reclaimable_orphan_bytes(&self) -> Result<u64, StorageError> {
        Ok(0)
    }

    fn cleanup_orphans(
        &self,
        _max_age_secs: u64,
    ) -> Result<portallan_core::storage::CleanupReport, StorageError> {
        Err(StorageError::Unavailable(self.reason.clone()))
    }

    async fn find_duplicate(
        &self,
        _destination: ReceiveDestination,
        _dedup_hash: &[u8; 32],
    ) -> Result<bool, StorageError> {
        Ok(false)
    }

    async fn probe_resume(
        &self,
        _batch_id: &str,
        _file_id: u32,
        _destination: ReceiveDestination,
        _safe_rel_path: &Path,
    ) -> Result<Option<ResumeState>, StorageError> {
        Ok(None)
    }

    async fn open_sink(
        &self,
        _spec: FileOpenSpec,
        _reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError> {
        Err(StorageError::Unavailable(self.reason.clone()))
    }
}

fn default_true() -> bool {
    true
}

fn default_history_retention_days() -> u32 {
    30
}

fn default_device_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}

fn default_locale() -> String {
    "en".into()
}

fn tray_labels(locale: &str) -> (&'static str, &'static str) {
    i18n::tray_labels(locale)
}

fn pick_files_labels(locale: &str) -> (&'static str, &'static str) {
    i18n::pick_files_labels(locale)
}

fn pick_folder_default_title(locale: &str) -> &'static str {
    i18n::pick_folder_default_title(locale)
}

fn normalize_send_arg(raw: String) -> String {
    // Matches Explorer Directory verb `"%1\."` (prevents trailing backslash from escaping closing quote).
    if let Some(stem) = raw.strip_suffix(r"\.") {
        if let Some(prefix) = stem.strip_suffix('\\') {
            format!("{prefix}\\")
        } else {
            stem.to_string()
        }
    } else {
        raw
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppSettings {
    #[serde(default)]
    receive_root: Option<String>,
    #[serde(default = "default_true")]
    stealth_mode: bool,
    #[serde(default = "default_history_retention_days")]
    history_retention_days: u32,
    #[serde(default)]
    whitelist: Vec<String>,
    #[serde(default = "default_device_name")]
    device_name: String,
    #[serde(default = "default_true")]
    context_menu_enabled: bool,
    #[serde(default = "default_locale")]
    locale: String,
    #[serde(default)]
    ignored_version: Option<String>,
    #[serde(default)]
    snoozed_until_unix: Option<i64>,
    #[serde(default)]
    last_update_check_unix: Option<i64>,
    #[serde(default)]
    update_etag: Option<String>,
    #[serde(default)]
    speed_limit_mode: SpeedLimitMode,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            receive_root: None,
            stealth_mode: true,
            history_retention_days: default_history_retention_days(),
            whitelist: Vec::new(),
            device_name: default_device_name(),
            context_menu_enabled: true,
            locale: default_locale(),
            ignored_version: None,
            snoozed_until_unix: None,
            last_update_check_unix: None,
            update_etag: None,
            speed_limit_mode: SpeedLimitMode::Unlimited,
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
    ipc_error: Option<String>,
    settings_warning: Option<String>,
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
    app_version: String,
    proto_version: u8,
    ignored_version: Option<String>,
    speed_limit_mode: SpeedLimitMode,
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
    peer_app_version: Option<String>,
    peer_proto_version: Option<u8>,
    effective_speed_bps: Option<u64>,
    speed_limit_source: String,
    remote_control_allowed: bool,
    remote_control_scopes: Vec<RemoteScope>,
    remote_session_active: bool,
}

fn speed_source_key(src: SpeedLimitSource) -> &'static str {
    match src {
        SpeedLimitSource::Unlimited => "unlimited",
        SpeedLimitSource::Local => "local",
        SpeedLimitSource::Peer => "peer",
        SpeedLimitSource::Both => "both",
        SpeedLimitSource::Auto => "auto",
    }
}

#[derive(Debug, Clone, Serialize)]
struct TransferRowView {
    id: String,
    batch_id: String,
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

#[derive(Debug, Clone, Serialize)]
struct SendBatchResponse {
    batch_id: String,
    file_count: usize,
    skipped_count: usize,
    skipped_sample: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct ToastState {
    mode: String, // "idle" | "pick" | "progress"
    pending_paths: Vec<String>,
    summary_label: String,
    summary_is_dir: bool,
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
    settings_corrupt_unbacked: bool,
    settings_warning: Arc<RwLock<Option<String>>>,
    settings_save_lock: Arc<Mutex<()>>,
    tray_items: Arc<Mutex<Option<(MenuItem<tauri::Wry>, MenuItem<tauri::Wry>)>>>,
    node: Arc<PortalNode>,
    mcp_state: Arc<McpState>,
    mcp_handle: Arc<Mutex<Option<McpServerHandle>>>,
    ipc_handle: Arc<Mutex<Option<IpcServerHandle>>>,
    storage_error: Arc<RwLock<Option<String>>>,
    ipc_error: Arc<RwLock<Option<String>>>,
    live_transfers: Arc<Mutex<Vec<TransferRowView>>>,
    toast_ids: Arc<Mutex<Vec<String>>>,
    toast_state: Arc<Mutex<ToastState>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    confirm_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    sas_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>,
    temp_apk_server: Arc<Mutex<Option<apk_share::TempApkServerHandle>>>,
    available_update: Arc<RwLock<Option<updater::UpdateInfo>>>,
}

fn parse_cli_args() -> (bool, Vec<String>) {
    let mut hidden = false;
    let mut send_paths = Vec::new();
    let mut in_send = false;
    for arg in std::env::args().skip(1) {
        if in_send {
            if !arg.is_empty() {
                send_paths.push(normalize_send_arg(arg));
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

fn trim_live_transfers(rows: &mut Vec<TransferRowView>) {
    let mut kept_terminal = 0usize;
    rows.retain(|r| {
        if r.status == "in_progress" || r.status == "cancelling" {
            true
        } else if kept_terminal < MAX_LIVE_TERMINAL_ROWS {
            kept_terminal += 1;
            true
        } else {
            false
        }
    });
}

fn clamp_to_work_area(
    work: &tauri::PhysicalRect<i32, u32>,
    w_phys: u32,
    h_phys: u32,
    margin: i32,
) -> (i32, i32) {
    let min_x = work.position.x;
    let min_y = work.position.y;
    let max_x = (work.position.x + work.size.width as i32 - w_phys as i32).max(min_x);
    let max_y = (work.position.y + work.size.height as i32 - h_phys as i32).max(min_y);
    let desired_x = work.position.x + work.size.width as i32 - w_phys as i32 - margin;
    let desired_y = work.position.y + work.size.height as i32 - h_phys as i32 - margin;
    (desired_x.clamp(min_x, max_x), desired_y.clamp(min_y, max_y))
}

fn position_near_tray(win: &tauri::WebviewWindow) {
    if let Ok(Some(mon)) = win.current_monitor().or_else(|_| win.primary_monitor()) {
        let scale = mon.scale_factor();
        let outer = win.outer_size().unwrap_or(tauri::PhysicalSize {
            width: (420.0 * scale) as u32,
            height: (600.0 * scale) as u32,
        });
        let margin = (12.0 * scale) as i32;
        let (x, y) = clamp_to_work_area(mon.work_area(), outer.width, outer.height, margin);
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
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
        let (x, y) = clamp_to_work_area(mon.work_area(), w_phys, h_phys, margin);
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

fn resize_toast_height_only(win: &tauri::WebviewWindow, height_logical: f64) {
    let h = height_logical.clamp(112.0, 460.0);
    let scale = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())
        .map(|m| m.scale_factor())
        .unwrap_or(1.0);
    let w_phys = (TOAST_WIDTH_LOGICAL * scale).round() as u32;
    let h_phys = (h * scale).round() as u32;
    let _ = win.set_size(tauri::PhysicalSize::new(w_phys, h_phys));
    // Preserve user-dragged position unless the grown bottom edge would clip past the work area.
    if let (Ok(pos), Ok(Some(mon))) = (win.outer_position(), win.current_monitor()) {
        let work = mon.work_area();
        let max_y = (work.position.y + work.size.height as i32 - h_phys as i32).max(work.position.y);
        if pos.y > max_y {
            let _ = win.set_position(tauri::PhysicalPosition::new(pos.x, max_y));
        }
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

fn summarize_shell_paths(paths: &[String], locale: &str) -> (usize, u64, bool, String, bool) {
    let is_zh = platform_win::normalize_locale(locale) == "zh-CN";
    let mut total_bytes = 0u64;
    let mut scanned = 0usize;
    let mut capped = false;
    let mut stack: Vec<(PathBuf, usize)> = paths
        .iter()
        .rev()
        .map(|p| (PathBuf::from(p), 0usize))
        .collect();

    while let Some((cur, depth)) = stack.pop() {
        if scanned >= 400 {
            capped = true;
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
            scanned += 1;
        } else if meta.is_dir() && depth < MAX_WALK_DEPTH {
            if let Ok(entries) = std::fs::read_dir(&cur) {
                for entry in entries.flatten() {
                    if scanned >= 400 {
                        capped = true;
                        break;
                    }
                    stack.push((entry.path(), depth + 1));
                }
            }
        } else if meta.is_dir() {
            capped = true;
        }
    }

    let (label, is_dir) = if paths.len() == 1 {
        let pb = Path::new(&paths[0]);
        let name = pb
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| paths[0].clone());
        let dir = std::fs::symlink_metadata(pb)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(false);
        (name, dir)
    } else {
        let first = Path::new(&paths[0])
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| if is_zh { "文件".into() } else { "file".into() });
        let summary = if is_zh {
            format!("{first} 等 {} 项", paths.len())
        } else {
            format!("{first} +{} more ({})", paths.len() - 1, paths.len())
        };
        (summary, false)
    };
    (paths.len(), total_bytes, capped, label, is_dir)
}

struct ExpandedSendBatch {
    items: Vec<SendItem>,
    total_bytes: u64,
    skipped_count: usize,
    skipped_sample: Option<String>,
}

fn expand_send_paths(paths: &[String]) -> Result<ExpandedSendBatch, String> {
    let mut pairs = Vec::<(PathBuf, String)>::new();
    let mut skipped_count = 0usize;
    let mut skipped_sample: Option<String> = None;
    let mut note_skip = |msg: String| {
        skipped_count += 1;
        if skipped_sample.is_none() {
            skipped_sample = Some(msg);
        }
    };

    for raw in paths {
        let pb = PathBuf::from(raw);
        let meta = match std::fs::symlink_metadata(&pb) {
            Ok(m) => m,
            Err(e) => {
                note_skip(format!("Cannot access {}: {e}", pb.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            note_skip(format!("Skipped symlink/junction: {}", pb.display()));
            continue;
        }
        let base_name = pb
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        if meta.is_file() {
            if pairs.len() >= MAX_EXPANDED_ITEMS {
                return Err(format!(
                    "Selected file count exceeds limit ({MAX_EXPANDED_ITEMS})"
                ));
            }
            pairs.push((pb, base_name));
        } else if meta.is_dir() {
            let mut stack: Vec<(PathBuf, String, usize)> = vec![(pb, base_name, 0)];
            while let Some((dir, rel_prefix, depth)) = stack.pop() {
                if depth > MAX_WALK_DEPTH {
                    note_skip(format!("Skipped overly deep directory: {}", dir.display()));
                    continue;
                }
                let entries = match std::fs::read_dir(&dir) {
                    Ok(rd) => rd,
                    Err(e) => {
                        note_skip(format!("Cannot read directory {}: {e}", dir.display()));
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(en) => en,
                        Err(e) => {
                            note_skip(e.to_string());
                            continue;
                        }
                    };
                    let path = entry.path();
                    let emeta = match std::fs::symlink_metadata(&path) {
                        Ok(m) => m,
                        Err(e) => {
                            note_skip(format!("Cannot access {}: {e}", path.display()));
                            continue;
                        }
                    };
                    if emeta.file_type().is_symlink() {
                        note_skip(format!("Skipped symlink/junction: {}", path.display()));
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().to_string();
                    let rel = format!("{rel_prefix}/{name}");
                    if emeta.is_file() {
                        if pairs.len() >= MAX_EXPANDED_ITEMS {
                            return Err(format!(
                                "Selected file count exceeds limit ({MAX_EXPANDED_ITEMS})"
                            ));
                        }
                        pairs.push((path, rel));
                    } else if emeta.is_dir() {
                        stack.push((path, rel, depth + 1));
                    }
                }
            }
        }
    }

    if pairs.is_empty() {
        if let Some(sample) = skipped_sample {
            return Err(format!("No sendable files found ({sample})"));
        }
        return Err("No sendable files found (the selected folder may be empty)".into());
    }

    let mut items = Vec::with_capacity(pairs.len());
    let mut total_bytes = 0u64;
    for (pb, rel) in pairs {
        match SendItem::from_path((items.len() + 1) as u32, pb.clone(), rel) {
            Ok(item) => {
                total_bytes = total_bytes.saturating_add(item.total_size.unwrap_or(0));
                items.push(item);
            }
            Err(e) => {
                note_skip(format!("Cannot open {}: {e}", pb.display()));
            }
        }
    }

    if items.is_empty() {
        return Err(skipped_sample
            .map(|s| format!("No sendable files found ({s})"))
            .unwrap_or_else(|| "No sendable files found".into()));
    }

    Ok(ExpandedSendBatch {
        items,
        total_bytes,
        skipped_count,
        skipped_sample,
    })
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

fn load_settings(path: &Path) -> (AppSettings, Option<String>, bool) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (AppSettings::default(), None, false);
        }
        Err(e) => {
            let msg = format!("Failed to read settings.json: {e}");
            eprintln!("[PortalLAN] {msg}");
            return (AppSettings::default(), Some(msg), true);
        }
    };
    match serde_json::from_slice::<AppSettings>(&bytes) {
        Ok(mut s) => {
            s.stealth_mode = true;
            s.locale = platform_win::normalize_locale(&s.locale).to_string();
            (s, None, false)
        }
        Err(e) => {
            let bak = path.with_file_name(format!("settings.json.bak.{}", now_unix()));
            let (backup_note, unbacked) = match std::fs::rename(path, &bak) {
                Ok(()) => (format!("backed up corrupt file to {}", bak.display()), false),
                Err(re) => (format!("failed to back up corrupt file: {re}"), true),
            };
            let msg = format!("settings.json was corrupt ({e}); using defaults ({backup_note})");
            eprintln!("[PortalLAN] {msg}");
            (AppSettings::default(), Some(msg), unbacked)
        }
    }
}

fn save_settings(path: &Path, s: &AppSettings) -> Result<(), String> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

async fn save_settings_blocking(
    path: PathBuf,
    s: AppSettings,
    corrupt_unbacked: bool,
) -> Result<(), String> {
    if corrupt_unbacked {
        return Err(
            "Refusing to overwrite unreadable/corrupt settings.json because automatic backup failed"
                .into(),
        );
    }
    tokio::task::spawn_blocking(move || save_settings(&path, &s))
        .await
        .map_err(|e| e.to_string())?
}

async fn start_send_batch(
    app: AppHandle,
    node: Arc<PortalNode>,
    settings: Arc<RwLock<AppSettings>>,
    live_transfers: Arc<Mutex<Vec<TransferRowView>>>,
    toast_ids: Arc<Mutex<Vec<String>>>,
    toast_state: Arc<Mutex<ToastState>>,
    cancel_flags: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    device_id: String,
    paths: Vec<String>,
    destination: ReceiveDestination,
    from_toast_pick: bool,
) -> Result<SendBatchResponse, String> {
    let expanded = tokio::task::spawn_blocking(move || expand_send_paths(&paths))
        .await
        .map_err(|e| e.to_string())??;
    let ExpandedSendBatch {
        items,
        total_bytes,
        skipped_count,
        skipped_sample,
    } = expanded;
    let file_count = items.len();
    let is_zh = platform_win::normalize_locale(&settings.read().await.locale) == "zh-CN";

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
        if is_zh {
            format!("{first} 等 {} 个文件", items.len())
        } else {
            format!("{first} +{} more ({})", items.len() - 1, items.len())
        }
    };

    let created = now_unix();
    let row = TransferRowView {
        id: batch_id.clone(),
        batch_id: batch_id.clone(),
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

    {
        let mut guard = live_transfers.lock().await;
        guard.insert(0, row);
        trim_live_transfers(&mut guard);
    }

    // Do not clobber an active Explorer right-click picker when a send starts from the main window.
    let should_drive_toast = if from_toast_pick {
        let mut ts = toast_state.lock().await;
        ts.mode = "progress".into();
        ts.pending_paths.clear();
        ts.error = None;
        true
    } else {
        let mut ts = toast_state.lock().await;
        if ts.mode == "pick" && !ts.pending_paths.is_empty() {
            false
        } else {
            ts.mode = "progress".into();
            ts.error = None;
            true
        }
    };

    if should_drive_toast {
        let mut ids = toast_ids.lock().await;
        ids.retain(|id| id != &batch_id);
        ids.insert(0, batch_id.clone());
        ids.truncate(4);
    }

    let cancel_flag = Arc::new(AtomicBool::new(false));
    cancel_flags
        .lock()
        .await
        .insert(batch_id.clone(), cancel_flag.clone());

    if should_drive_toast {
        emit_toast_snapshot(&app, &toast_state, &toast_ids, &live_transfers, true, false).await;
    }
    let _ = app.emit("state-updated", ());

    let bid = batch_id.clone();
    tokio::spawn(async move {
        // Attempt direct reconnection transparently if the paired peer isn't currently connected.
        if !node.is_peer_online(&device_id).await {
            let _ = node.connect_paired(&device_id, None).await;
        }

        if cancel_flag.load(Ordering::SeqCst) {
            cancel_flags.lock().await.remove(&bid);
            let mut guard = live_transfers.lock().await;
            if let Some(r) = guard.iter_mut().find(|r| r.id == bid) {
                r.status = "cancelled".into();
                r.speed_bps = 0;
                r.eta_secs = None;
                r.error = Some("Transfer cancelled".into());
            }
            drop(guard);
            let is_picking = toast_state.lock().await.mode == "pick";
            if !is_picking {
                emit_toast_snapshot(&app, &toast_state, &toast_ids, &live_transfers, true, false)
                    .await;
            }
            let _ = app.emit("state-updated", ());
            return;
        }

        // Start timing only after connection establishment so reconnect latency doesn't skew ETA.
        let started = Instant::now();
        let per_file = Arc::new(std::sync::Mutex::new(HashMap::<u32, u64>::new()));
        let last_emit = Arc::new(std::sync::Mutex::new(Instant::now() - Duration::from_secs(1)));
        let (prog_tx, mut prog_rx) = tokio::sync::watch::channel::<u64>(0);

        let pf_cb = per_file.clone();
        let le_cb = last_emit.clone();
        let total_cb = total_bytes;

        let progress_cb: ProgressCallback = Arc::new(move |file_id, file_bytes| {
            let done_total = {
                let mut map = pf_cb.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(file_id, file_bytes);
                map.values().copied().sum::<u64>()
            };
            let should_emit = {
                let mut last = le_cb.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() >= Duration::from_millis(90) || done_total >= total_cb {
                    *last = Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_emit {
                let _ = prog_tx.send(done_total);
            }
        });

        // Single serialized updater task guarantees monotonic progress & smooth EMA speed.
        let app_up = app.clone();
        let live_up = live_transfers.clone();
        let tids_up = toast_ids.clone();
        let ts_up = toast_state.clone();
        let bid_up = bid.clone();
        let updater = tokio::spawn(async move {
            let mut prev_bytes = 0u64;
            let mut prev_time = started;
            let mut ema_bps = 0.0f64;
            let mut max_seen = 0u64;
            while prog_rx.changed().await.is_ok() {
                let raw_done = *prog_rx.borrow_and_update();
                let done = raw_done.min(total_cb).max(max_seen);
                max_seen = done;

                let now = Instant::now();
                let dt = now.duration_since(prev_time).as_secs_f64();
                let db = done.saturating_sub(prev_bytes);
                if dt >= 0.05 && db > 0 {
                    let inst = db as f64 / dt;
                    ema_bps = if ema_bps <= 0.0 {
                        inst
                    } else {
                        ema_bps * 0.65 + inst * 0.35
                    };
                    prev_bytes = done;
                    prev_time = now;
                }
                let speed = if ema_bps > 0.0 {
                    ema_bps as u64
                } else {
                    let elapsed = started.elapsed().as_secs_f64().max(0.05);
                    (done as f64 / elapsed) as u64
                };
                let eta = if total_cb == 0 {
                    None
                } else if speed > 0 && total_cb > done {
                    Some(((total_cb - done) as f64 / speed as f64).ceil() as u64)
                } else if done >= total_cb {
                    Some(0)
                } else {
                    None
                };

                {
                    let mut guard = live_up.lock().await;
                    if let Some(r) = guard.iter_mut().find(|r| r.id == bid_up) {
                        if r.status == "in_progress" {
                            r.bytes_done = done;
                            r.speed_bps = speed;
                            r.eta_secs = eta;
                        }
                    }
                }
                let is_picking = ts_up.lock().await.mode == "pick";
                if !is_picking {
                    emit_toast_snapshot(&app_up, &ts_up, &tids_up, &live_up, false, false).await;
                }
            }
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

        updater.abort();
        let _ = updater.await;
        cancel_flags.lock().await.remove(&bid);
        let elapsed = started.elapsed().as_secs_f64().max(0.05);
        {
            let mut guard = live_transfers.lock().await;
            if let Some(r) = guard.iter_mut().find(|r| r.id == bid) {
                match res {
                    Ok(b) => {
                        let all_delivered = b.outcomes.iter().all(|o| {
                            matches!(
                                o,
                                FileSendOutcome::Completed { .. }
                                    | FileSendOutcome::SkippedDuplicate { .. }
                            )
                        });
                        if all_delivered {
                            // Prefer real delivery outcome even if cancel raced with final commit.
                            r.status = "completed".into();
                            r.bytes_done = total_bytes;
                            r.speed_bps = (total_bytes as f64 / elapsed) as u64;
                            r.eta_secs = Some(0);
                            r.error = None;
                        } else if cancel_flag.load(Ordering::SeqCst) {
                            r.status = "cancelled".into();
                            r.speed_bps = 0;
                            r.eta_secs = None;
                            r.error = Some("Transfer cancelled".into());
                        } else {
                            let first_err = b.outcomes.iter().find_map(|o| match o {
                                FileSendOutcome::Rejected { reason, .. } => {
                                    Some(format!("Rejected by peer: {reason:?}"))
                                }
                                FileSendOutcome::Cancelled { reason, .. } => {
                                    Some(format!("Cancelled: {reason}"))
                                }
                                FileSendOutcome::Failed { error, .. } => {
                                    Some(format!("Transfer failed: {error:?}"))
                                }
                                _ => None,
                            });
                            r.status = "failed".into();
                            r.speed_bps = 0;
                            r.eta_secs = None;
                            r.error = first_err.or_else(|| Some("Some files failed to send".into()));
                        }
                    }
                    Err(e) => {
                        if cancel_flag.load(Ordering::SeqCst) {
                            r.status = "cancelled".into();
                            r.speed_bps = 0;
                            r.eta_secs = None;
                            r.error = Some("Transfer cancelled".into());
                        } else {
                            r.status = "failed".into();
                            r.speed_bps = 0;
                            r.eta_secs = None;
                            r.error = Some(e.to_string());
                        }
                    }
                }
            }
        }
        let is_picking = toast_state.lock().await.mode == "pick";
        if !is_picking {
            emit_toast_snapshot(&app, &toast_state, &toast_ids, &live_transfers, true, false).await;
        }
        let _ = app.emit("state-updated", ());
    });

    Ok(SendBatchResponse {
        batch_id,
        file_count,
        skipped_count,
        skipped_sample,
    })
}

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<LocalNodeStatus, String> {
    let settings = state.settings.read().await.clone();
    let storage = state.node.storage();
    let recv_root = storage.root_path().to_path_buf();
    let inbox_path = storage.agent_inbox_path().display().to_string();
    let temp_srv_active = state.temp_apk_server.lock().await.is_some();
    let cache_dir = state.config_root.join("cache");
    let (free, total, watermark, orphans, alt, candidate_ips, auto_start_enabled, context_menu_enabled) =
        tokio::task::spawn_blocking(move || {
            let space = storage.query_space().ok();
            let (free, total, watermark) = match space {
                Some(ref info) => (info.available_bytes, info.total_bytes, info.watermark_bytes()),
                None => (0, 0, 0),
            };
            let mut orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
            if !temp_srv_active {
                orphans = orphans.saturating_add(apk_share::reclaimable_apk_cache_bytes(&cache_dir));
            }
            let alt = default_receive_root()
                .ok()
                .and_then(|def| recommend_alternate_drive(&def));
            let ips = prioritized_candidate_ips()
                .into_iter()
                .map(|ip| ip.to_string())
                .collect::<Vec<_>>();
            let auto_start = platform_win::is_auto_start_enabled();
            let ctx_menu = platform_win::is_context_menu_enabled();
            (free, total, watermark, orphans, alt, ips, auto_start, ctx_menu)
        })
        .await
        .map_err(|e| e.to_string())?;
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
        candidate_ips,
        receive_root: recv_root.display().to_string(),
        agent_inbox_path: inbox_path,
        config_root: state.config_root.display().to_string(),
        storage_error: state.storage_error.read().await.clone(),
        ipc_error: state.ipc_error.read().await.clone(),
        settings_warning: state.settings_warning.read().await.clone(),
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
        auto_start_enabled,
        context_menu_enabled,
        stealth_mode: true,
        history_retention_days: settings.history_retention_days,
        whitelist: settings.whitelist,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        proto_version: portallan_proto::PROTO_VERSION,
        ignored_version: settings.ignored_version,
        speed_limit_mode: state.node.speed_limit_mode(),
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
        let (peer_app_version, peer_proto_version) = if online {
            state
                .node
                .peer_version(&d.device_id)
                .await
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        let (effective_speed_bps, speed_limit_source) = if online {
            state
                .node
                .effective_speed_limit(&d.device_id)
                .await
                .map(|(bps, src)| (bps, speed_source_key(src).to_string()))
                .unwrap_or((None, "unlimited".to_string()))
        } else {
            (None, "unlimited".to_string())
        };
        let remote_session_active = if online {
            state.node.is_remote_session_active(&d.device_id).await
        } else {
            false
        };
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
            peer_app_version,
            peer_proto_version,
            effective_speed_bps,
            speed_limit_source,
            remote_control_allowed: d.remote_control_allowed,
            remote_control_scopes: d.remote_control_scopes,
            remote_session_active,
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
        let name = Path::new(&h.rel_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| h.rel_path.clone());
        if let Some(live_row) = rows.iter_mut().find(|r| {
            r.id == h.id
                || (r.direction == "recv"
                    && h.direction == "recv"
                    && r.batch_id == h.batch_id
                    && match (&r.final_path, &h.final_path) {
                        (Some(rp), Some(hp)) => rp == hp,
                        _ => r.file_name == name,
                    })
                || (r.direction == "send"
                    && h.direction == "send"
                    && r.batch_id == h.batch_id)
        }) {
            // Preserve the persisted source path (folder Reveal button) for single-file sends if the live row lacks it.
            if live_row.final_path.is_none() && h.final_path.is_some() && live_row.file_name == name {
                live_row.final_path = h.final_path;
            }
            continue;
        }
        let alias = devs
            .iter()
            .find(|d| d.device_id == h.peer_device_id)
            .map(|d| d.alias.clone())
            .unwrap_or_else(|| h.peer_device_id.chars().take(8).collect());
        rows.push(TransferRowView {
            id: h.id,
            batch_id: h.batch_id,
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
    let sock: SocketAddr = addr
        .parse()
        .map_err(|_| "Address must be in IP:Port format".to_string())?;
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
        Ok(format!("Paired with {} (SAS {sas})", rec.alias))
    } else {
        Err("Initial pairing is required".into())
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
async fn pick_files(
    app: AppHandle,
    state: State<'_, AppState>,
    title: Option<String>,
) -> Result<Vec<String>, String> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    let locale = state.settings.read().await.locale.clone();
    let (default_title, filter_label) = pick_files_labels(&locale);
    let title_owned = title.unwrap_or_else(|| default_title.to_string());
    let filter_owned = filter_label.to_string();
    tokio::task::spawn_blocking(move || {
        platform_win::pick_files_dialog(hwnd, &title_owned, &filter_owned)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn pick_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    initial_dir: Option<String>,
    title: Option<String>,
) -> Result<Option<String>, String> {
    let hwnd = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    let locale = state.settings.read().await.locale.clone();
    let label = title.unwrap_or_else(|| pick_folder_default_title(&locale).to_string());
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
) -> Result<SendBatchResponse, String> {
    start_send_batch(
        app,
        state.node.clone(),
        state.settings.clone(),
        state.live_transfers.clone(),
        state.toast_ids.clone(),
        state.toast_state.clone(),
        state.cancel_flags.clone(),
        device_id,
        paths,
        destination,
        false,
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
        flag.store(true, Ordering::SeqCst);
    }
    {
        let mut guard = state.live_transfers.lock().await;
        if let Some(r) = guard.iter_mut().find(|r| r.id == batch_id) {
            if r.status == "in_progress" {
                r.status = "cancelling".into();
            }
        }
    }
    emit_toast_snapshot(
        &app,
        &state.toast_state,
        &state.toast_ids,
        &state.live_transfers,
        false,
        false,
    )
    .await;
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
) -> Result<SendBatchResponse, String> {
    let paths = {
        let ts = state.toast_state.lock().await;
        ts.pending_paths.clone()
    };
    if paths.is_empty() {
        return Err("No files pending to send".into());
    }
    let res = start_send_batch(
        app.clone(),
        state.node.clone(),
        state.settings.clone(),
        state.live_transfers.clone(),
        state.toast_ids.clone(),
        state.toast_state.clone(),
        state.cancel_flags.clone(),
        device_id,
        paths,
        destination,
        true,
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
        ts.summary_is_dir = false;
        ts.error = None;
    }
    // Clear finished transfer cards so reopening the toast doesn't replay stale rows.
    let live = state.live_transfers.lock().await;
    state.toast_ids.lock().await.retain(|id| {
        live.iter()
            .any(|r| &r.id == id && (r.status == "in_progress" || r.status == "cancelling"))
    });
    drop(live);
    if let Some(win) = app.get_webview_window("toast") {
        let _ = win.hide();
    }
    emit_toast_snapshot(
        &app,
        &state.toast_state,
        &state.toast_ids,
        &state.live_transfers,
        false,
        false,
    )
    .await;
    Ok(())
}

#[tauri::command]
async fn toast_resize(app: AppHandle, height: f64) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("toast") {
        resize_toast_height_only(&win, height);
    }
    Ok(())
}

#[tauri::command]
async fn send_clipboard_text(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    let text = tokio::task::spawn_blocking(platform_win::read_clipboard_text)
        .await
        .map_err(|e| e.to_string())??;
    if text.is_empty() {
        return Err("Clipboard does not contain text".into());
    }
    if text.len() > MAX_CLIPBOARD_UTF8_BYTES {
        return Err("CLIPBOARD_TOO_LARGE".into());
    }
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
async fn set_peer_remote_control(
    app: AppHandle,
    state: State<'_, AppState>,
    device_id: String,
    allowed: bool,
) -> Result<(), String> {
    let scopes = if allowed {
        RemoteScope::all().to_vec()
    } else {
        Vec::new()
    };
    state
        .node
        .set_peer_remote_control(&device_id, allowed, &scopes)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("state-updated", ());
    Ok(())
}

#[tauri::command]
async fn emergency_stop_remote_control(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state.node.emergency_stop_remote_control().await;
    let _ = app.emit("state-updated", ());
    Ok(())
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
    let _save_guard = state.settings_save_lock.lock().await;
    let pb = PathBuf::from(path.trim());
    // Strict validation: never silently fall back to C:\!
    let pb_open = pb.clone();
    let new_storage = tokio::task::spawn_blocking(move || -> Result<Arc<LocalFsReceiveStorage>, String> {
        validate_receive_root(&pb_open).map_err(|e| e.to_string())?;
        let storage = Arc::new(LocalFsReceiveStorage::new(pb_open).map_err(|e| e.to_string())?);
        let _ = storage.cleanup_orphans(ORPHAN_PART_TTL_SECS);
        Ok(storage)
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut next = state.settings.read().await.clone();
    next.receive_root = Some(pb.display().to_string());
    save_settings_blocking(
        state.settings_path.clone(),
        next.clone(),
        state.settings_corrupt_unbacked,
    )
    .await?;
    state.node.swap_storage(new_storage);
    *state.settings.write().await = next;
    *state.storage_error.write().await = None;
    drop(_save_guard);
    get_status(state).await
}

#[tauri::command]
async fn set_whitelist(
    state: State<'_, AppState>,
    app: AppHandle,
    dirs: Vec<String>,
) -> Result<(), String> {
    {
        let _save_guard = state.settings_save_lock.lock().await;
        let mut next = state.settings.read().await.clone();
        next.whitelist = dirs.clone();
        save_settings_blocking(
            state.settings_path.clone(),
            next.clone(),
            state.settings_corrupt_unbacked,
        )
        .await?;
        *state.settings.write().await = next;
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
    let storage = state.node.storage();
    let temp_srv_active = state.temp_apk_server.lock().await.is_some();
    let cache_dir = state.config_root.join("cache");
    let (removed, freed) = tokio::task::spawn_blocking(move || {
        let rep = storage.cleanup_orphans(0)?;
        let mut removed = rep.removed_files;
        let mut freed = rep.freed_bytes;
        if !temp_srv_active {
            let (apk_removed, apk_freed) = apk_share::clear_apk_cache(&cache_dir);
            removed = removed.saturating_add(apk_removed);
            freed = freed.saturating_add(apk_freed);
        }
        Ok::<_, portallan_core::storage::StorageError>((removed, freed))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "removed_files": removed,
        "freed_bytes": freed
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
    tokio::task::spawn_blocking(move || platform_win::set_auto_start_enabled(enabled))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_context_menu(state: State<'_, AppState>, enabled: bool) -> Result<bool, String> {
    let _save_guard = state.settings_save_lock.lock().await;
    let locale = state.settings.read().await.locale.clone();
    let actual = tokio::task::spawn_blocking(move || {
        platform_win::set_context_menu_enabled(enabled, &locale)
    })
    .await
    .map_err(|e| e.to_string())??;
    let mut next = state.settings.read().await.clone();
    next.context_menu_enabled = actual;
    save_settings_blocking(
        state.settings_path.clone(),
        next.clone(),
        state.settings_corrupt_unbacked,
    )
    .await?;
    *state.settings.write().await = next;
    Ok(actual)
}

#[tauri::command]
async fn set_locale(state: State<'_, AppState>, locale: String) -> Result<(), String> {
    let normalized = platform_win::normalize_locale(&locale).to_string();
    let (show_label, quit_label) = tray_labels(&normalized);
    if let Some((show_item, quit_item)) = state.tray_items.lock().await.as_ref() {
        let _ = show_item.set_text(show_label);
        let _ = quit_item.set_text(quit_label);
    }

    let _save_guard = state.settings_save_lock.lock().await;
    let (changed, ctx_enabled) = {
        let cur = state.settings.read().await;
        (cur.locale != normalized, cur.context_menu_enabled)
    };
    if ctx_enabled {
        let loc_ctx = normalized.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if platform_win::is_context_menu_enabled() {
                let _ = platform_win::set_context_menu_enabled(true, &loc_ctx);
            }
        })
        .await;
    }
    if changed {
        let mut next = state.settings.read().await.clone();
        next.locale = normalized;
        if !state.settings_corrupt_unbacked {
            save_settings_blocking(state.settings_path.clone(), next.clone(), false).await?;
        }
        *state.settings.write().await = next;
    }
    Ok(())
}

#[tauri::command]
async fn set_stealth_mode(enabled: bool) -> Result<(), String> {
    if enabled {
        Ok(())
    } else {
        Err("Stealth mode is always enabled and cannot be disabled.".into())
    }
}

#[tauri::command]
async fn open_path(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || platform_win::open_in_shell(Path::new(&path)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn reveal_path(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || platform_win::reveal_in_shell(Path::new(&path)))
        .await
        .map_err(|e| e.to_string())?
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

async fn persist_settings_if_safe(state: &AppState, updated: &AppSettings) {
    *state.settings.write().await = updated.clone();
    if state.settings_corrupt_unbacked {
        return;
    }
    let _guard = state.settings_save_lock.lock().await;
    let p = state.settings_path.clone();
    let cloned = updated.clone();
    let _ = save_settings_blocking(p, cloned, state.settings_corrupt_unbacked).await;
}

#[tauri::command]
async fn get_available_update(state: State<'_, AppState>) -> Result<Option<updater::UpdateInfo>, String> {
    Ok(state.available_update.read().await.clone())
}

#[tauri::command]
async fn check_for_updates(
    app: AppHandle,
    state: State<'_, AppState>,
    force: bool,
) -> Result<Option<updater::UpdateInfo>, String> {
    let now = now_unix();
    let (etag, ignored) = {
        let s = state.settings.read().await;
        (if force { None } else { s.update_etag.clone() }, s.ignored_version.clone())
    };
    let outcome = tokio::task::spawn_blocking(move || {
        updater::check_latest_release(env!("CARGO_PKG_VERSION"), etag.as_deref())
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut s_new = state.settings.read().await.clone();
    s_new.last_update_check_unix = Some(now);
    match outcome {
        updater::UpdateCheckResult::UpdateAvailable(info) => {
            if info.etag.is_some() {
                s_new.update_etag = info.etag.clone();
            }
            if force {
                s_new.snoozed_until_unix = None;
            }
            persist_settings_if_safe(&state, &s_new).await;
            let skip = !force
                && ignored.as_deref().is_some_and(|ig| {
                    ig.trim_start_matches('v') == info.version.trim_start_matches('v')
                });
            if skip {
                return Ok(None);
            }
            *state.available_update.write().await = Some(info.clone());
            let _ = app.emit("update-available", info.clone());
            Ok(Some(info))
        }
        updater::UpdateCheckResult::UpToDate { etag: new_etag } => {
            if new_etag.is_some() {
                s_new.update_etag = new_etag;
            }
            persist_settings_if_safe(&state, &s_new).await;
            *state.available_update.write().await = None;
            Ok(None)
        }
        updater::UpdateCheckResult::NotModified => {
            persist_settings_if_safe(&state, &s_new).await;
            Ok(state.available_update.read().await.clone())
        }
    }
}

#[tauri::command]
async fn snooze_update(state: State<'_, AppState>) -> Result<(), String> {
    let mut s_new = state.settings.read().await.clone();
    s_new.snoozed_until_unix = Some(now_unix() + 86_400);
    persist_settings_if_safe(&state, &s_new).await;
    *state.available_update.write().await = None;
    Ok(())
}

#[tauri::command]
async fn ignore_update_version(state: State<'_, AppState>, version: String) -> Result<(), String> {
    let mut s_new = state.settings.read().await.clone();
    s_new.ignored_version = Some(version.trim_start_matches(['v', 'V']).to_string());
    s_new.snoozed_until_unix = None;
    persist_settings_if_safe(&state, &s_new).await;
    *state.available_update.write().await = None;
    Ok(())
}

#[tauri::command]
async fn reset_ignored_update(state: State<'_, AppState>) -> Result<(), String> {
    let mut s_new = state.settings.read().await.clone();
    s_new.ignored_version = None;
    s_new.snoozed_until_unix = None;
    persist_settings_if_safe(&state, &s_new).await;
    Ok(())
}

#[tauri::command]
async fn open_release_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/QinIndexCode/PortalLAN/")
        || url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"')
    {
        return Err("Blocked non-official URL.".into());
    }
    tokio::task::spawn_blocking(move || platform_win::open_in_shell(Path::new(&url)))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn download_and_share_latest_apk(state: State<'_, AppState>) -> Result<apk_share::TempShareInfo, String> {
    let cache_dir = state.config_root.join("cache");
    let (apk, ips) = tokio::task::spawn_blocking(move || {
        let apk = apk_share::fetch_latest_official_apk(&cache_dir, env!("CARGO_PKG_VERSION"))?;
        let ips: Vec<String> = prioritized_candidate_ips()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect();
        Ok::<_, String>((apk, ips))
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Some(old) = state.temp_apk_server.lock().await.take() {
        old.stop();
    }
    let handle = apk_share::start_temp_apk_server(apk, ips, apk_share::TEMP_SHARE_TTL_SECS).await?;
    let info = handle.info.clone();
    *state.temp_apk_server.lock().await = Some(handle);
    Ok(info)
}

#[tauri::command]
async fn pick_and_share_local_apk(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Option<apk_share::TempShareInfo>, String> {
    let locale = state.settings.read().await.locale.clone();
    let (title_ref, filter_ref) = i18n::pick_apk_dialog_labels(&locale);
    let title = title_ref.to_string();
    let filter_label = filter_ref.to_string();
    let hwnd = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    let picked = tokio::task::spawn_blocking(move || {
        platform_win::pick_files_dialog(hwnd, &title, &filter_label)
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some(first) = picked.into_iter().next() else {
        return Ok(None);
    };
    let p = PathBuf::from(&first);
    let (apk, ips) = tokio::task::spawn_blocking(move || {
        let apk = apk_share::prepare_local_apk(&p)?;
        let ips: Vec<String> = prioritized_candidate_ips()
            .into_iter()
            .map(|ip| ip.to_string())
            .collect();
        Ok::<_, String>((apk, ips))
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Some(old) = state.temp_apk_server.lock().await.take() {
        old.stop();
    }
    let handle = apk_share::start_temp_apk_server(apk, ips, apk_share::TEMP_SHARE_TTL_SECS).await?;
    let info = handle.info.clone();
    *state.temp_apk_server.lock().await = Some(handle);
    Ok(Some(info))
}

#[tauri::command]
async fn stop_temp_apk_server(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(old) = state.temp_apk_server.lock().await.take() {
        old.stop();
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
async fn set_speed_limit_mode(
    app: AppHandle,
    state: State<'_, AppState>,
    mode: SpeedLimitMode,
) -> Result<SpeedLimitMode, String> {
    let normalized = mode.normalized();
    let mut s_new = state.settings.read().await.clone();
    s_new.speed_limit_mode = normalized;
    persist_settings_if_safe(&state, &s_new).await;
    state.node.set_speed_limit_mode(normalized).await;
    let _ = app.emit("state-updated", ());
    Ok(normalized)
}

#[tauri::command]
async fn apply_window_theme(app: AppHandle, window: tauri::WebviewWindow, theme: String) -> Result<bool, String> {
    let is_dark = theme == "dark";
    let mut rounded = false;
    if let Ok(hwnd) = window.hwnd() {
        rounded = platform_win::apply_dwm_frame(hwnd.0 as isize, is_dark, false);
    }
    for label in ["main", "toast"] {
        if let Some(w) = app.get_webview_window(label) {
            if let Ok(hwnd) = w.hwnd() {
                let r = platform_win::apply_dwm_frame(hwnd.0 as isize, is_dark, false);
                if label == window.label() {
                    rounded = r;
                }
            }
        }
    }
    Ok(rounded)
}

#[tauri::command]
async fn hide_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
    Ok(())
}

#[tauri::command]
async fn quit_app(app: AppHandle) -> Result<(), String> {
    app.exit(0);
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
        for attempt in 0..50 {
            if ipc::try_send_ipc(&cfg_root, action, &cli_send_paths) {
                return;
            }
            let delay_ms = if attempt < 10 {
                80
            } else if attempt < 30 {
                150
            } else {
                250
            };
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        return;
    }

    let settings_path = cfg_root.join("settings.json");
    let (settings, settings_warning, settings_corrupt_unbacked) = load_settings(&settings_path);
    let initial_locale = settings.locale.clone();
    if settings.context_menu_enabled {
        let _ = platform_win::set_context_menu_enabled(true, &initial_locale);
    }
    platform_win::refresh_auto_start_if_enabled();

    let default_root = default_receive_root().expect("failed to resolve Known Folder Downloads");
    let (recv_root, initial_storage_err) = match settings.receive_root.as_ref() {
        Some(custom) => {
            let p = PathBuf::from(custom);
            match validate_receive_root(&p) {
                Ok(()) => (p, None),
                Err(e) => {
                    // Never silently overwrite custom path or fall back to C:\!
                    (
                        p,
                        Some(format!(
                            "Custom receive directory unavailable (did not fall back to C:): {e}"
                        )),
                    )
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

    let (storage, initial_storage_err): (Arc<dyn ReceiveStorage>, Option<String>) =
        if let Some(reason) = initial_storage_err {
            (
                Arc::new(UnavailableReceiveStorage {
                    root: recv_root.clone(),
                    reason: reason.clone(),
                }),
                Some(reason),
            )
        } else {
            match LocalFsReceiveStorage::new(recv_root.clone()) {
                Ok(fs) => (Arc::new(fs), None),
                Err(e) => {
                    let reason = format!(
                        "Receive directory unavailable (did not fall back to C:): {e}"
                    );
                    (
                        Arc::new(UnavailableReceiveStorage {
                            root: recv_root.clone(),
                            reason: reason.clone(),
                        }),
                        Some(reason),
                    )
                }
            }
        };
    if initial_storage_err.is_none() {
        let _ = storage.cleanup_orphans(ORPHAN_PART_TTL_SECS);
    }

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
    #[cfg(windows)]
    node.set_remote_executor(Arc::new(remote_win::WindowsRemoteExecutor::new()));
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

    let ipc_error: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
    let tray_items: Arc<Mutex<Option<(MenuItem<tauri::Wry>, MenuItem<tauri::Wry>)>>> =
        Arc::new(Mutex::new(None));
    let settings_arc = Arc::new(RwLock::new(settings));
    let temp_apk_server: Arc<Mutex<Option<apk_share::TempApkServerHandle>>> =
        Arc::new(Mutex::new(None));
    let available_update: Arc<RwLock<Option<updater::UpdateInfo>>> =
        Arc::new(RwLock::new(None));
    let app_state = AppState {
        config_root: cfg_root.clone(),
        settings_path,
        settings: settings_arc.clone(),
        settings_corrupt_unbacked,
        settings_warning: Arc::new(RwLock::new(settings_warning)),
        settings_save_lock: Arc::new(Mutex::new(())),
        tray_items: tray_items.clone(),
        node: node.clone(),
        mcp_state: mcp_state.clone(),
        mcp_handle: mcp_handle.clone(),
        ipc_handle: ipc_handle.clone(),
        storage_error: Arc::new(RwLock::new(initial_storage_err)),
        ipc_error: ipc_error.clone(),
        live_transfers: live_transfers.clone(),
        toast_ids: toast_ids.clone(),
        toast_state: toast_state.clone(),
        cancel_flags,
        confirm_waiters: confirm_waiters.clone(),
        sas_waiters: sas_waiters.clone(),
        temp_apk_server: temp_apk_server.clone(),
        available_update: available_update.clone(),
    };

    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            let handle = app.handle().clone();
            // Apply native Windows 11 rounded corners immediately on both windows.
            for label in ["main", "toast"] {
                if let Some(w) = app.get_webview_window(label) {
                    if let Ok(hwnd) = w.hwnd() {
                        let _ = platform_win::apply_dwm_frame(hwnd.0 as isize, false, false);
                    }
                }
            }
            if hidden_start {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            } else if let Some(win) = app.get_webview_window("main") {
                position_near_tray(&win);
            }

            // Build system tray icon & menu.
            let (show_label, quit_label) = tray_labels(&initial_locale);
            let show_item = MenuItemBuilder::with_id("show", show_label).build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", quit_label).build(app)?;
            if let Ok(mut guard) = tray_items.try_lock() {
                *guard = Some((show_item.clone(), quit_item.clone()));
            }
            let menu = MenuBuilder::new(app)
                .items(&[&show_item, &quit_item])
                .build()?;
            let _tray = TrayIconBuilder::new()
                .tooltip("PortalLAN")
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
                        let app_q = app.clone();
                        let live_q = app.state::<AppState>().live_transfers.clone();
                        tauri::async_runtime::spawn(async move {
                            let has_active = live_q.lock().await.iter().any(|r| {
                                r.status == "in_progress" || r.status == "cancelling"
                            });
                            if has_active {
                                if let Some(w) = app_q.get_webview_window("main") {
                                    position_near_tray(&w);
                                    let _ = w.show();
                                    let _ = w.set_focus();
                                }
                                let _ = app_q.emit("quit-confirm-request", ());
                            } else {
                                app_q.exit(0);
                            }
                        });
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

            let ipc_err_bg = ipc_error.clone();
            let settings_ipc = settings_arc.clone();
            tauri::async_runtime::spawn(async move {
                match ipc::start_ipc_server(cfg_ipc, ipc_tx).await {
                    Ok(ih) => *ipc_handle_bg.lock().await = Some(ih),
                    Err(e) => {
                        let msg = format!("IPC listen failed: {e}");
                        eprintln!("[PortalLAN] single-instance IPC server failed: {e}");
                        *ipc_err_bg.write().await = Some(msg.clone());
                        let _ = app_ipc.emit("state-updated", ());
                    }
                }
                let mut buffered = Vec::<String>::new();
                loop {
                    let next_cmd = if buffered.is_empty() {
                        ipc_rx.recv().await
                    } else {
                        match tokio::time::timeout(Duration::from_millis(220), ipc_rx.recv()).await {
                            Ok(v) => v,
                            Err(_) => {
                                let incoming = std::mem::take(&mut buffered);
                                let batch = {
                                    let st = ts_ipc.lock().await;
                                    if st.mode == "pick" && !st.pending_paths.is_empty() {
                                        let mut merged = st.pending_paths.clone();
                                        for p in incoming {
                                            if !merged.iter().any(|e| e == &p) {
                                                merged.push(p);
                                            }
                                        }
                                        merged
                                    } else {
                                        incoming
                                    }
                                };
                                let locale = settings_ipc.read().await.locale.clone();
                                let fallback_label = i18n::shell_items_fallback(&locale, batch.len());
                                let summary = tokio::task::spawn_blocking({
                                    let b = batch.clone();
                                    move || summarize_shell_paths(&b, &locale)
                                })
                                .await
                                .unwrap_or((batch.len(), 0, false, fallback_label, false));
                                {
                                    let mut st = ts_ipc.lock().await;
                                    st.mode = "pick".into();
                                    st.pending_paths = batch;
                                    st.summary_count = summary.0;
                                    st.summary_bytes = summary.1;
                                    st.summary_size_capped = summary.2;
                                    st.summary_label = summary.3;
                                    st.summary_is_dir = summary.4;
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
                let init_speed_mode = handle_bg
                    .state::<AppState>()
                    .settings
                    .read()
                    .await
                    .speed_limit_mode;
                node_bg.set_speed_limit_mode(init_speed_mode).await;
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
                            let _ = tokio::task::spawn_blocking(move || {
                                platform_win::write_clipboard_text(&text)
                            })
                            .await;
                        }
                        NodeEvent::FileReceived {
                            peer_device_id,
                            batch_id,
                            file_id,
                            final_path,
                            final_name,
                            bytes_received,
                            destination,
                            source,
                        } => {
                            let alias = node_bg
                                .db()
                                .get_paired_device(&peer_device_id)
                                .ok()
                                .flatten()
                                .map(|d| d.alias)
                                .unwrap_or_else(|| peer_device_id.chars().take(8).collect());
                            let rid = format!("recv-{batch_id}-{file_id}");
                            let row = TransferRowView {
                                id: rid.clone(),
                                batch_id,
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
                            {
                                let mut guard = live_ev.lock().await;
                                guard.insert(0, row);
                                trim_live_transfers(&mut guard);
                            }
                            // Show bottom-right receipt toast unless user is actively picking a target device.
                            let is_picking = ts_ev.lock().await.mode == "pick";
                            if !is_picking {
                                {
                                    let mut ids = tids_ev.lock().await;
                                    ids.retain(|id| id != &rid);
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
                        NodeEvent::EffectiveSpeedLimitChanged {
                            peer_device_id,
                            effective_bps,
                            source,
                        } => {
                            let peer_alias = node_bg
                                .db()
                                .get_paired_device(&peer_device_id)
                                .ok()
                                .flatten()
                                .map(|d| d.alias)
                                .unwrap_or_else(|| peer_device_id.chars().take(8).collect());
                            let _ = handle_bg.emit(
                                "speed-limit-changed",
                                serde_json::json!({
                                    "peer_device_id": peer_device_id,
                                    "peer_alias": peer_alias,
                                    "effective_bps": effective_bps,
                                    "source": speed_source_key(source),
                                }),
                            );
                        }
                        _ => {}
                    }
                    let _ = handle_bg.emit("state-updated", ());
                }
            });

            // Quiet startup update check (5s delay, 24h interval, ETag cached, respects snooze & ignore).
            let handle_upd = handle.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let st = handle_upd.state::<AppState>();
                let now = now_unix();
                let (should_check, etag, ignored) = {
                    let s = st.settings.read().await;
                    let snoozed = s.snoozed_until_unix.is_some_and(|t| now < t);
                    let recent = s
                        .last_update_check_unix
                        .is_some_and(|t| now.saturating_sub(t) < 86_400);
                    (!snoozed && !recent, s.update_etag.clone(), s.ignored_version.clone())
                };
                if !should_check {
                    return;
                }
                let res = tokio::task::spawn_blocking(move || {
                    updater::check_latest_release(env!("CARGO_PKG_VERSION"), etag.as_deref())
                })
                .await;
                if let Ok(Ok(outcome)) = res {
                    let mut s_new = st.settings.read().await.clone();
                    s_new.last_update_check_unix = Some(now);
                    match outcome {
                        updater::UpdateCheckResult::UpdateAvailable(info) => {
                            if info.etag.is_some() {
                                s_new.update_etag = info.etag.clone();
                            }
                            let skip = ignored.as_deref().is_some_and(|ig| {
                                ig.trim_start_matches('v') == info.version.trim_start_matches('v')
                            });
                            persist_settings_if_safe(&st, &s_new).await;
                            if !skip {
                                *st.available_update.write().await = Some(info.clone());
                                let _ = handle_upd.emit("update-available", info);
                            }
                        }
                        updater::UpdateCheckResult::UpToDate { etag: new_etag } => {
                            if new_etag.is_some() {
                                s_new.update_etag = new_etag;
                            }
                            persist_settings_if_safe(&st, &s_new).await;
                        }
                        updater::UpdateCheckResult::NotModified => {
                            persist_settings_if_safe(&st, &s_new).await;
                        }
                    }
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
            set_peer_remote_control,
            emergency_stop_remote_control,
            set_receive_policy,
            revoke_device,
            set_receive_root,
            set_whitelist,
            cleanup_orphans,
            clear_history,
            set_auto_start,
            set_context_menu,
            set_locale,
            set_stealth_mode,
            open_path,
            reveal_path,
            respond_mcp_confirm,
            respond_sas_confirm,
            get_bridge_config_snippet,
            get_available_update,
            check_for_updates,
            snooze_update,
            ignore_update_version,
            reset_ignored_update,
            open_release_url,
            download_and_share_latest_apk,
            pick_and_share_local_apk,
            stop_temp_apk_server,
            set_speed_limit_mode,
            apply_window_theme,
            hide_window,
            quit_app,
        ])
        .build(tauri::generate_context!())
        .expect("error while building PortalLAN desktop")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                let state = app.state::<AppState>();
                let mcp_handle = state.mcp_handle.clone();
                let ipc_handle = state.ipc_handle.clone();
                let apk_srv = state.temp_apk_server.clone();
                let node = state.node.clone();
                let _ = tauri::async_runtime::block_on(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        if let Some(s) = apk_srv.lock().await.take() {
                            s.stop();
                        }
                        if let Some(mh) = mcp_handle.lock().await.take() {
                            mh.shutdown();
                        }
                        if let Some(ih) = ipc_handle.lock().await.take() {
                            ih.shutdown();
                        }
                        node.shutdown().await;
                    })
                    .await;
                });
            }
        });
}
