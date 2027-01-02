uniffi::setup_scaffolding!();

use portallan_core::storage::{
    db::{now_unix, ReceivePolicy, StateDb},
    LocalFsReceiveStorage, ReceiveStorage, SpaceProvider, StorageError, VolumeSpaceInfo,
};
use portallan_core::transfer::rate::SpeedLimitSource;
use portallan_core::transfer::{FileSendOutcome, SendItem, SendSource};
use portallan_core::{NodeConfig, NodeEvent, PortalNode};
use portallan_crypto::identity::short_fingerprint_for_id;
use portallan_crypto::{CryptoError, KeystoreVault, SecretVaultData};
use portallan_mcp::{GuardPolicy, McpServer, McpServerHandle, McpState};
use portallan_proto::message::{
    DeviceKind, PointerButtonAction, ReceiveDestination, RemoteCommand, RemoteControlCaps,
    RemotePointerMsg, RemoteScope, SpeedLimitMode, TransferSource,
};
use portallan_proto::ORPHAN_PART_TTL_SECS;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::runtime::Runtime;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("{msg}")]
    Core { msg: String },
    #[error("unsupported on this platform: {msg}")]
    Unsupported { msg: String },
}

impl From<String> for FfiError {
    fn from(msg: String) -> Self {
        Self::Core { msg }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSpaceInfo {
    pub volume_key: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub is_system_volume: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSpaceSummary {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub watermark_bytes: u64,
    pub reclaimable_orphan_bytes: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiDeviceInfo {
    pub device_id: String,
    pub alias: String,
    pub device_kind: String,
    pub short_fingerprint: String,
    pub online: bool,
    pub last_addr: Option<String>,
    pub last_seen_unix: i64,
    pub receive_policy: String,
    pub agent_send_allowed: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiQrTicket {
    pub uri: String,
    pub candidate_ips: Vec<String>,
    pub port: u16,
    pub expires_at_unix: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiMcpInfo {
    pub url: String,
    pub token: String,
    pub config_path: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiTransferSummary {
    pub id: String,
    pub peer_device_id: String,
    pub direction: String,
    pub rel_path: String,
    pub final_path: Option<String>,
    pub size_bytes: u64,
    pub status: String,
    pub source: String,
    pub destination: String,
    pub created_at_unix: i64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSendResult {
    pub batch_id: String,
    pub completed_count: u32,
    pub failed_count: u32,
    pub cancelled_count: u32,
    pub message: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSpeedLimitMode {
    /// "unlimited" | "auto" | "balanced" | "gentle" | "custom"
    pub kind: String,
    /// Present only when `kind == "custom"` (already clamped to >= 1 MiB/s by the core).
    pub custom_bps: Option<u64>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiSpeedLimit {
    /// Effective negotiated send limit in bytes/sec (`None` = unlimited).
    pub effective_bps: Option<u64>,
    /// "unlimited" | "local" | "peer" | "both" | "auto"
    pub source: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiRemoteCaps {
    pub media: bool,
    pub presentation: bool,
    pub power: bool,
    pub pointer: bool,
    pub text_input: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiRemoteAck {
    pub ok: bool,
    /// "not_supported" | "unauthorized" | "rate_limited" | "ui_privilege_blocked" |
    /// "platform_error" | "invalid_input"; absent when `ok == true`.
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FfiEvent {
    pub kind: String, // "peer_connected" | "peer_disconnected" | "file_received" | "text_received"
    pub peer_device_id: String,
    pub primary_text: String,
    pub secondary_text: Option<String>,
    pub bytes: u64,
    pub destination: String,
    pub source: String,
    pub as_clipboard: bool,
}

/// Implemented in Kotlin using Android Keystore AES-256-GCM (StrongBox preferred, TEE fallback)
/// wrapping the Rust SecretVaultData envelope inside `noBackupFilesDir`.
#[uniffi::export(callback_interface)]
pub trait AndroidKeystoreBridge: Send + Sync {
    fn load_wrapped_vault(&self) -> Result<Option<Vec<u8>>, FfiError>;
    fn save_wrapped_vault(&self, data: Vec<u8>) -> Result<(), FfiError>;
}

/// Implemented in Kotlin to prompt the user to verify the 6-digit SAS code during manual pairing.
#[uniffi::export(callback_interface)]
pub trait SasConfirmCallback: Send + Sync {
    fn confirm_sas(&self, sas_code: String, peer_label: String) -> bool;
}

/// Implemented in Kotlin using `StorageManager.getAllocatableBytes` (fallback `StatFs.availableBytes`).
#[uniffi::export(callback_interface)]
pub trait AndroidSpaceBridge: Send + Sync {
    fn query_space(&self, path: String) -> FfiSpaceInfo;
}

/// Implemented in Kotlin to stream `content://` URIs when `openFileDescriptor().detachFd()` is unavailable.
#[uniffi::export(callback_interface)]
pub trait ByteStreamReader: Send + Sync {
    fn read_chunk(&self, max_len: u32) -> Result<Vec<u8>, FfiError>;
}

/// Optional Kotlin callback to atomically publish a verified staged file into `MediaStore.Downloads` (`IS_PENDING=1->0`).
#[uniffi::export(callback_interface)]
pub trait AndroidEventSink: Send + Sync {
    fn on_event(&self, event: FfiEvent);
}

struct BridgedVault {
    bridge: Box<dyn AndroidKeystoreBridge>,
}

impl KeystoreVault for BridgedVault {
    fn load(&self) -> Result<Option<SecretVaultData>, CryptoError> {
        let Some(raw) = self
            .bridge
            .load_wrapped_vault()
            .map_err(|e| CryptoError::Vault(format!("keystore load failed: {e}")))?
        else {
            return Ok(None);
        };
        let parsed: SecretVaultData = serde_json::from_slice(&raw)
            .map_err(|e| CryptoError::Vault(format!("invalid wrapped vault JSON: {e}")))?;
        Ok(Some(parsed))
    }

    fn save(&self, data: &SecretVaultData) -> Result<(), CryptoError> {
        let raw = serde_json::to_vec(data)
            .map_err(|e| CryptoError::Vault(format!("failed serializing vault: {e}")))?;
        self.bridge
            .save_wrapped_vault(raw)
            .map_err(|e| CryptoError::Vault(e.to_string()))
    }
}

struct BridgedSpaceProvider {
    bridge: Box<dyn AndroidSpaceBridge>,
}

impl SpaceProvider for BridgedSpaceProvider {
    fn query_space(&self, path: &Path) -> Result<VolumeSpaceInfo, StorageError> {
        let info = self.bridge.query_space(path.display().to_string());
        Ok(VolumeSpaceInfo {
            volume_key: info.volume_key,
            total_bytes: info.total_bytes,
            available_bytes: info.available_bytes,
            is_system_volume: info.is_system_volume,
        })
    }
}

struct CallbackAsyncReader {
    reader: Arc<Box<dyn ByteStreamReader>>,
    pending: Vec<u8>,
    offset: usize,
    eof: bool,
}

impl CallbackAsyncReader {
    fn new(reader: Box<dyn ByteStreamReader>) -> Self {
        Self {
            reader: Arc::new(reader),
            pending: Vec::new(),
            offset: 0,
            eof: false,
        }
    }
}

impl AsyncRead for CallbackAsyncReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.pending.len() {
            let take = (self.pending.len() - self.offset).min(buf.remaining());
            buf.put_slice(&self.pending[self.offset..self.offset + take]);
            self.offset += take;
            return Poll::Ready(Ok(()));
        }
        if self.eof {
            return Poll::Ready(Ok(()));
        }
        let max_len = buf.remaining().max(1).min(64 * 1024) as u32;
        let is_mt = tokio::runtime::Handle::try_current()
            .map(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
            .unwrap_or(false);
        let chunk_res = if is_mt {
            tokio::task::block_in_place(|| self.reader.read_chunk(max_len))
        } else {
            self.reader.read_chunk(max_len)
        };
        match chunk_res {
            Ok(chunk) if chunk.is_empty() => {
                self.eof = true;
                Poll::Ready(Ok(()))
            }
            Ok(chunk) => {
                let take = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..take]);
                self.pending = chunk;
                self.offset = take;
                Poll::Ready(Ok(()))
            }
            Err(e) => Poll::Ready(Err(io::Error::other(e.to_string()))),
        }
    }
}

fn parse_destination(s: &str) -> ReceiveDestination {
    if s == "agent_inbox" {
        ReceiveDestination::AgentInbox
    } else {
        ReceiveDestination::Default
    }
}

fn parse_source(s: &str) -> TransferSource {
    if s == "mcp" {
        TransferSource::Mcp
    } else {
        TransferSource::User
    }
}

fn parse_speed_limit_mode(mode_kind: &str, custom_bps: u64) -> Result<SpeedLimitMode, FfiError> {
    match mode_kind.trim().to_ascii_lowercase().as_str() {
        "unlimited" => Ok(SpeedLimitMode::Unlimited),
        "auto" => Ok(SpeedLimitMode::Auto),
        "balanced" => Ok(SpeedLimitMode::Balanced),
        "gentle" => Ok(SpeedLimitMode::Gentle),
        "custom" => Ok(SpeedLimitMode::Custom { bps: custom_bps }),
        other => Err(FfiError::Core {
            msg: format!(
                "unsupported speed limit mode: '{other}' (expected unlimited|auto|balanced|gentle|custom)"
            ),
        }),
    }
}

fn speed_mode_to_ffi(mode: SpeedLimitMode) -> FfiSpeedLimitMode {
    let normalized = mode.normalized();
    match normalized {
        SpeedLimitMode::Unlimited => FfiSpeedLimitMode {
            kind: "unlimited".into(),
            custom_bps: None,
        },
        SpeedLimitMode::Auto => FfiSpeedLimitMode {
            kind: "auto".into(),
            custom_bps: None,
        },
        SpeedLimitMode::Balanced => FfiSpeedLimitMode {
            kind: "balanced".into(),
            custom_bps: None,
        },
        SpeedLimitMode::Gentle => FfiSpeedLimitMode {
            kind: "gentle".into(),
            custom_bps: None,
        },
        SpeedLimitMode::Custom { bps } => FfiSpeedLimitMode {
            kind: "custom".into(),
            custom_bps: Some(bps),
        },
    }
}

fn speed_source_to_str(source: SpeedLimitSource) -> String {
    match source {
        SpeedLimitSource::Unlimited => "unlimited",
        SpeedLimitSource::Local => "local",
        SpeedLimitSource::Peer => "peer",
        SpeedLimitSource::Both => "both",
        SpeedLimitSource::Auto => "auto",
    }
    .to_string()
}

fn remote_caps_to_ffi(caps: RemoteControlCaps) -> FfiRemoteCaps {
    FfiRemoteCaps {
        media: caps.media,
        presentation: caps.presentation,
        power: caps.power,
        pointer: caps.pointer,
        text_input: caps.text_input,
    }
}

fn remote_scope_to_str(scope: RemoteScope) -> &'static str {
    match scope {
        RemoteScope::Media => "media",
        RemoteScope::Presentation => "presentation",
        RemoteScope::Power => "power",
        RemoteScope::Pointer => "pointer",
    }
}

fn parse_remote_command(cmd_kind: &str) -> Result<RemoteCommand, FfiError> {
    RemoteCommand::parse_strict(cmd_kind).ok_or_else(|| FfiError::Core {
        msg: format!(
            "unsupported remote command: '{}' (expected whitelisted RemoteCommand kind)",
            cmd_kind.trim()
        ),
    })
}

fn parse_pointer_button(button: Option<String>) -> Result<Option<PointerButtonAction>, FfiError> {
    match button {
        None => Ok(None),
        Some(raw) => {
            if raw.trim().is_empty() {
                return Ok(None);
            }
            PointerButtonAction::parse_strict(&raw)
                .map(Some)
                .ok_or_else(|| FfiError::Core {
                    msg: format!(
                        "unsupported pointer button: '{}' (expected left_down|left_up|left_click|right_click|middle_click|release_all)",
                        raw.trim()
                    ),
                })
        }
    }
}

fn kind_to_str(k: DeviceKind) -> String {
    match k {
        DeviceKind::Windows => "windows",
        DeviceKind::Android => "android",
        DeviceKind::Linux => "linux",
        DeviceKind::MacOs => "mac_os",
        DeviceKind::Other => "other",
    }
    .to_string()
}

fn policy_to_str(p: ReceivePolicy) -> String {
    match p {
        ReceivePolicy::Ask => "ask",
        ReceivePolicy::Auto => "auto",
        ReceivePolicy::Reject => "reject",
    }
    .to_string()
}

fn dest_to_str(d: ReceiveDestination) -> String {
    match d {
        ReceiveDestination::Default => "default",
        ReceiveDestination::AgentInbox => "agent_inbox",
    }
    .to_string()
}

fn source_to_str(s: TransferSource) -> String {
    match s {
        TransferSource::User => "user",
        TransferSource::Mcp => "mcp",
    }
    .to_string()
}

fn summarize_batch(batch_id: String, res: Result<portallan_core::BatchSendResult, portallan_core::CoreError>) -> Result<FfiSendResult, FfiError> {
    let b = res.map_err(|e| FfiError::Core { msg: e.to_string() })?;
    let mut completed = 0u32;
    let mut failed = 0u32;
    let mut cancelled = 0u32;
    let mut notes = Vec::new();
    for o in b.outcomes {
        match o {
            FileSendOutcome::Completed { final_name, .. } => {
                completed += 1;
                notes.push(format!("ok:{final_name}"));
            }
            FileSendOutcome::SkippedDuplicate { rel_path, .. } => {
                completed += 1;
                notes.push(format!("dup:{rel_path}"));
            }
            FileSendOutcome::Cancelled { reason, .. } => {
                cancelled += 1;
                notes.push(format!("cancel:{reason}"));
            }
            FileSendOutcome::Rejected { reason, .. } => {
                failed += 1;
                notes.push(format!("reject:{reason:?}"));
            }
            FileSendOutcome::Failed { error, .. } => {
                failed += 1;
                notes.push(format!("err:{error:?}"));
            }
        }
    }
    Ok(FfiSendResult {
        batch_id,
        completed_count: completed,
        failed_count: failed,
        cancelled_count: cancelled,
        message: notes.join("; "),
    })
}

#[derive(uniffi::Object)]
pub struct PortalLanClient {
    rt: Runtime,
    node: Arc<PortalNode>,
    config_dir: PathBuf,
    event_queue: Arc<Mutex<Vec<FfiEvent>>>,
    mcp_handle: Mutex<Option<McpServerHandle>>,
    mcp_state: Mutex<Option<Arc<McpState>>>,
}

#[uniffi::export]
impl PortalLanClient {
    #[uniffi::constructor]
    pub fn new(
        device_name: String,
        config_dir: String,
        staging_receive_dir: String,
        preferred_tcp_port: u16,
        preferred_udp_port: u16,
        enable_udp_discovery: bool,
        keystore: Box<dyn AndroidKeystoreBridge>,
        space_bridge: Box<dyn AndroidSpaceBridge>,
        event_sink: Option<Box<dyn AndroidEventSink>>,
    ) -> Result<Arc<Self>, FfiError> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;

        let cfg_path = PathBuf::from(&config_dir);
        std::fs::create_dir_all(&cfg_path).map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let db = StateDb::open(&cfg_path.join("state.db"))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let _ = db.prune_expired_pending(now_unix());

        let space_provider: Arc<dyn SpaceProvider> = Arc::new(BridgedSpaceProvider {
            bridge: space_bridge,
        });
        let storage: Arc<dyn ReceiveStorage> = Arc::new(
            LocalFsReceiveStorage::with_space_provider(PathBuf::from(staging_receive_dir), space_provider)
                .map_err(|e| FfiError::Core { msg: e.to_string() })?,
        );
        let _ = storage.cleanup_orphans(ORPHAN_PART_TTL_SECS);

        let vault = Arc::new(BridgedVault { bridge: keystore });
        let cfg = NodeConfig {
            device_name,
            device_kind: DeviceKind::Android,
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            preferred_tcp_port,
            enable_udp_discovery,
            udp_port: preferred_udp_port,
            guest_web_enabled: false,
        };
        let node = Arc::new(
            PortalNode::new(cfg, vault, db, storage)
                .map_err(|e| FfiError::Core { msg: e.to_string() })?,
        );

        let event_queue = Arc::new(Mutex::new(Vec::<FfiEvent>::new()));
        let eq_bg = event_queue.clone();
        let mut rx = node.subscribe();
        let has_sink = event_sink.is_some();
        let sink_lanes = event_sink.map(|sink| {
            let sink = Arc::new(sink);
            let sink_fast = sink.clone();
            let (fast_tx, mut fast_rx) = tokio::sync::mpsc::channel::<FfiEvent>(64);
            let _ = std::thread::Builder::new()
                .name("portallan-event-fast".into())
                .spawn(move || {
                    while let Some(ev) = fast_rx.blocking_recv() {
                        sink_fast.on_event(ev);
                    }
                });
            let (file_tx, mut file_rx) = tokio::sync::mpsc::unbounded_channel::<FfiEvent>();
            let _ = std::thread::Builder::new()
                .name("portallan-event-file".into())
                .spawn(move || {
                    while let Some(ev) = file_rx.blocking_recv() {
                        sink.on_event(ev);
                    }
                });
            (fast_tx, file_tx)
        });
        rt.spawn(async move {
            loop {
                let ev = match rx.recv().await {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let ffi_ev = match ev {
                    NodeEvent::PeerConnected { device_id } => FfiEvent {
                        kind: "peer_connected".into(),
                        peer_device_id: device_id,
                        primary_text: String::new(),
                        secondary_text: None,
                        bytes: 0,
                        destination: "default".into(),
                        source: "user".into(),
                        as_clipboard: false,
                    },
                    NodeEvent::PeerDisconnected { device_id } => FfiEvent {
                        kind: "peer_disconnected".into(),
                        peer_device_id: device_id,
                        primary_text: String::new(),
                        secondary_text: None,
                        bytes: 0,
                        destination: "default".into(),
                        source: "user".into(),
                        as_clipboard: false,
                    },
                    NodeEvent::FileReceived {
                        peer_device_id,
                        final_path,
                        final_name,
                        bytes_received,
                        destination,
                        source,
                        ..
                    } => FfiEvent {
                        kind: "file_received".into(),
                        peer_device_id,
                        primary_text: final_path.display().to_string(),
                        secondary_text: Some(final_name),
                        bytes: bytes_received,
                        destination: dest_to_str(destination),
                        source: source_to_str(source),
                        as_clipboard: false,
                    },
                    NodeEvent::TextReceived {
                        peer_device_id,
                        text,
                        as_clipboard,
                        source,
                        ..
                    } => FfiEvent {
                        kind: "text_received".into(),
                        peer_device_id,
                        primary_text: text,
                        secondary_text: None,
                        bytes: 0,
                        destination: "default".into(),
                        source: source_to_str(source),
                        as_clipboard,
                    },
                    NodeEvent::RekeyCompleted { peer_device_id } => FfiEvent {
                        kind: "rekey_completed".into(),
                        peer_device_id,
                        primary_text: String::new(),
                        secondary_text: None,
                        bytes: 0,
                        destination: "default".into(),
                        source: "user".into(),
                        as_clipboard: false,
                    },
                    NodeEvent::EffectiveSpeedLimitChanged {
                        peer_device_id,
                        effective_bps,
                        source,
                    } => FfiEvent {
                        kind: "speed_limit_changed".into(),
                        peer_device_id,
                        primary_text: effective_bps
                            .map(|bps| bps.to_string())
                            .unwrap_or_default(),
                        secondary_text: Some(format!("{source:?}")),
                        bytes: 0,
                        destination: "default".into(),
                        source: "user".into(),
                        as_clipboard: false,
                    },
                    NodeEvent::RemoteGrantChanged {
                        peer_device_id,
                        local_grant,
                        allowed,
                        scopes,
                        session_active,
                        reason,
                    } => {
                        let scopes: Vec<&str> =
                            scopes.iter().map(|s| remote_scope_to_str(*s)).collect();
                        FfiEvent {
                            kind: "remote_grant_changed".into(),
                            peer_device_id,
                            primary_text: allowed.to_string(),
                            secondary_text: Some(
                                serde_json::json!({
                                    "local_grant": local_grant,
                                    "scopes": scopes,
                                    "session_active": session_active,
                                    "reason": reason,
                                })
                                .to_string(),
                            ),
                            bytes: 0,
                            destination: "default".into(),
                            source: "user".into(),
                            as_clipboard: false,
                        }
                    }
                    NodeEvent::RemoteControlActivity {
                        peer_device_id,
                        command,
                        ok,
                    } => FfiEvent {
                        kind: "remote_control_activity".into(),
                        peer_device_id,
                        primary_text: command,
                        secondary_text: Some(ok.to_string()),
                        bytes: 0,
                        destination: "default".into(),
                        source: "user".into(),
                        as_clipboard: false,
                    },
                };
                if let Some((ref fast_tx, ref file_tx)) = sink_lanes {
                    if ffi_ev.kind == "file_received" {
                        let _ = file_tx.send(ffi_ev);
                    } else if ffi_ev.kind != "rekey_completed" {
                        let critical = matches!(
                            ffi_ev.kind.as_str(),
                            "remote_grant_changed" | "peer_connected" | "peer_disconnected"
                        );
                        if critical {
                            // Authorization/connection transitions must not be silently dropped
                            // when the fast lane is momentarily full; apply backpressure instead.
                            let _ = fast_tx.send(ffi_ev).await;
                        } else {
                            let _ = fast_tx.try_send(ffi_ev);
                        }
                    }
                } else if !has_sink {
                    let mut q = eq_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if q.len() >= 128 {
                        q.remove(0);
                    }
                    q.push(ffi_ev);
                }
            }
        });

        Ok(Arc::new(Self {
            rt,
            node,
            config_dir: cfg_path,
            event_queue,
            mcp_handle: Mutex::new(None),
            mcp_state: Mutex::new(None),
        }))
    }

    pub fn start(&self) -> Result<String, FfiError> {
        self.rt
            .block_on(self.node.start())
            .map(|a| a.to_string())
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    pub fn stop(&self) {
        self.stop_local_mcp();
        self.rt.block_on(self.node.shutdown());
    }

    pub fn device_id(&self) -> String {
        self.node.device_id_hex()
    }

    pub fn short_fingerprint(&self) -> String {
        self.node.short_fingerprint()
    }

    pub fn local_port(&self) -> u16 {
        self.rt
            .block_on(self.node.local_addr())
            .map(|a| a.port())
            .unwrap_or(0)
    }

    pub fn open_pair_window(&self, duration_secs: u64) {
        self.rt
            .block_on(self.node.open_pair_window(duration_secs, false));
    }

    pub fn close_pair_window(&self) {
        self.rt.block_on(self.node.close_pair_window());
    }

    pub fn create_qr_pairing(&self, candidate_ips: Vec<String>, ttl_secs: u64) -> Result<FfiQrTicket, FfiError> {
        let ips: Vec<IpAddr> = candidate_ips
            .into_iter()
            .filter_map(|s| s.parse().ok())
            .collect();
        let override_ips = if ips.is_empty() { None } else { Some(ips) };
        let ticket = self
            .rt
            .block_on(self.node.create_qr_pairing(override_ips, ttl_secs))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(FfiQrTicket {
            uri: ticket.uri,
            candidate_ips: ticket.payload.ips,
            port: ticket.payload.port,
            expires_at_unix: ticket.payload.exp,
        })
    }

    pub fn pair_via_qr(&self, qr_uri: String) -> Result<FfiDeviceInfo, FfiError> {
        let rec = self
            .rt
            .block_on(self.node.pair_via_qr(&qr_uri))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let online = self.rt.block_on(self.node.is_peer_online(&rec.device_id));
        Ok(record_to_ffi(rec, online))
    }

    pub fn set_sas_verifier(&self, verifier: Option<Box<dyn SasConfirmCallback>>) {
        let mapped = verifier.map(|cb| {
            let cb = Arc::new(cb);
            let verifier_fn: portallan_core::engine::SasVerifier = Arc::new(move |sas, peer_label| {
                let cb2 = cb.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || cb2.confirm_sas(sas, peer_label))
                        .await
                        .unwrap_or(false)
                })
            });
            verifier_fn
        });
        self.rt.block_on(self.node.set_sas_verifier(mapped));
    }

    pub fn pair_via_manual_sas(&self, addr: String, confirm: bool) -> Result<String, FfiError> {
        let sock: SocketAddr = addr
            .parse()
            .map_err(|_| FfiError::Core { msg: "invalid IP:Port".into() })?;
        let (rec, sas) = self
            .rt
            .block_on(self.node.pair_via_sas(sock, |_| confirm))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(format!("{}|{sas}", rec.alias))
    }

    pub fn pair_via_manual_sas_interactive(
        &self,
        addr: String,
        callback: Box<dyn SasConfirmCallback>,
    ) -> Result<FfiDeviceInfo, FfiError> {
        let sock: SocketAddr = addr
            .parse()
            .map_err(|_| FfiError::Core { msg: "invalid IP:Port".into() })?;
        let cb = Arc::new(callback);
        let (rec, _sas) = self
            .rt
            .block_on(self.node.pair_via_sas_async(sock, move |sas, peer_label| {
                let cb2 = cb.clone();
                async move {
                    tokio::task::spawn_blocking(move || cb2.confirm_sas(sas, peer_label))
                        .await
                        .unwrap_or(false)
                }
            }))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let online = self.rt.block_on(self.node.is_peer_online(&rec.device_id));
        Ok(record_to_ffi(rec, online))
    }

    pub fn connect_paired(&self, peer_device_id: String, override_addr: Option<String>) -> Result<(), FfiError> {
        let addr = match override_addr {
            Some(s) if !s.trim().is_empty() => Some(
                s.trim()
                    .parse()
                    .map_err(|_| FfiError::Core { msg: "invalid IP:Port".into() })?,
            ),
            _ => None,
        };
        self.rt
            .block_on(self.node.connect_paired(&peer_device_id, addr))
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    pub fn probe_discovery_once(&self) -> u32 {
        self.rt.block_on(self.node.probe_discovery_once()) as u32
    }

    pub fn list_paired_devices(&self) -> Result<Vec<FfiDeviceInfo>, FfiError> {
        let list = self
            .node
            .db()
            .list_paired_devices()
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let mut out = Vec::with_capacity(list.len());
        for d in list {
            let online = self.rt.block_on(self.node.is_peer_online(&d.device_id));
            out.push(record_to_ffi(d, online));
        }
        Ok(out)
    }

    /// Applies one of the five speed presets to the local node and pushes live updates to peers.
    pub fn set_speed_limit_mode(
        &self,
        mode_kind: String,
        custom_bps: u64,
    ) -> Result<FfiSpeedLimitMode, FfiError> {
        let mode = parse_speed_limit_mode(&mode_kind, custom_bps)?;
        self.rt.block_on(self.node.set_speed_limit_mode(mode));
        Ok(speed_mode_to_ffi(self.node.speed_limit_mode()))
    }

    pub fn get_speed_limit_mode(&self) -> FfiSpeedLimitMode {
        speed_mode_to_ffi(self.node.speed_limit_mode())
    }

    /// Returns the negotiated effective limit for an online paired peer (`None` if offline/unknown).
    pub fn get_effective_speed_limit(&self, peer_device_id: String) -> Option<FfiSpeedLimit> {
        self.rt
            .block_on(self.node.effective_speed_limit(&peer_device_id))
            .map(|(effective_bps, source)| FfiSpeedLimit {
                effective_bps,
                source: speed_source_to_str(source),
            })
    }

    /// Sends a whitelisted remote command and returns the peer's acknowledgement.
    pub fn send_remote_cmd(
        &self,
        peer_device_id: String,
        cmd_kind: String,
    ) -> Result<FfiRemoteAck, FfiError> {
        let cmd = parse_remote_command(&cmd_kind)?;
        let ack = self
            .rt
            .block_on(self.node.send_remote_cmd(&peer_device_id, cmd))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(FfiRemoteAck {
            ok: ack.ok,
            error_code: ack.error_code.map(|c| c.as_str().to_string()),
        })
    }

    /// Queues a relative pointer event; pure movement is coalesced by the core session.
    pub fn send_remote_pointer(
        &self,
        peer_device_id: String,
        dx: i16,
        dy: i16,
        scroll_x: i16,
        scroll_y: i16,
        button: Option<String>,
    ) -> Result<(), FfiError> {
        let button = parse_pointer_button(button)?;
        self.rt
            .block_on(self.node.send_remote_pointer(
                &peer_device_id,
                RemotePointerMsg {
                    seq: 0,
                    dx,
                    dy,
                    scroll_x,
                    scroll_y,
                    button,
                },
            ))
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    /// Returns the online peer's advertised remote-control capabilities (`None` if unsupported/offline).
    pub fn get_peer_remote_caps(&self, peer_device_id: String) -> Option<FfiRemoteCaps> {
        self.rt
            .block_on(self.node.get_peer_remote_caps(&peer_device_id))
            .map(remote_caps_to_ffi)
    }

    pub fn set_agent_send_allowed(&self, device_id: String, allowed: bool) -> Result<(), FfiError> {
        self.node
            .db()
            .set_agent_send_allowed(&device_id, allowed)
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    pub fn revoke_device(&self, device_id: String) -> Result<(), FfiError> {
        self.rt
            .block_on(self.node.revoke_device(&device_id))
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    pub fn send_text(
        &self,
        peer_device_id: String,
        text: String,
        as_clipboard: bool,
        source: String,
    ) -> Result<bool, FfiError> {
        let ack = self
            .rt
            .block_on(
                self.node
                    .send_text(&peer_device_id, text, as_clipboard, parse_source(&source)),
            )
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(ack.accepted)
    }

    pub fn send_local_file(
        &self,
        peer_device_id: String,
        local_path: String,
        rel_path: String,
        destination: String,
    ) -> Result<FfiSendResult, FfiError> {
        let item = SendItem::from_path(1, PathBuf::from(local_path), rel_path)
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let bid = uuid::Uuid::new_v4().to_string();
        let res = self.rt.block_on(self.node.send_batch(
            &peer_device_id,
            bid.clone(),
            vec![item],
            parse_destination(&destination),
            TransferSource::User,
            None,
            None,
        ));
        summarize_batch(bid, res)
    }

    /// Streams a `content://` URI via detached OS file descriptor (zero-copy native path on Android).
    pub fn send_fd_stream(
        &self,
        peer_device_id: String,
        fd: i32,
        rel_path: String,
        total_size: Option<u64>,
        destination: String,
    ) -> Result<FfiSendResult, FfiError> {
        #[cfg(unix)]
        {
            if fd < 0 {
                return Err(FfiError::Core {
                    msg: format!("invalid file descriptor: {fd}"),
                });
            }
            use std::os::unix::io::FromRawFd;
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            let item = SendItem {
                file_id: 1,
                rel_path,
                total_size,
                mime: None,
                dedup_hash: None,
                source: SendSource::OpenFile {
                    file: Arc::new(Mutex::new(file)),
                },
            };
            let bid = uuid::Uuid::new_v4().to_string();
            let res = self.rt.block_on(self.node.send_batch(
                &peer_device_id,
                bid.clone(),
                vec![item],
                parse_destination(&destination),
                TransferSource::User,
                None,
                None,
            ));
            summarize_batch(bid, res)
        }
        #[cfg(not(unix))]
        {
            let _ = (peer_device_id, fd, rel_path, total_size, destination);
            Err(FfiError::Unsupported {
                msg: "raw fd streaming requires Unix/Android".into(),
            })
        }
    }

    /// Streams an unknown-length `content://` virtual/pipe URI via Kotlin callback reader.
    pub fn send_byte_stream(
        &self,
        peer_device_id: String,
        rel_path: String,
        total_size: Option<u64>,
        reader: Box<dyn ByteStreamReader>,
        destination: String,
    ) -> Result<FfiSendResult, FfiError> {
        let async_reader = Box::new(CallbackAsyncReader::new(reader));
        let item = SendItem {
            file_id: 1,
            rel_path,
            total_size,
            mime: None,
            dedup_hash: None,
            source: SendSource::UnknownStream {
                reader: Arc::new(tokio::sync::Mutex::new(async_reader)),
            },
        };
        let bid = uuid::Uuid::new_v4().to_string();
        let res = self.rt.block_on(self.node.send_batch(
            &peer_device_id,
            bid.clone(),
            vec![item],
            parse_destination(&destination),
            TransferSource::User,
            None,
            None,
        ));
        summarize_batch(bid, res)
    }

    pub fn volume_space_summary(&self) -> Result<FfiSpaceSummary, FfiError> {
        let st = self.node.storage();
        let info = st
            .query_space()
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let orphans = st.reclaimable_orphan_bytes().unwrap_or(0);
        Ok(FfiSpaceSummary {
            total_bytes: info.total_bytes,
            available_bytes: info.available_bytes,
            watermark_bytes: info.watermark_bytes(),
            reclaimable_orphan_bytes: orphans,
        })
    }

    pub fn cleanup_orphans(&self) -> Result<u64, FfiError> {
        let rep = self
            .node
            .storage()
            .cleanup_orphans(0)
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(rep.freed_bytes)
    }

    pub fn list_history(&self, limit: u32) -> Result<Vec<FfiTransferSummary>, FfiError> {
        let hist = self
            .node
            .db()
            .list_history(limit as usize)
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        Ok(hist
            .into_iter()
            .map(|h| FfiTransferSummary {
                id: h.id,
                peer_device_id: h.peer_device_id,
                direction: h.direction,
                rel_path: h.rel_path,
                final_path: h.final_path,
                size_bytes: h.size_bytes,
                status: h.status,
                source: source_to_str(h.source),
                destination: dest_to_str(h.destination),
                created_at_unix: h.created_at_unix,
            })
            .collect())
    }

    pub fn clear_history(&self) -> Result<(), FfiError> {
        self.node
            .db()
            .clear_history()
            .map(|_| ())
            .map_err(|e| FfiError::Core { msg: e.to_string() })
    }

    pub fn start_local_mcp(&self, preferred_port: u16, whitelist_dirs: Vec<String>) -> Result<FfiMcpInfo, FfiError> {
        let mut h_guard = self.mcp_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = h_guard.as_ref() {
            return Ok(FfiMcpInfo {
                url: existing.url(),
                token: existing.token.clone(),
                config_path: existing.config_path.display().to_string(),
            });
        }
        // Fail-closed for non-whitelisted paths on Android until an interactive MCP prompt UI exists.
        let policy = GuardPolicy {
            whitelist: whitelist_dirs.into_iter().map(PathBuf::from).collect(),
            portallan_config_root: Some(self.config_dir.clone()),
            confirm_callback: Arc::new(portallan_mcp::guard::DenyAllConfirm),
        };
        let state = McpState::new(self.node.clone(), policy);
        let cfg_path = self.config_dir.join("mcp.json");
        let handle = self
            .rt
            .block_on(McpServer::start(state.clone(), cfg_path, Some(preferred_port)))
            .map_err(|e| FfiError::Core { msg: e.to_string() })?;
        let info = FfiMcpInfo {
            url: handle.url(),
            token: handle.token.clone(),
            config_path: handle.config_path.display().to_string(),
        };
        *self.mcp_state.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
        *h_guard = Some(handle);
        Ok(info)
    }

    pub fn stop_local_mcp(&self) {
        if let Some(h) = self.mcp_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            h.shutdown();
        }
        *self.mcp_state.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn drain_events(&self) -> Vec<FfiEvent> {
        let mut q = self.event_queue.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    }
}

fn record_to_ffi(d: portallan_core::storage::db::PairedDeviceRecord, online: bool) -> FfiDeviceInfo {
    let fp = portallan_crypto::identity::from_hex(&d.device_id)
        .and_then(|b| b.try_into().ok())
        .map(|arr| short_fingerprint_for_id(&arr))
        .unwrap_or_else(|| d.device_id.chars().take(8).collect());
    FfiDeviceInfo {
        device_id: d.device_id,
        alias: d.alias,
        device_kind: kind_to_str(d.device_kind),
        short_fingerprint: fp,
        online,
        last_addr: d.last_addr,
        last_seen_unix: d.last_seen_unix,
        receive_policy: policy_to_str(d.receive_policy),
        agent_send_allowed: d.agent_send_allowed,
    }
}
