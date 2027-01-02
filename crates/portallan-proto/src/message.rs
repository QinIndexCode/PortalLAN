use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("cbor encode error: {0}")]
    Encode(String),
    #[error("cbor decode error: {0}")]
    Decode(String),
}

pub fn encode_cbor<T: Serialize>(value: &T) -> Result<Vec<u8>, CodecError> {
    let mut buf = Vec::new();
    ciborium::into_writer(value, &mut buf).map_err(|e| CodecError::Encode(e.to_string()))?;
    Ok(buf)
}

pub fn decode_cbor<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CodecError> {
    ciborium::from_reader(bytes).map_err(|e| CodecError::Decode(e.to_string()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Windows,
    Android,
    Linux,
    MacOs,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiveDestination {
    Default,
    AgentInbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferSource {
    User,
    Mcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloMsg {
    pub proto_version: u8,
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub chunk_size: u32,
    pub slice_size: u32,
    pub max_inflight_streams: u16,
    pub supports_resume: bool,
    pub supports_dedup: bool,
    pub supports_padding: bool,
    /// Optional TCP port this peer listens on (used to refresh last_addr).
    pub listen_port: u16,
    /// Optional peer application version (e.g. "1.1.0") for cross-device mismatch hints.
    #[serde(default)]
    pub app_version: Option<String>,
    /// Maximum receive rate this peer prefers (bytes/sec). `None` or `0` means unlimited.
    /// Old peers omit this field and are treated as unlimited.
    #[serde(default)]
    pub max_rx_bps: Option<u64>,
    /// Whether this peer understands `FrameType::SpeedLimitUpdate` (0x08).
    /// Old peers omit this field, so updates are never sent to them.
    #[serde(default)]
    pub supports_speed_control: bool,
    /// Whether this peer understands remote control frames (`0x41..=0x44`).
    /// Old peers omit this field, so remote frames are never sent to them.
    #[serde(default)]
    pub supports_remote_control: bool,
    /// Advertised remote-control capabilities; `None` when unsupported or omitted.
    #[serde(default)]
    pub remote_control_caps: Option<RemoteControlCaps>,
}

/// Capability flags advertised in `HelloMsg.remote_control_caps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteControlCaps {
    #[serde(default)]
    pub media: bool,
    #[serde(default)]
    pub presentation: bool,
    #[serde(default)]
    pub power: bool,
    #[serde(default)]
    pub pointer: bool,
    #[serde(default)]
    pub text_input: bool,
}

impl RemoteControlCaps {
    pub fn all() -> Self {
        Self {
            media: true,
            presentation: true,
            power: true,
            pointer: true,
            text_input: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        !(self.media || self.presentation || self.power || self.pointer || self.text_input)
    }
}

/// Remote-control permission scopes granted to a paired peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteScope {
    Media,
    Presentation,
    Power,
    Pointer,
}

impl RemoteScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Media => "media",
            Self::Presentation => "presentation",
            Self::Power => "power",
            Self::Pointer => "pointer",
        }
    }

    /// Strict parser for persisted scope tokens. Unknown values fail closed (`None`).
    pub fn parse_strict(value: &str) -> Option<Self> {
        match value.trim() {
            "media" => Some(Self::Media),
            "presentation" => Some(Self::Presentation),
            "power" => Some(Self::Power),
            "pointer" => Some(Self::Pointer),
            _ => None,
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Media, Self::Presentation, Self::Power, Self::Pointer]
    }
}

/// Whitelisted remote commands. Unknown strings are rejected at every boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCommand {
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    VolumeMute,
    VolumeUp,
    VolumeDown,
    SlidePrev,
    SlideNext,
    KeyEsc,
    KeySpace,
    KeyEnter,
    KeyFullscreen,
    ScreenOff,
    LockWorkStation,
}

