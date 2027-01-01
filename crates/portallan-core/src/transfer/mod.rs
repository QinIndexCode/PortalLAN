pub mod rate;
pub mod record_io;
pub mod session;

use portallan_proto::message::{FileTransferError, ReceiveDestination, RejectReason, TransferSource};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::sync::Mutex;

/// Input source for sending a file or virtual stream (e.g. Android `content://` pipe).
pub enum ByteSource {
    /// Local file path (supports seek/skip for resume and optional fast dedup hash).
    Path(PathBuf),
    /// Sequential unknown-length stream (Android `content://`, pipes, generated buffers).
    Stream(Arc<Mutex<Box<dyn AsyncRead + Unpin + Send>>>),
}

#[derive(Clone)]
pub struct SendItem {
    pub file_id: u32,
    pub rel_path: String,
    pub total_size: Option<u64>,
    pub mime: Option<String>,
    pub dedup_hash: Option<[u8; 32]>,
    pub source: SendSource,
}

#[derive(Clone)]
pub enum SendSource {
    Path(PathBuf),
    /// Already-opened OS file handle (used by MCP TOCTOU-locked sends so path is never re-opened).
    OpenFile {
        file: Arc<std::sync::Mutex<std::fs::File>>,
    },
    UnknownStream {
        reader: Arc<Mutex<Box<dyn AsyncRead + Unpin + Send>>>,
    },
    Bytes(Arc<Vec<u8>>),
}

impl SendItem {
    pub fn from_path(file_id: u32, path: PathBuf, rel_path: String) -> std::io::Result<Self> {
        let meta = std::fs::metadata(&path)?;
        Ok(Self {
            file_id,
            rel_path,
            total_size: Some(meta.len()),
            mime: None,
            dedup_hash: None,
            source: SendSource::Path(path),
        })
    }

    pub fn from_open_file(
        file_id: u32,
        file: std::fs::File,
        rel_path: String,
    ) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self {
            file_id,
            rel_path,
            total_size: Some(meta.len()),
            mime: None,
            dedup_hash: None,
            source: SendSource::OpenFile {
                file: Arc::new(std::sync::Mutex::new(file)),
            },
        })
    }

    pub fn from_bytes(file_id: u32, rel_path: String, bytes: Vec<u8>) -> Self {
        let len = bytes.len() as u64;
        Self {
            file_id,
            rel_path,
            total_size: Some(len),
            mime: None,
            dedup_hash: None,
            source: SendSource::Bytes(Arc::new(bytes)),
        }
    }

    pub fn from_unknown_stream(
        file_id: u32,
        rel_path: String,
        reader: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Self {
        Self {
            file_id,
            rel_path,
            total_size: None,
            mime: None,
            dedup_hash: None,
            source: SendSource::UnknownStream {
                reader: Arc::new(Mutex::new(reader)),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum FileSendOutcome {
    Completed {
        file_id: u32,
        rel_path: String,
        final_name: String,
        bytes_sent: u64,
    },
    SkippedDuplicate {
        file_id: u32,
        rel_path: String,
    },
    Rejected {
        file_id: u32,
        rel_path: String,
        reason: RejectReason,
    },
    Cancelled {
        file_id: u32,
        rel_path: String,
        reason: String,
        shortfall_bytes: Option<u64>,
        reclaimable_orphan_bytes: Option<u64>,
    },
    Failed {
        file_id: u32,
        rel_path: String,
        error: FileTransferError,
    },
}

#[derive(Debug, Clone)]
pub struct BatchSendResult {
    pub batch_id: String,
    pub outcomes: Vec<FileSendOutcome>,
    pub destination: ReceiveDestination,
    pub source: TransferSource,
}
