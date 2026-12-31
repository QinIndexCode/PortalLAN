pub mod cleanup;
pub mod db;
pub mod keystore_win;
pub mod local_fs;
pub mod paths;
pub mod space;

pub use local_fs::LocalFsReceiveStorage;
pub use space::{RealSpaceProvider, SpaceProvider};

use async_trait::async_trait;
use portallan_proto::{
    message::ReceiveDestination, CLUSTER_ALIGN_BYTES, UNKNOWN_SIZE_MIN_FREE_BYTES,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage unavailable or not writable: {0}")]
    Unavailable(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("path rejected: {0}")]
    PathRejected(String),
    #[error("symlink escape detected: {0}")]
    SymlinkDetected(String),
    #[error("disk full: shortfall {shortfall_bytes} bytes, reclaimable orphans {reclaimable_orphan_bytes} bytes")]
    DiskFull {
        shortfall_bytes: u64,
        available_bytes: u64,
        required_bytes: u64,
        reclaimable_orphan_bytes: u64,
    },
    #[error("chunk integrity mismatch at chunk {0}")]
    ChunkHashMismatch(u32),
    #[error("file integrity mismatch")]
    FileHashMismatch,
    #[error("file size mismatch: expected {expected}, got {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpaceInfo {
    pub volume_key: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub is_system_volume: bool,
}

impl VolumeSpaceInfo {
    pub fn watermark_bytes(&self) -> u64 {
        compute_watermark(self.total_bytes, self.is_system_volume)
    }

    /// Bytes actually available above the mandatory safety watermark.
    pub fn usable_above_watermark(&self, already_reserved: u64) -> u64 {
        self.available_bytes
            .saturating_sub(self.watermark_bytes())
            .saturating_sub(already_reserved)
    }
}

/// Mandatory safety watermark:
/// - System volume / Android internal: `min(5 GiB, max(2 GiB, 2% total_bytes))`
/// - Windows non-system data drive: `512 MiB`
pub fn compute_watermark(total_bytes: u64, is_system_volume: bool) -> u64 {
    if is_system_volume {
        let two_pct = total_bytes / 50;
        two_pct.max(2 * GIB).min(5 * GIB)
    } else {
        512 * MIB
    }
}

/// Rounds a file size up to the 4 KiB filesystem cluster allocation boundary without overflowing.
pub fn align_to_cluster(bytes: u64) -> u64 {
    if bytes == 0 {
        0
    } else {
        bytes
            .div_ceil(CLUSTER_ALIGN_BYTES)
            .saturating_mul(CLUSTER_ALIGN_BYTES)
    }
}

#[derive(Debug, Clone)]
pub struct SpaceRequest {
    /// Expected total bytes (`None` for `UNKNOWN_SIZE` streams).
    pub total_size: Option<u64>,
    /// Bytes already written in an existing `.part` file when resuming.
    pub already_written_bytes: u64,
    /// True when the incoming file is skipped as a local duplicate.
    pub is_duplicate_skip: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceReject {
    pub shortfall_bytes: u64,
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub watermark_bytes: u64,
    pub reserved_bytes: u64,
    pub reclaimable_orphan_bytes: u64,
}

/// Thread-safe per-volume reservation ledger preventing concurrent streams from overcommitting disk.
#[derive(Debug, Clone, Default)]
pub struct VolumeSpaceLedger {
    inner: Arc<Mutex<HashMap<String, u64>>>,
}

impl VolumeSpaceLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserved_for(&self, volume_key: &str) -> u64 {
        *self.inner.lock().unwrap().get(volume_key).unwrap_or(&0)
    }

    /// Atomically checks free space above watermark minus active reservations and reserves delta bytes.
    pub fn reserve(
        &self,
        info: &VolumeSpaceInfo,
        req: &SpaceRequest,
        reclaimable_orphan_bytes: u64,
    ) -> Result<SpaceReservation, SpaceReject> {
        if req.is_duplicate_skip {
            return Ok(SpaceReservation {
                ledger: self.clone(),
                volume_key: info.volume_key.clone(),
                remaining_reserved: 0,
            });
        }

        let required = match req.total_size {
            Some(total) => {
                let delta = total.saturating_sub(req.already_written_bytes);
                align_to_cluster(delta)
            }
            None => UNKNOWN_SIZE_MIN_FREE_BYTES,
        };

        let mut map = self.inner.lock().unwrap();
        let current_reserved = *map.get(&info.volume_key).unwrap_or(&0);
        let watermark = info.watermark_bytes();
        let usable = info
            .available_bytes
            .saturating_sub(watermark)
            .saturating_sub(current_reserved);

        if required > usable {
            return Err(SpaceReject {
                shortfall_bytes: required.saturating_sub(usable),
                available_bytes: info.available_bytes,
                required_bytes: required,
                watermark_bytes: watermark,
                reserved_bytes: current_reserved,
                reclaimable_orphan_bytes,
            });
        }

        map.insert(info.volume_key.clone(), current_reserved.saturating_add(required));
        Ok(SpaceReservation {
            ledger: self.clone(),
            volume_key: info.volume_key.clone(),
            remaining_reserved: required,
        })
    }

