use super::{
    cleanup, paths::validate_receive_root, space::RealSpaceProvider, CleanupReport, FileOpenSpec,
    FileSink, FinalizedFile, ReceiveStorage, ResumeState, SpaceProvider, SpaceReservation,
    StorageError, VolumeSpaceInfo,
};
use async_trait::async_trait;
use portallan_crypto::hash::StreamHasher;
use portallan_proto::message::{bitmap_get, bitmap_set, ReceiveDestination};
use portallan_proto::{sanitize::is_within_root, CHUNK_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResumeMeta {
    batch_id: String,
    file_id: u32,
    rel_path: String,
    destination: ReceiveDestination,
    total_size: Option<u64>,
    verified_chunks: Vec<u8>,
    chunk_lens: BTreeMap<u32, u32>,
    chunk_hashes: BTreeMap<u32, [u8; 32]>,
}

/// Windows/desktop local filesystem implementation of `ReceiveStorage`.
/// Stages all incomplete transfers in `<receive_root>/.portallan-tmp/` on the same volume
/// and atomically renames into `<receive_root>/` or `<receive_root>/agent-inbox/` after BLAKE3 verification.
pub struct LocalFsReceiveStorage {
    root: PathBuf,
    tmp_dir: PathBuf,
    space_provider: Arc<dyn SpaceProvider>,
    dedup_index: Arc<Mutex<HashSet<(String, [u8; 32])>>>,
    rename_lock: Arc<Mutex<()>>,
}

impl LocalFsReceiveStorage {
    pub fn new(root: PathBuf) -> Result<Self, StorageError> {
        Self::with_space_provider(root, Arc::new(RealSpaceProvider))
    }

    pub fn with_space_provider(
        root: PathBuf,
        space_provider: Arc<dyn SpaceProvider>,
    ) -> Result<Self, StorageError> {
        validate_receive_root(&root)?;
        let tmp_dir = root.join(".portallan-tmp");
        Ok(Self {
            root,
            tmp_dir,
            space_provider,
            dedup_index: Arc::new(Mutex::new(HashSet::new())),
            rename_lock: Arc::new(Mutex::new(())),
        })
    }

    /// Preloads existing received hashes from SQLite into the in-memory dedup lookup set.
    pub fn seed_dedup_entry(&self, destination: ReceiveDestination, digest: [u8; 32]) {
        self.dedup_index
            .lock()
            .unwrap()
            .insert((dest_key(destination).to_string(), digest));
    }

    fn dest_root(&self, destination: ReceiveDestination) -> PathBuf {
        match destination {
            ReceiveDestination::Default => self.root.clone(),
            ReceiveDestination::AgentInbox => self.root.join("agent-inbox"),
        }
    }

    fn staging_paths(&self, batch_id: &str, file_id: u32) -> (PathBuf, PathBuf) {
        let safe_batch: String = batch_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let stem = format!("{safe_batch}-{file_id}");
        (
            self.tmp_dir.join(format!("{stem}.part")),
            self.tmp_dir.join(format!("{stem}.resume")),
        )
    }
}

fn dest_key(d: ReceiveDestination) -> &'static str {
    match d {
        ReceiveDestination::Default => "default",
        ReceiveDestination::AgentInbox => "agent_inbox",
    }
}

#[async_trait]
impl ReceiveStorage for LocalFsReceiveStorage {
    fn root_path(&self) -> &Path {
        &self.root
    }

    fn query_space(&self) -> Result<VolumeSpaceInfo, StorageError> {
        self.space_provider.query_space(&self.root)
    }

    fn reclaimable_orphan_bytes(&self) -> Result<u64, StorageError> {
        cleanup::scan_orphan_bytes(&self.tmp_dir)
    }

    fn cleanup_orphans(&self, max_age_secs: u64) -> Result<CleanupReport, StorageError> {
        cleanup::purge_orphans(&self.tmp_dir, max_age_secs)
    }

    async fn find_duplicate(
        &self,
        destination: ReceiveDestination,
        dedup_hash: &[u8; 32],
    ) -> Result<bool, StorageError> {
        Ok(self
            .dedup_index
            .lock()
            .unwrap()
            .contains(&(dest_key(destination).to_string(), *dedup_hash)))
    }

