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
