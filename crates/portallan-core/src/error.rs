use portallan_crypto::CryptoError;
use portallan_proto::frame::FrameError;
use portallan_proto::message::{CodecError, RejectReason};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("crypto error: {0}")]
    Crypto(#[from] CryptoError),
    #[error("frame error: {0}")]
    Frame(#[from] FrameError),
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    #[error("storage error: {0}")]
    Storage(#[from] crate::storage::StorageError),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("qr error: {0}")]
    Qr(String),
    #[error("pairing rejected: {0}")]
    PairingRejected(String),
    #[error("pairing token invalid or expired")]
    InvalidPairToken,
    #[error("remote static key mismatch (possible MITM)")]
    RemoteKeyMismatch,
    #[error("peer not paired or revoked")]
    UntrustedPeer,
    #[error("peer offline: {0}")]
    PeerOffline(String),
    #[error("invalid handshake mode byte: 0x{0:02x}")]
    InvalidHandshakeMode(u8),
    #[error("transfer rejected: {0:?}")]
    TransferRejected(RejectReason),
    #[error("session closed")]
    SessionClosed,
    #[error("timeout")]
    Timeout,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("all candidate addresses failed")]
    AllCandidatesFailed,
    #[error("remote control not supported by peer")]
    RemoteNotSupported,
}