    async fn probe_resume(
        &self,
        batch_id: &str,
        file_id: u32,
        destination: ReceiveDestination,
        safe_rel_path: &Path,
    ) -> Result<Option<ResumeState>, StorageError> {
        let (part_path, meta_path) = self.staging_paths(batch_id, file_id);
        if !part_path.exists() || !meta_path.exists() {
            return Ok(None);
        }
        let Ok(raw) = std::fs::read(&meta_path) else {
            return Ok(None);
        };
        let Ok(meta) = serde_json::from_slice::<ResumeMeta>(&raw) else {
            return Ok(None);
        };
        if meta.destination != destination
            || meta.rel_path != safe_rel_path.to_string_lossy()
        {
            return Ok(None);
        }
        let already_written_bytes: u64 = meta.chunk_lens.values().map(|&l| l as u64).sum();
        Ok(Some(ResumeState {
            verified_chunks: meta.verified_chunks,
            already_written_bytes,
        }))
    }

    async fn open_sink(
        &self,
        spec: FileOpenSpec,
        reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError> {
        let dest_base = self.dest_root(spec.destination);
        std::fs::create_dir_all(&dest_base)?;
        ensure_no_symlink_components(&dest_base, &spec.safe_rel_path)?;

        let (part_path, meta_path) = self.staging_paths(&spec.batch_id, spec.file_id);
        std::fs::create_dir_all(&self.tmp_dir)?;

        let meta = if spec.resume_existing && meta_path.exists() && part_path.exists() {
            let raw = std::fs::read(&meta_path)?;
            serde_json::from_slice::<ResumeMeta>(&raw).unwrap_or(ResumeMeta {
                batch_id: spec.batch_id.clone(),
                file_id: spec.file_id,
                rel_path: spec.safe_rel_path.to_string_lossy().to_string(),
                destination: spec.destination,
                total_size: spec.total_size,
                verified_chunks: Vec::new(),
                chunk_lens: BTreeMap::new(),
                chunk_hashes: BTreeMap::new(),
            })
        } else {
            ResumeMeta {
                batch_id: spec.batch_id.clone(),
                file_id: spec.file_id,
                rel_path: spec.safe_rel_path.to_string_lossy().to_string(),
                destination: spec.destination,
                total_size: spec.total_size,
                verified_chunks: Vec::new(),
                chunk_lens: BTreeMap::new(),
                chunk_hashes: BTreeMap::new(),
            }
        };

        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(!spec.resume_existing)
            .open(&part_path)?;

        let initial_bytes: u64 = meta.chunk_lens.values().map(|&l| l as u64).sum();
        Ok(Box::new(LocalFsFileSink {
            dest_base,
            safe_rel_path: spec.safe_rel_path,
            destination: spec.destination,
            part_path,
            meta_path,
            file,
            meta,
            bytes_written: initial_bytes,
            reservation,
            dedup_index: self.dedup_index.clone(),
            rename_lock: self.rename_lock.clone(),
        }))
    }
}

struct LocalFsFileSink {
    dest_base: PathBuf,
    safe_rel_path: PathBuf,
    destination: ReceiveDestination,
    part_path: PathBuf,
    meta_path: PathBuf,
    file: std::fs::File,
    meta: ResumeMeta,
    bytes_written: u64,
    reservation: SpaceReservation,
    dedup_index: Arc<Mutex<HashSet<(String, [u8; 32])>>>,
    rename_lock: Arc<Mutex<()>>,
}

#[async_trait]
impl FileSink for LocalFsFileSink {
    async fn write_slice(
        &mut self,
        chunk_idx: u32,
        slice_offset: u32,
        data: &[u8],
    ) -> Result<(), StorageError> {
        let abs_offset = (chunk_idx as u64)
            .saturating_mul(CHUNK_SIZE as u64)
            .saturating_add(slice_offset as u64);
        self.file.seek(SeekFrom::Start(abs_offset))?;
        self.file.write_all(data)?;
        self.bytes_written = self.bytes_written.saturating_add(data.len() as u64);
        self.reservation.mark_written(data.len() as u64);
        Ok(())
    }