impl RemoteCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MediaPlayPause => "media_play_pause",
            Self::MediaNext => "media_next",
            Self::MediaPrev => "media_prev",
            Self::VolumeMute => "volume_mute",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::SlidePrev => "slide_prev",
            Self::SlideNext => "slide_next",
            Self::KeyEsc => "key_esc",
            Self::KeySpace => "key_space",
            Self::KeyEnter => "key_enter",
            Self::KeyFullscreen => "key_fullscreen",
            Self::ScreenOff => "screen_off",
            Self::LockWorkStation => "lock_work_station",
        }
    }

    pub fn parse_strict(value: &str) -> Option<Self> {
        match value.trim() {
            "media_play_pause" => Some(Self::MediaPlayPause),
            "media_next" => Some(Self::MediaNext),
            "media_prev" => Some(Self::MediaPrev),
            "volume_mute" => Some(Self::VolumeMute),
            "volume_up" => Some(Self::VolumeUp),
            "volume_down" => Some(Self::VolumeDown),
            "slide_prev" => Some(Self::SlidePrev),
            "slide_next" => Some(Self::SlideNext),
            "key_esc" => Some(Self::KeyEsc),
            "key_space" => Some(Self::KeySpace),
            "key_enter" => Some(Self::KeyEnter),
            "key_fullscreen" => Some(Self::KeyFullscreen),
            "screen_off" => Some(Self::ScreenOff),
            "lock_work_station" => Some(Self::LockWorkStation),
            _ => None,
        }
    }

    /// Scope required to execute this command.
    pub fn required_scope(self) -> RemoteScope {
        match self {
            Self::MediaPlayPause
            | Self::MediaNext
            | Self::MediaPrev
            | Self::VolumeMute
            | Self::VolumeUp
            | Self::VolumeDown => RemoteScope::Media,
            Self::SlidePrev | Self::SlideNext | Self::KeyEsc | Self::KeySpace | Self::KeyEnter
            | Self::KeyFullscreen => RemoteScope::Presentation,
            Self::ScreenOff | Self::LockWorkStation => RemoteScope::Power,
        }
    }

    pub fn is_high_risk(self) -> bool {
        matches!(self, Self::ScreenOff | Self::LockWorkStation)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButtonAction {
    LeftDown,
    LeftUp,
    LeftClick,
    RightClick,
    MiddleClick,
    ReleaseAll,
}

impl PointerButtonAction {
    pub fn parse_strict(value: &str) -> Option<Self> {
        match value.trim() {
            "left_down" => Some(Self::LeftDown),
            "left_up" => Some(Self::LeftUp),
            "left_click" => Some(Self::LeftClick),
            "right_click" => Some(Self::RightClick),
            "middle_click" => Some(Self::MiddleClick),
            "release_all" => Some(Self::ReleaseAll),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteErrorCode {
    NotSupported,
    Unauthorized,
    RateLimited,
    UiPrivilegeBlocked,
    PlatformError,
    InvalidInput,
}

impl RemoteErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSupported => "not_supported",
            Self::Unauthorized => "unauthorized",
            Self::RateLimited => "rate_limited",
            Self::UiPrivilegeBlocked => "ui_privilege_blocked",
            Self::PlatformError => "platform_error",
            Self::InvalidInput => "invalid_input",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGrantMsg {
    #[serde(default)]
    pub allowed: bool,
    #[serde(default)]
    pub scopes: Vec<RemoteScope>,
    #[serde(default)]
    pub session_active: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCmdMsg {
    pub cmd_id: u64,
    pub cmd: RemoteCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePointerMsg {
    pub seq: u32,
    pub dx: i16,
    pub dy: i16,
    pub scroll_x: i16,
    pub scroll_y: i16,
    pub button: Option<PointerButtonAction>,
}

/// Maximum absolute per-frame relative pointer delta accepted from the wire.
pub const MAX_REMOTE_POINTER_DELTA: i16 = 512;

impl RemotePointerMsg {
    /// Clamps `dx/dy/scroll_x/scroll_y` into `[-512, 512]` per field.
    pub fn clamped(mut self) -> Self {
        self.dx = self.dx.clamp(-MAX_REMOTE_POINTER_DELTA, MAX_REMOTE_POINTER_DELTA);
        self.dy = self.dy.clamp(-MAX_REMOTE_POINTER_DELTA, MAX_REMOTE_POINTER_DELTA);
        self.scroll_x = self
            .scroll_x
            .clamp(-MAX_REMOTE_POINTER_DELTA, MAX_REMOTE_POINTER_DELTA);
        self.scroll_y = self
            .scroll_y
            .clamp(-MAX_REMOTE_POINTER_DELTA, MAX_REMOTE_POINTER_DELTA);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAckMsg {
    pub cmd_id: u64,
    pub ok: bool,
    #[serde(default)]
    pub error_code: Option<RemoteErrorCode>,
}

/// Custom speed limit floor (1 MiB/s).
pub const MIN_CUSTOM_SPEED_BPS: u64 = 1024 * 1024;
/// `Balanced` preset: 40 MB/s.
pub const BALANCED_SPEED_BPS: u64 = 40_000_000;
/// `Gentle` preset: 15 MB/s.
pub const GENTLE_SPEED_BPS: u64 = 15_000_000;

/// User-facing transfer rate preset. `Unlimited` and `Auto` impose no static hard cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpeedLimitMode {
    Unlimited,
    Auto,
    Balanced,
    Gentle,
    Custom { bps: u64 },
}

impl Default for SpeedLimitMode {
    fn default() -> Self {
        Self::Unlimited
    }
}

impl SpeedLimitMode {
    pub fn normalized(self) -> Self {
        match self {
            Self::Custom { bps } => Self::Custom {
                bps: bps.max(MIN_CUSTOM_SPEED_BPS),
            },
            other => other,
        }
    }

    /// Static outgoing hard cap implied by this device's mode (`None` for Unlimited/Auto).
    pub fn tx_limit_bps(self) -> Option<u64> {
        match self.normalized() {
            Self::Unlimited | Self::Auto => None,
            Self::Balanced => Some(BALANCED_SPEED_BPS),
            Self::Gentle => Some(GENTLE_SPEED_BPS),
            Self::Custom { bps } => Some(bps),
        }
    }

    /// Rate this device advertises to peers as `HelloMsg.max_rx_bps` (`None` = unlimited).
    pub fn rx_limit_bps(self) -> Option<u64> {
        self.tx_limit_bps()
    }

    pub fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// Scope of a live `SpeedLimitUpdate` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeedLimitScope {
    #[default]
    Session,
    OneShotBatch,
}

/// Live speed-limit negotiation frame body (frame type `0x08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedLimitUpdateMsg {
    /// Sender's preferred max receive rate (`None` or `0` = unlimited).
    #[serde(default)]
    pub max_rx_bps: Option<u64>,
    /// Sender's local outgoing cap for this session.
    #[serde(default)]
    pub max_tx_bps: Option<u64>,
    #[serde(default)]
    pub scope: SpeedLimitScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairSubmitMsg {
    pub mode: PairMode,
    /// Present only in QR pairing after verifying `remote_static_pk == qr.pk`.
    pub pair_token: Option<Vec<u8>>,
    /// User confirmation status for discovery SAS pairing.
    pub sas_confirmed: bool,
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub listen_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairMode {
    QrToken,
    DiscoverySas,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResultMsg {
    pub status: PairStatus,
    pub reason: Option<String>,
    pub device_name: Option<String>,
    pub device_kind: Option<DeviceKind>,
    pub listen_port: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairStatus {
    Accepted,
    Rejected,
    Expired,
    InvalidToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferOfferMsg {
    pub batch_id: String,
    pub file_count: u32,
    /// Sum of known sizes (excludes unknown-size entries).
    pub total_known_bytes: u64,
    pub has_unknown_size: bool,
    pub destination: ReceiveDestination,
    pub source: TransferSource,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferAnswerMsg {
    pub batch_id: String,
    pub accepted: bool,
    pub reject_reason: Option<RejectReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RejectReason {
    UserRejected,
    PolicyBlocked,
    DiskFull {
        shortfall_bytes: u64,
        available_bytes: u64,
        required_bytes: u64,
        reclaimable_orphan_bytes: u64,
    },
    StorageUnavailable {
        message: String,
    },
    InvalidPath {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOpenMsg {
    pub batch_id: String,
    pub file_id: u32,
    /// Relative path using `/` separators (always sanitized on receiver).
    pub rel_path: String,
    /// `None` for unknown-length streams such as Android `content://` pipes.
    pub total_size: Option<u64>,
    pub mime: Option<String>,
    pub mtime_unix: Option<i64>,
    /// Optional BLAKE3 hex/bytes for local receive-root dedup only.
    pub dedup_hash: Option<[u8; 32]>,
    pub destination: ReceiveDestination,
    pub source: TransferSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum FileAcceptMsg {
    AcceptNew,
    /// Resume skipping chunk indices whose bits are set (LSB-first bitmap).
    Resume {
        verified_chunks: Vec<u8>,
        already_written_bytes: u64,
    },
    SkipDuplicate,
    Reject {
        reason: RejectReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkAckMsg {
    pub chunk_idx: u32,
    pub ok: bool,
    pub window_credit: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDoneMsg {
    pub ok: bool,
    pub error: Option<FileTransferError>,
    pub final_name: Option<String>,
    pub bytes_received: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileTransferError {
    HashMismatch,
    ChunkHashMismatch { chunk_idx: u32 },
    SizeMismatch,
    DiskFull {
        shortfall_bytes: u64,
        reclaimable_orphan_bytes: u64,
    },
    PathRejected { message: String },
    StorageIo { message: String },
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    UserCancelled,
    DiskFull,
    HashMismatch,
    Timeout,
    ProtocolError,
    PeerDisconnected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamCancelMsg {
    pub reason: CancelReason,
    pub detail: Option<String>,
    pub shortfall_bytes: Option<u64>,
    pub reclaimable_orphan_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMsg {
    pub msg_id: String,
    pub text: String,
    pub as_clipboard: bool,
    pub source: TransferSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextAckMsg {
    pub msg_id: String,
    pub accepted: bool,
    pub copied: bool,
}

/// Helper to test bit `chunk_idx` in an LSB-first bitmap.
pub fn bitmap_get(bitmap: &[u8], chunk_idx: u32) -> bool {
    let byte = (chunk_idx / 8) as usize;
    let bit = chunk_idx % 8;
    bitmap.get(byte).is_some_and(|b| (b & (1 << bit)) != 0)
}

/// Helper to set bit `chunk_idx` in an LSB-first bitmap.
pub fn bitmap_set(bitmap: &mut Vec<u8>, chunk_idx: u32) {
    let byte = (chunk_idx / 8) as usize;
    let bit = chunk_idx % 8;
    if bitmap.len() <= byte {
        bitmap.resize(byte + 1, 0);
    }
    bitmap[byte] |= 1 << bit;
}
#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize)]
    struct LegacyHelloMsg {
        proto_version: u8,
        device_name: String,
        device_kind: DeviceKind,
        chunk_size: u32,
        slice_size: u32,
        max_inflight_streams: u16,
        supports_resume: bool,
        supports_dedup: bool,
        supports_padding: bool,
        listen_port: u16,
    }

    #[test]
    fn hello_without_speed_fields_decodes_as_unlimited() {
        let legacy = LegacyHelloMsg {
            proto_version: 1,
            device_name: "old-peer".into(),
            device_kind: DeviceKind::Windows,
            chunk_size: 1_048_576,
            slice_size: 32_768,
            max_inflight_streams: 16,
            supports_resume: true,
            supports_dedup: true,
            supports_padding: false,
            listen_port: 41_900,
        };
        let bytes = encode_cbor(&legacy).unwrap();
        let decoded: HelloMsg = decode_cbor(&bytes).unwrap();
        assert_eq!(decoded.max_rx_bps, None);
        assert!(!decoded.supports_speed_control);
        assert!(!decoded.supports_remote_control);
        assert_eq!(decoded.remote_control_caps, None);
        assert_eq!(decoded.device_name, "old-peer");
    }

    #[test]
    fn hello_and_speed_update_roundtrip() {
        let hello = HelloMsg {
            proto_version: 1,
            device_name: "new-peer".into(),
            device_kind: DeviceKind::Android,
            chunk_size: 1_048_576,
            slice_size: 32_768,
            max_inflight_streams: 16,
            supports_resume: true,
            supports_dedup: true,
            supports_padding: true,
            listen_port: 41_900,
            app_version: Some("1.1.2".into()),
            max_rx_bps: Some(GENTLE_SPEED_BPS),
            supports_speed_control: true,
            supports_remote_control: true,
            remote_control_caps: Some(RemoteControlCaps::all()),
        };
        let round: HelloMsg = decode_cbor(&encode_cbor(&hello).unwrap()).unwrap();
        assert_eq!(round, hello);

        let upd = SpeedLimitUpdateMsg {
            max_rx_bps: Some(BALANCED_SPEED_BPS),
            max_tx_bps: None,
            scope: SpeedLimitScope::OneShotBatch,
        };
        let round: SpeedLimitUpdateMsg = decode_cbor(&encode_cbor(&upd).unwrap()).unwrap();
        assert_eq!(round, upd);
    }

    #[test]
    fn speed_limit_mode_presets_and_custom_floor() {
        assert_eq!(SpeedLimitMode::Unlimited.tx_limit_bps(), None);
        assert_eq!(SpeedLimitMode::Auto.tx_limit_bps(), None);
        assert_eq!(SpeedLimitMode::Balanced.tx_limit_bps(), Some(40_000_000));
        assert_eq!(SpeedLimitMode::Gentle.tx_limit_bps(), Some(15_000_000));
        assert_eq!(
            SpeedLimitMode::Custom { bps: 123 }.normalized().tx_limit_bps(),
            Some(MIN_CUSTOM_SPEED_BPS)
        );
        assert_eq!(
            SpeedLimitMode::Custom { bps: 5_000_000 }.tx_limit_bps(),
            Some(5_000_000)
        );
        let custom = SpeedLimitMode::Custom { bps: 3_000_000 };
        let round: SpeedLimitMode = decode_cbor(&encode_cbor(&custom).unwrap()).unwrap();
        assert_eq!(round, custom);
    }

    #[test]
    fn remote_control_messages_roundtrip_and_strict_parsers() {
        let grant = RemoteGrantMsg {
            allowed: true,
            scopes: vec![RemoteScope::Media, RemoteScope::Pointer],
            session_active: true,
            reason: None,
        };
        let round: RemoteGrantMsg = decode_cbor(&encode_cbor(&grant).unwrap()).unwrap();
        assert_eq!(round, grant);

        for cmd in [
            RemoteCommand::MediaPlayPause,
            RemoteCommand::LockWorkStation,
            RemoteCommand::KeyFullscreen,
        ] {
            assert_eq!(RemoteCommand::parse_strict(cmd.as_str()), Some(cmd));
            let msg = RemoteCmdMsg { cmd_id: 7, cmd };
            let round: RemoteCmdMsg = decode_cbor(&encode_cbor(&msg).unwrap()).unwrap();
            assert_eq!(round, msg);
        }
        assert_eq!(RemoteCommand::parse_strict("shell"), None);

        let ptr = RemotePointerMsg {
            seq: 1,
            dx: 10,
            dy: -20,
            scroll_x: 0,
            scroll_y: 3,
            button: Some(PointerButtonAction::LeftClick),
        };
        let round: RemotePointerMsg = decode_cbor(&encode_cbor(&ptr).unwrap()).unwrap();
        assert_eq!(round, ptr);

        let ack = RemoteAckMsg {
            cmd_id: 7,
            ok: false,
            error_code: Some(RemoteErrorCode::UiPrivilegeBlocked),
        };
        let round: RemoteAckMsg = decode_cbor(&encode_cbor(&ack).unwrap()).unwrap();
        assert_eq!(round, ack);

        for scope in RemoteScope::all() {
            assert_eq!(RemoteScope::parse_strict(scope.as_str()), Some(scope));
        }
        assert_eq!(RemoteScope::parse_strict("shell"), None);
        assert_eq!(PointerButtonAction::parse_strict("left_click"), Some(PointerButtonAction::LeftClick));
        assert_eq!(PointerButtonAction::parse_strict("unknown"), None);
    }

    #[test]
    fn remote_pointer_clamps_extreme_deltas() {
        let clamped = RemotePointerMsg {
            seq: 9,
            dx: i16::MAX,
            dy: i16::MIN,
            scroll_x: 999,
            scroll_y: -999,
            button: None,
        }
        .clamped();
        assert_eq!(clamped.dx, 512);
        assert_eq!(clamped.dy, -512);
        assert_eq!(clamped.scroll_x, 512);
        assert_eq!(clamped.scroll_y, -512);
    }
}