    fn release_amount(&self, volume_key: &str, amount: u64) {
        if amount == 0 {
            return;
        }
        let mut map = self.inner.lock().unwrap();
        if let Some(entry) = map.get_mut(volume_key) {
            *entry = entry.saturating_sub(amount);
            if *entry == 0 {
                map.remove(volume_key);
            }
        }
    }
}

/// RAII reservation released automatically when a stream finishes, fails, or drops.
#[derive(Debug)]
pub struct SpaceReservation {
    ledger: VolumeSpaceLedger,
    volume_key: String,
    remaining_reserved: u64,
}

impl SpaceReservation {
    pub fn reserved_bytes(&self) -> u64 {
        self.remaining_reserved
    }

    /// Decrements reservation as bytes are physically written to disk (real free space drops accordingly).
    pub fn mark_written(&mut self, bytes: u64) {
        let dec = bytes.min(self.remaining_reserved);
        if dec > 0 {
            self.ledger.release_amount(&self.volume_key, dec);
            self.remaining_reserved -= dec;
        }
    }

    pub fn release(&mut self) {
        let rem = self.remaining_reserved;
        if rem > 0 {
            self.ledger.release_amount(&self.volume_key, rem);
            self.remaining_reserved = 0;
        }
    }
}

impl Drop for SpaceReservation {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Debug, Clone)]
pub struct ResumeState {
    pub verified_chunks: Vec<u8>,
    pub already_written_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct FileOpenSpec {
    pub batch_id: String,
    pub file_id: u32,
    pub safe_rel_path: PathBuf,
    pub total_size: Option<u64>,
    pub destination: ReceiveDestination,
    pub dedup_hash: Option<[u8; 32]>,
    pub resume_existing: bool,
}

#[derive(Debug, Clone)]
pub struct FinalizedFile {
    pub final_path: PathBuf,
    pub final_name: String,
    pub bytes_received: u64,
    pub file_digest: [u8; 32],
}

#[derive(Debug, Clone, Default)]
pub struct CleanupReport {
    pub removed_files: usize,
    pub freed_bytes: u64,
}

/// Platform-agnostic sink for a single incoming file stream.
/// Windows writes `.part` + `.resume` and atomically renames; Android Phase 3 can use private temp or `MediaStore` `IS_PENDING`.
#[async_trait]
pub trait FileSink: Send {
    async fn write_slice(
        &mut self,
        chunk_idx: u32,
        slice_offset: u32,
        data: &[u8],
    ) -> Result<(), StorageError>;

    async fn commit_chunk(
        &mut self,
        chunk_idx: u32,
        chunk_len: u32,
        expected_digest: &[u8; 32],
    ) -> Result<(), StorageError>;

    fn bytes_written(&self) -> u64;

    /// Bytes currently held in `VolumeSpaceLedger` by this sink (subtracted during own headroom checks).
    fn own_reserved_bytes(&self) -> u64 {
        0
    }

    async fn finalize(
        self: Box<Self>,
        final_total_size: u64,
        expected_file_digest: &[u8; 32],
    ) -> Result<FinalizedFile, StorageError>;

    async fn abort(self: Box<Self>, keep_for_resume: bool) -> Result<(), StorageError>;
}

/// Platform-agnostic storage root abstraction (Windows LocalFS vs Android Scoped Storage / MediaStore).
#[async_trait]
pub trait ReceiveStorage: Send + Sync {
    fn root_path(&self) -> &Path;

    fn agent_inbox_path(&self) -> PathBuf {
        self.root_path().join("agent-inbox")
    }

    fn query_space(&self) -> Result<VolumeSpaceInfo, StorageError>;

    fn reclaimable_orphan_bytes(&self) -> Result<u64, StorageError>;

    fn cleanup_orphans(&self, max_age_secs: u64) -> Result<CleanupReport, StorageError>;

    /// Checks whether a duplicate already exists strictly within this destination's received index.
    async fn find_duplicate(
        &self,
        destination: ReceiveDestination,
        dedup_hash: &[u8; 32],
    ) -> Result<bool, StorageError>;

    async fn probe_resume(
        &self,
        batch_id: &str,
        file_id: u32,
        destination: ReceiveDestination,
        safe_rel_path: &Path,
    ) -> Result<Option<ResumeState>, StorageError>;