    async fn commit_chunk(
        &mut self,
        chunk_idx: u32,
        chunk_len: u32,
        expected_digest: &[u8; 32],
    ) -> Result<(), StorageError> {
        self.file.flush()?;
        let abs_offset = (chunk_idx as u64).saturating_mul(CHUNK_SIZE as u64);
        self.file.seek(SeekFrom::Start(abs_offset))?;
        let mut buf = vec![0u8; chunk_len as usize];
        self.file.read_exact(&mut buf)?;

        let mut hasher = StreamHasher::new();
        hasher.update(&buf);
        let actual = hasher.finalize();
        if &actual != expected_digest {
            return Err(StorageError::ChunkHashMismatch(chunk_idx));
        }

        if !bitmap_get(&self.meta.verified_chunks, chunk_idx) {
            bitmap_set(&mut self.meta.verified_chunks, chunk_idx);
        }
        self.meta.chunk_lens.insert(chunk_idx, chunk_len);
        self.meta.chunk_hashes.insert(chunk_idx, actual);

        // Persist `.resume` atomically via temp file.
        let encoded = serde_json::to_vec(&self.meta)
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        let meta_tmp = self.meta_path.with_extension("resume.tmp");
        std::fs::write(&meta_tmp, encoded)?;
        std::fs::rename(&meta_tmp, &self.meta_path)?;
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    async fn finalize(
        mut self: Box<Self>,
        final_total_size: u64,
        expected_file_digest: &[u8; 32],
    ) -> Result<FinalizedFile, StorageError> {
        self.file.flush()?;
        let actual_size = self.file.metadata()?.len();
        if actual_size != final_total_size {
            self.reservation.release();
            return Err(StorageError::SizeMismatch {
                expected: final_total_size,
                actual: actual_size,
            });
        }

        // Verify whole-file BLAKE3 before atomic promotion.
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = StreamHasher::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let actual_digest = hasher.finalize();
        if &actual_digest != expected_file_digest {
            self.reservation.release();
            return Err(StorageError::FileHashMismatch);
        }

        // Close file handle before rename (required on Windows).
        drop(self.file);

        // Verify destination parent path stays inside root and has no symlink escapes.
        let target_candidate = self.dest_base.join(&self.safe_rel_path);
        ensure_no_symlink_components(&self.dest_base, &self.safe_rel_path)?;
        if let Some(parent) = target_candidate.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let canon_base = std::fs::canonicalize(&self.dest_base)?;
        let parent_dir = target_candidate.parent().unwrap_or(&self.dest_base);
        let canon_parent = std::fs::canonicalize(parent_dir)?;
        let file_name = target_candidate
            .file_name()
            .ok_or_else(|| StorageError::PathRejected("missing filename".to_string()))?;
        let check_target = canon_parent.join(file_name);
        if !is_within_root(&canon_base, &check_target) {
            self.reservation.release();
            return Err(StorageError::SymlinkDetected(
                check_target.display().to_string(),
            ));
        }

        // Resolve collision without overwriting existing files.
        let final_path = {
            let _guard = self.rename_lock.lock().unwrap();
            let chosen = resolve_unique_path(&canon_parent.join(file_name));
            std::fs::rename(&self.part_path, &chosen)?;
            chosen
        };
        let _ = std::fs::remove_file(&self.meta_path);

        self.dedup_index
            .lock()
            .unwrap()
            .insert((dest_key(self.destination).to_string(), actual_digest));

        let final_name = final_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();

        self.reservation.release();

        Ok(FinalizedFile {
            final_path,
            final_name,
            bytes_received: final_total_size,
            file_digest: actual_digest,
        })
    }

    async fn abort(mut self: Box<Self>, keep_for_resume: bool) -> Result<(), StorageError> {
        let _ = self.file.flush();
        drop(self.file);
        if !keep_for_resume {
            let _ = std::fs::remove_file(&self.part_path);
            let _ = std::fs::remove_file(&self.meta_path);
        }
        self.reservation.release();
        Ok(())
    }
}

/// Checks every existing path component beneath `base` to reject symlinks/junctions.
fn ensure_no_symlink_components(base: &Path, rel: &Path) -> Result<(), StorageError> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(StorageError::SymlinkDetected(cur.display().to_string()));
            }
        }
    }
    Ok(())
}

fn resolve_unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();

    for idx in 1..10_000u32 {
        let candidate = parent.join(format!("{stem} ({idx}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}-{}{ext}", uuid::Uuid::new_v4()))
}