    async fn probe_resume_for_peer(
        &self,
        _peer_device_id: &str,
        batch_id: &str,
        file_id: u32,
        destination: ReceiveDestination,
        safe_rel_path: &Path,
        _expected_total_size: Option<u64>,
    ) -> Result<Option<ResumeState>, StorageError> {
        self.probe_resume(batch_id, file_id, destination, safe_rel_path)
            .await
    }

    async fn open_sink(
        &self,
        spec: FileOpenSpec,
        reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError>;

    async fn open_sink_for_peer(
        &self,
        _peer_device_id: &str,
        spec: FileOpenSpec,
        reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError> {
        self.open_sink(spec, reservation).await
    }

    /// Validates that an `UNKNOWN_SIZE` stream still has enough space above the safety watermark.
    fn check_unknown_stream_headroom(&self, current_reserved_other: u64) -> Result<(), SpaceReject> {
        let info = self
            .query_space()
            .map_err(|_| SpaceReject {
                shortfall_bytes: UNKNOWN_SIZE_MIN_FREE_BYTES,
                available_bytes: 0,
                required_bytes: UNKNOWN_SIZE_MIN_FREE_BYTES,
                watermark_bytes: 0,
                reserved_bytes: current_reserved_other,
                reclaimable_orphan_bytes: 0,
            })?;
        let watermark = info.watermark_bytes();
        let usable = info
            .available_bytes
            .saturating_sub(watermark)
            .saturating_sub(current_reserved_other);
        if usable == 0 {
            let orphans = self.reclaimable_orphan_bytes().unwrap_or(0);
            Err(SpaceReject {
                shortfall_bytes: watermark
                    .saturating_add(current_reserved_other)
                    .saturating_sub(info.available_bytes)
                    .max(1),
                available_bytes: info.available_bytes,
                required_bytes: watermark.saturating_add(current_reserved_other),
                watermark_bytes: watermark,
                reserved_bytes: current_reserved_other,
                reclaimable_orphan_bytes: orphans,
            })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_rules_match_spec() {
        // 100 GiB system drive: 2% = 2 GiB
        assert_eq!(compute_watermark(100 * GIB, true), 2 * GIB);
        // 50 GiB system drive: 2% = 1 GiB -> clamped up to 2 GiB
        assert_eq!(compute_watermark(50 * GIB, true), 2 * GIB);
        // 1 TiB system drive: 2% = 20.48 GiB -> clamped down to 5 GiB
        assert_eq!(compute_watermark(1024 * GIB, true), 5 * GIB);
        // Non-system data drive: fixed 512 MiB
        assert_eq!(compute_watermark(1024 * GIB, false), 512 * MIB);
    }

    #[test]
    fn ledger_handles_concurrency_resume_and_cluster_rounding() {
        let ledger = VolumeSpaceLedger::new();
        let info = VolumeSpaceInfo {
            volume_key: "D:".to_string(),
            total_bytes: 100 * GIB,
            available_bytes: 512 * MIB + 12 * 1024, // exactly 12 KiB usable above 512 MiB watermark
            is_system_volume: false,
        };

        // 3 tiny 1-byte files => each aligns to 4 KiB => 12 KiB total exact fit!
        let _r1 = ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(1),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let _r2 = ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(100),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let r3 = ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(4096),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();

        // 4th tiny file must fail with exact 4096 shortfall.
        let err = ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(1),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                8192,
            )
            .unwrap_err();
        assert_eq!(err.shortfall_bytes, 4096);
        assert_eq!(err.reclaimable_orphan_bytes, 8192);

        // Resume with already_written_bytes == total_size takes 0 additional bytes!
        assert!(ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(10 * MIB),
                    already_written_bytes: 10 * MIB,
                    is_duplicate_skip: false,
                },
                0,
            )
            .is_ok());

        // Duplicate skip takes 0 bytes!
        assert!(ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(99 * GIB),
                    already_written_bytes: 0,
                    is_duplicate_skip: true,
                },
                0,
            )
            .is_ok());

        // Dropping r3 releases 4096 bytes.
        drop(r3);
        assert!(ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(1),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .is_ok());
    }

    #[test]
    fn align_to_cluster_never_overflows_or_wraps() {
        assert_eq!(align_to_cluster(0), 0);
        assert_eq!(align_to_cluster(1), 4096);
        assert_eq!(align_to_cluster(4096), 4096);
        assert_eq!(align_to_cluster(u64::MAX), u64::MAX);
        assert_eq!(align_to_cluster(u64::MAX - 10), u64::MAX);

        let ledger = VolumeSpaceLedger::new();
        let info = VolumeSpaceInfo {
            volume_key: "C:\\".to_string(),
            total_bytes: 100 * GIB,
            available_bytes: 50 * GIB,
            is_system_volume: true,
        };
        let err = ledger
            .reserve(
                &info,
                &SpaceRequest {
                    total_size: Some(u64::MAX),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap_err();
        assert!(err.shortfall_bytes > 0);
    }
}
