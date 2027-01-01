use super::{
    cleanup,
    paths::{ensure_not_reparse_or_symlink, is_reparse_or_symlink, validate_receive_root},
    space::RealSpaceProvider,
    CleanupReport, FileOpenSpec, FileSink, FinalizedFile, ReceiveStorage, ResumeState,
    SpaceProvider, SpaceReservation, StorageError, VolumeSpaceInfo,
};
use async_trait::async_trait;
use portallan_crypto::hash::{blake3_digest, StreamHasher};
use portallan_crypto::identity::to_hex;
use portallan_proto::message::{bitmap_get, bitmap_set, ReceiveDestination};
use portallan_proto::sanitize::{is_reserved_agent_inbox_segment, is_within_root, truncate_utf16};
use portallan_proto::{CHUNK_SIZE, MAX_INFLIGHT_CHUNK_WINDOW, MAX_SAFE_FILE_SIZE_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

const NTFS_MAX_SEGMENT_UTF16: usize = 255;
/// Batch `.part`/`.resume.idx` `sync_data()` calls until ~8 MiB has been committed.
const SYNC_BATCH_BYTES: u64 = 8 * CHUNK_SIZE as u64;
/// Flush pending index records once this many chunks accumulated (also bounds zero-length chunks).
const MAX_PENDING_IDX_RECORDS: usize = 64;
/// Bound in-memory chunk hash states to 2x the receiver chunk window (prevents memory growth).
const MAX_CHUNK_MEM_HASH_ENTRIES: usize = 2
    * (MAX_INFLIGHT_CHUNK_WINDOW / CHUNK_SIZE as u64) as usize;
/// Maximum disjoint byte intervals tracked per active sink (prevents O(N^2) Vec::splice DoS).
const MAX_WRITTEN_INTERVALS: usize = 512;
/// Fixed binary record size for `.resume.idx`: `[chunk_idx: u32 LE][chunk_len: u32 LE][blake3: 32B][tag4: 4B]`.
const RESUME_IDX_RECORD_LEN: usize = 44;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResumeMeta {
    batch_id: String,
    file_id: u32,
    rel_path: String,
    destination: ReceiveDestination,
    total_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_chunks: Vec<u8>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    chunk_lens: BTreeMap<u32, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    chunk_hashes: BTreeMap<u32, [u8; 32]>,
}

struct LoadedResume {
    meta: ResumeMeta,
    already_written_bytes: u64,
    committed_frontier: u64,
    valid_idx_len: u64,
    part_len: u64,
}

fn encode_resume_idx_record(
    chunk_idx: u32,
    chunk_len: u32,
    digest: &[u8; 32],
) -> [u8; RESUME_IDX_RECORD_LEN] {
    let mut rec = [0u8; RESUME_IDX_RECORD_LEN];
    rec[0..4].copy_from_slice(&chunk_idx.to_le_bytes());
    rec[4..8].copy_from_slice(&chunk_len.to_le_bytes());
    rec[8..40].copy_from_slice(digest);
    let tag = blake3_digest(&rec[..40]);
    rec[40..44].copy_from_slice(&tag[..4]);
    rec
}

fn decode_resume_idx_record(rec: &[u8; RESUME_IDX_RECORD_LEN]) -> Option<(u32, u32, [u8; 32])> {
    let tag = blake3_digest(&rec[..40]);
    if rec[40..44] != tag[..4] {
        return None;
    }
    let chunk_idx = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
    let chunk_len = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&rec[8..40]);
    Some((chunk_idx, chunk_len, digest))
}

/// Writes buffered `.resume.idx` records after making all corresponding `.part` bytes durable.
/// Invariant: data `sync_data()` always completes before any referencing index record is appended.
fn sync_pending_idx(
    file: &mut std::fs::File,
    idx_file: &mut Option<std::fs::File>,
    idx_path: &Path,
    pending: &mut Vec<(u32, u32, [u8; 32])>,
    bytes_since_sync: &mut u64,
    idx_sync_dirty: &mut bool,
) -> Result<(), StorageError> {
    if pending.is_empty() && !*idx_sync_dirty {
        *bytes_since_sync = 0;
        return Ok(());
    }
    if !pending.is_empty() {
        // Invariant: data must be durable before any referencing index record hits disk.
        file.sync_data()?;
        if idx_file.is_none() {
            ensure_not_reparse_or_symlink(idx_path)?;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(idx_path)?;
            *idx_file = Some(f);
        }
    }
    let Some(idxf) = idx_file.as_mut() else {
        return Err(StorageError::Io(std::io::Error::other(
            "resume idx file open failed",
        )));
    };
    let start_len = idxf.seek(SeekFrom::End(0))?;
    let mut consumed_records = 0u64;
    let mut failed: Option<std::io::Error> = None;
    // Consume each record only after its complete write succeeds so a later retry cannot duplicate it.
    while let Some(&(chunk_idx, chunk_len, digest)) = pending.first() {
        let rec = encode_resume_idx_record(chunk_idx, chunk_len, &digest);
        if let Err(e) = idxf.write_all(&rec) {
            failed = Some(e);
            break;
        }
        pending.remove(0);
        *bytes_since_sync = bytes_since_sync.saturating_sub(chunk_len as u64);
        consumed_records += 1;
        *idx_sync_dirty = true;
    }
    if failed.is_none() {
        if let Err(e) = idxf.sync_data() {
            failed = Some(e);
        } else {
            *idx_sync_dirty = false;
        }
    }
    if let Some(e) = failed {
        // Roll back a torn/partial trailing record written before the failure; complete consumed
        // records stay on disk (dirty if sync_data was not reached) and are already out of `pending`.
        let rollback_to =
            start_len.saturating_add(consumed_records * RESUME_IDX_RECORD_LEN as u64);
        if idxf.set_len(rollback_to).is_ok() {
            let _ = idxf.seek(SeekFrom::End(0));
        }
        return Err(StorageError::Io(e));
    }
    Ok(())
}

/// Per-chunk in-memory hash state used to avoid reading back sequentially-written chunks.
enum ChunkMemHash {
    Sequential {
        hasher: StreamHasher,
        next_offset: u32,
    },
    /// Slices were written out of order or overwritten; fall back to disk readback.
    Fallback,
}

fn check_destination_isolation(
    destination: ReceiveDestination,
    safe_rel: &Path,
) -> Result<(), StorageError> {
    if destination == ReceiveDestination::Default && is_reserved_agent_inbox_segment(safe_rel) {
        return Err(StorageError::PathRejected(
            "destination 'default' cannot write into reserved 'agent-inbox/' directory".to_string(),
        ));
    }
    Ok(())
}

fn remove_staging_files_if_safe(part_path: &Path, meta_path: &Path, idx_path: &Path) {
    let meta_tmp = meta_path.with_extension("resume.tmp");
    for p in [part_path, meta_path, idx_path, meta_tmp.as_path()] {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            if !is_reparse_or_symlink(&meta) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn load_and_validate_resume(
    part_path: &Path,
    meta_path: &Path,
    idx_path: &Path,
    expected_batch_id: &str,
    expected_file_id: u32,
    expected_destination: ReceiveDestination,
    expected_rel_str: &str,
    expected_total_size: Option<u64>,
) -> Result<Option<LoadedResume>, StorageError> {
    // Reject symlinks/reparse points on staging files before reading or deleting anything.
    ensure_not_reparse_or_symlink(part_path)?;
    ensure_not_reparse_or_symlink(meta_path)?;
    ensure_not_reparse_or_symlink(idx_path)?;

    let part_meta = match std::fs::symlink_metadata(part_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err(StorageError::SymlinkDetected(part_path.display().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StorageError::Io(e)),
    };
    let meta_stat = match std::fs::symlink_metadata(meta_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err(StorageError::SymlinkDetected(meta_path.display().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StorageError::Io(e)),
    };
    let _ = meta_stat;

    let raw = match std::fs::read(meta_path) {
        Ok(b) => b,
        Err(_) => {
            remove_staging_files_if_safe(part_path, meta_path, idx_path);
            return Ok(None);
        }
    };
    let mut meta = match serde_json::from_slice::<ResumeMeta>(&raw) {
        Ok(m) => m,
        Err(_) => {
            remove_staging_files_if_safe(part_path, meta_path, idx_path);
            return Ok(None);
        }
    };

    if meta.batch_id != expected_batch_id
        || meta.file_id != expected_file_id
        || meta.destination != expected_destination
        || meta.rel_path != expected_rel_str
        || meta.total_size != expected_total_size
    {
        remove_staging_files_if_safe(part_path, meta_path, idx_path);
        return Ok(None);
    }

    // Merge append-only binary `.resume.idx` records (tolerant of a trailing torn record).
    let mut valid_idx_len = 0u64;
    match std::fs::symlink_metadata(idx_path) {
        Ok(m) if m.is_file() => {
            let idx_raw = match std::fs::read(idx_path) {
                Ok(b) => b,
                Err(_) => {
                    remove_staging_files_if_safe(part_path, meta_path, idx_path);
                    return Ok(None);
                }
            };
            let full_records = idx_raw.len() / RESUME_IDX_RECORD_LEN;
            for i in 0..full_records {
                let start = i * RESUME_IDX_RECORD_LEN;
                let mut rec = [0u8; RESUME_IDX_RECORD_LEN];
                rec.copy_from_slice(&idx_raw[start..start + RESUME_IDX_RECORD_LEN]);
                let Some((cidx, clen, chash)) = decode_resume_idx_record(&rec) else {
                    if i + 1 == full_records {
                        // Last record torn during crash; ignore trailing corrupt entry.
                        break;
                    }
                    remove_staging_files_if_safe(part_path, meta_path, idx_path);
                    return Ok(None);
                };
                if (clen as usize) > CHUNK_SIZE {
                    remove_staging_files_if_safe(part_path, meta_path, idx_path);
                    return Ok(None);
                }
                if !bitmap_get(&meta.verified_chunks, cidx) {
                    bitmap_set(&mut meta.verified_chunks, cidx);
                }
                meta.chunk_lens.insert(cidx, clen);
                meta.chunk_hashes.insert(cidx, chash);
                valid_idx_len = ((i + 1) * RESUME_IDX_RECORD_LEN) as u64;
            }
        }
        Ok(_) => return Err(StorageError::SymlinkDetected(idx_path.display().to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(StorageError::Io(e)),
    }

    let part_len = part_meta.len();

    // Ensure every bit set in `verified_chunks` has a corresponding `chunk_lens` record.
    for (byte_idx, &b) in meta.verified_chunks.iter().enumerate() {
        if b == 0 {
            continue;
        }
        for bit in 0..8u32 {
            if (b & (1 << bit)) != 0 {
                let cidx = (byte_idx as u32).saturating_mul(8).saturating_add(bit);
                if !meta.chunk_lens.contains_key(&cidx) {
                    remove_staging_files_if_safe(part_path, meta_path, idx_path);
                    return Ok(None);
                }
            }
        }
    }

    // Validate every committed chunk fits within actual `.part` length and declared size.
    let mut already_written_bytes = 0u64;
    let mut committed_frontier = 0u64;
    for (&idx, &len) in &meta.chunk_lens {
        if (len as usize) > CHUNK_SIZE {
            remove_staging_files_if_safe(part_path, meta_path, idx_path);
            return Ok(None);
        }
        let end = (idx as u64)
            .checked_mul(CHUNK_SIZE as u64)
            .and_then(|o| o.checked_add(len as u64));
        let fits_part = end.is_some_and(|e| e <= part_len);
        let fits_expected = expected_total_size.map_or(true, |ts| end.is_some_and(|e| e <= ts));
        if !fits_part || !fits_expected {
            remove_staging_files_if_safe(part_path, meta_path, idx_path);
            return Ok(None);
        }
        let end_val = end.unwrap();
        already_written_bytes = already_written_bytes.saturating_add(len as u64);
        committed_frontier = committed_frontier.max(end_val);
    }
    if expected_total_size.is_some_and(|ts| part_len > ts) {
        remove_staging_files_if_safe(part_path, meta_path, idx_path);
        return Ok(None);
    }

    Ok(Some(LoadedResume {
        meta,
        already_written_bytes,
        committed_frontier,
        valid_idx_len,
        part_len,
    }))
}

fn write_resume_header(meta_path: &Path, meta: &ResumeMeta) -> Result<(), StorageError> {
    let header = ResumeMeta {
        batch_id: meta.batch_id.clone(),
        file_id: meta.file_id,
        rel_path: meta.rel_path.clone(),
        destination: meta.destination,
        total_size: meta.total_size,
        verified_chunks: Vec::new(),
        chunk_lens: BTreeMap::new(),
        chunk_hashes: BTreeMap::new(),
    };
    let meta_tmp = meta_path.with_extension("resume.tmp");
    ensure_not_reparse_or_symlink(meta_path)?;
    ensure_not_reparse_or_symlink(&meta_tmp)?;
    let encoded = serde_json::to_vec(&header)
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
    {
        let mut tf = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&meta_tmp)?;
        tf.write_all(&encoded)?;
        tf.sync_all()?;
    }
    std::fs::rename(&meta_tmp, meta_path)?;
    Ok(())
}

/// RAII refcounted guard keeping a staging stem protected from `cleanup_orphans` while any sink is live.
struct ActiveStemGuard {
    active_stems: Arc<Mutex<HashMap<String, usize>>>,
    stem: String,
}

impl Drop for ActiveStemGuard {
    fn drop(&mut self) {
        let mut map = self.active_stems.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = map.get_mut(&self.stem) {
            if *cnt <= 1 {
                map.remove(&self.stem);
            } else {
                *cnt -= 1;
            }
        }
    }
}

/// Windows/desktop local filesystem implementation of `ReceiveStorage`.
/// Stages all incomplete transfers in `<receive_root>/.portallan-tmp/` on the same volume
/// and atomically moves without overwriting into `<receive_root>/` or `<receive_root>/agent-inbox/`
/// after BLAKE3 verification.
pub struct LocalFsReceiveStorage {
    root: PathBuf,
    tmp_dir: PathBuf,
    space_provider: Arc<dyn SpaceProvider>,
    dedup_index: Arc<Mutex<HashSet<(String, [u8; 32])>>>,
    active_stems: Arc<Mutex<HashMap<String, usize>>>,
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
            active_stems: Arc::new(Mutex::new(HashMap::new())),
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

    /// Computes a fixed-length collision-free staging stem using `BLAKE3(len(peer) || peer || batch_id)`.
    pub fn staging_stem_for(peer_device_id: &str, batch_id: &str, file_id: u32) -> String {
        let mut hasher = StreamHasher::new();
        hasher.update(&(peer_device_id.len() as u64).to_le_bytes());
        hasher.update(peer_device_id.as_bytes());
        hasher.update(batch_id.as_bytes());
        let digest = hasher.finalize();
        let prefix = to_hex(&digest[..8]);
        format!("{prefix}-{file_id}")
    }

    fn staging_paths_for(
        &self,
        peer_device_id: &str,
        batch_id: &str,
        file_id: u32,
    ) -> (String, PathBuf, PathBuf, PathBuf) {
        let stem = Self::staging_stem_for(peer_device_id, batch_id, file_id);
        let part = self.tmp_dir.join(format!("{stem}.part"));
        let meta = self.tmp_dir.join(format!("{stem}.resume"));
        let idx = self.tmp_dir.join(format!("{stem}.resume.idx"));
        (stem, part, meta, idx)
    }
}

fn dest_key(d: ReceiveDestination) -> &'static str {
    match d {
        ReceiveDestination::Default => "default",
        ReceiveDestination::AgentInbox => "agent_inbox",
    }
}

fn would_exceed_interval_limit(
    intervals: &[(u64, u64)],
    start: u64,
    end: u64,
    max_intervals: usize,
) -> bool {
    if end <= start || intervals.len() < max_intervals {
        return false;
    }
    // Allowed if `[start, end)` touches or overlaps any existing interval (so it won't add a new slot).
    !intervals.iter().any(|&(s, e)| !(e < start || s > end))
}

/// Inserts `[start, end)` into sorted, disjoint merged intervals and returns newly covered bytes.
fn record_written_interval(intervals: &mut Vec<(u64, u64)>, start: u64, end: u64) -> u64 {
    if end <= start {
        return 0;
    }
    let mut new_start = start;
    let mut new_end = end;
    let mut covered_overlap = 0u64;
    let mut insert_idx = 0usize;
    let mut remove_end = 0usize;

    let mut found_first = false;
    for (idx, &(s, e)) in intervals.iter().enumerate() {
        if e < start {
            insert_idx = idx + 1;
            continue;
        }
        if s > end {
            if !found_first {
                remove_end = idx;
                found_first = true;
            }
            break;
        }
        if !found_first {
            insert_idx = idx;
            found_first = true;
        }
        remove_end = idx + 1;
        let ov_s = s.max(start);
        let ov_e = e.min(end);
        if ov_e > ov_s {
            covered_overlap = covered_overlap.saturating_add(ov_e - ov_s);
        }
        new_start = new_start.min(s);
        new_end = new_end.max(e);
    }
    if !found_first {
        remove_end = insert_idx;
    }
    intervals.splice(insert_idx..remove_end, std::iter::once((new_start, new_end)));
    (end - start).saturating_sub(covered_overlap)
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
        if ensure_not_reparse_or_symlink(&self.root).is_err() {
            tracing::warn!(
                "skipping orphan scan: receive root is a symlink/reparse point ({})",
                self.root.display()
            );
            return Ok(0);
        }
        let active: HashSet<String> = self
            .active_stems
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        cleanup::scan_orphan_bytes_excluding(&self.tmp_dir, &active)
    }

    fn cleanup_orphans(&self, max_age_secs: u64) -> Result<CleanupReport, StorageError> {
        if ensure_not_reparse_or_symlink(&self.root).is_err() {
            tracing::warn!(
                "skipping orphan cleanup: receive root is a symlink/reparse point ({})",
                self.root.display()
            );
            return Ok(CleanupReport::default());
        }
        let active: HashSet<String> = self
            .active_stems
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        cleanup::purge_orphans_excluding(&self.tmp_dir, max_age_secs, &active)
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
        self.probe_resume_for_peer("", batch_id, file_id, destination, safe_rel_path, None)
            .await
    }

    async fn probe_resume_for_peer(
        &self,
        peer_device_id: &str,
        batch_id: &str,
        file_id: u32,
        destination: ReceiveDestination,
        safe_rel_path: &Path,
        expected_total_size: Option<u64>,
    ) -> Result<Option<ResumeState>, StorageError> {
        check_destination_isolation(destination, safe_rel_path)?;

        let (stem, part_path, meta_path, idx_path) =
            self.staging_paths_for(peer_device_id, batch_id, file_id);

        // Never inspect or delete staging files belonging to an active in-flight stream.
        if self
            .active_stems
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&stem)
        {
            return Ok(None);
        }

        let root = self.root.clone();
        let tmp_dir = self.tmp_dir.clone();
        let rel_str = safe_rel_path.to_string_lossy().to_string();
        let batch_id_owned = batch_id.to_string();

        tokio::task::spawn_blocking(move || {
            ensure_not_reparse_or_symlink(&root)?;
            ensure_not_reparse_or_symlink(&tmp_dir)?;
            let loaded = load_and_validate_resume(
                &part_path,
                &meta_path,
                &idx_path,
                &batch_id_owned,
                file_id,
                destination,
                &rel_str,
                expected_total_size,
            )?;
            let Some(loaded) = loaded else {
                return Ok(None);
            };
            if loaded.meta.chunk_lens.is_empty() {
                return Ok(None);
            }
            Ok(Some(ResumeState {
                verified_chunks: loaded.meta.verified_chunks,
                already_written_bytes: loaded.already_written_bytes,
            }))
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
    }

    async fn open_sink(
        &self,
        spec: FileOpenSpec,
        reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError> {
        self.open_sink_for_peer("", spec, reservation).await
    }

    async fn open_sink_for_peer(
        &self,
        peer_device_id: &str,
        spec: FileOpenSpec,
        reservation: SpaceReservation,
    ) -> Result<Box<dyn FileSink>, StorageError> {
        check_destination_isolation(spec.destination, &spec.safe_rel_path)?;

        let raw_root = self.root.clone();
        let raw_dest_base = self.dest_root(spec.destination);
        let tmp_dir = self.tmp_dir.clone();
        let (stem, part_path, meta_path, idx_path) =
            self.staging_paths_for(peer_device_id, &spec.batch_id, spec.file_id);
        let active_stems = self.active_stems.clone();

        // Reject duplicate concurrent opens of the same staging stem and refcount live holders.
        {
            let mut map = active_stems.lock().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(&stem) {
                return Err(StorageError::Unavailable(format!(
                    "staging file already active for stream stem {stem}"
                )));
            }
            map.insert(stem.clone(), 1);
        }
        let active_guard = ActiveStemGuard {
            active_stems,
            stem,
        };

        let safe_rel = spec.safe_rel_path.clone();
        let resume_existing = spec.resume_existing;
        let open_spec = spec.clone();

        let part_path_c = part_path.clone();
        let meta_path_c = meta_path.clone();
        let idx_path_c = idx_path.clone();
        let tmp_dir_c = tmp_dir.clone();
        let raw_root_c = raw_root.clone();
        let raw_dest_base_c = raw_dest_base.clone();

        let (file, idx_file, meta, intervals, initial_bytes, committed_frontier, part_len, canon_dest_base) =
            tokio::task::spawn_blocking(move || -> Result<_, StorageError> {
                ensure_not_reparse_or_symlink(&raw_root_c)?;
                ensure_not_reparse_or_symlink(&raw_dest_base_c)?;
                ensure_not_reparse_or_symlink(&tmp_dir_c)?;

                std::fs::create_dir_all(&raw_dest_base_c)?;
                let canon_root = std::fs::canonicalize(&raw_root_c)?;
                let canon_base = std::fs::canonicalize(&raw_dest_base_c)?;
                if canon_base != canon_root && !is_within_root(&canon_root, &canon_base) {
                    return Err(StorageError::SymlinkDetected(
                        canon_base.display().to_string(),
                    ));
                }
                ensure_no_reparse_components(&canon_base, &safe_rel)?;

                std::fs::create_dir_all(&tmp_dir_c)?;
                let canon_tmp = std::fs::canonicalize(&tmp_dir_c)?;
                if !is_within_root(&canon_root, &canon_tmp) {
                    return Err(StorageError::SymlinkDetected(
                        canon_tmp.display().to_string(),
                    ));
                }

                let meta_tmp = meta_path_c.with_extension("resume.tmp");
                ensure_not_reparse_or_symlink(&part_path_c)?;
                ensure_not_reparse_or_symlink(&meta_path_c)?;
                ensure_not_reparse_or_symlink(&idx_path_c)?;
                ensure_not_reparse_or_symlink(&meta_tmp)?;

                let fresh_rel = open_spec.safe_rel_path.to_string_lossy().to_string();
                let fresh_meta = ResumeMeta {
                    batch_id: open_spec.batch_id.clone(),
                    file_id: open_spec.file_id,
                    rel_path: fresh_rel.clone(),
                    destination: open_spec.destination,
                    total_size: open_spec.total_size,
                    verified_chunks: Vec::new(),
                    chunk_lens: BTreeMap::new(),
                    chunk_hashes: BTreeMap::new(),
                };

                let resumed = if resume_existing {
                    load_and_validate_resume(
                        &part_path_c,
                        &meta_path_c,
                        &idx_path_c,
                        &open_spec.batch_id,
                        open_spec.file_id,
                        open_spec.destination,
                        &fresh_rel,
                        open_spec.total_size,
                    )?
                } else {
                    None
                };

                let (meta, should_truncate, committed_frontier, part_len, idx_file) =
                    if let Some(loaded) = resumed {
                        // Trim any torn trailing bytes in `.resume.idx` before appending new commits.
                        let idx_f = match std::fs::symlink_metadata(&idx_path_c) {
                            Ok(m) if m.is_file() => {
                                let mut f = std::fs::OpenOptions::new()
                                    .read(true)
                                    .write(true)
                                    .open(&idx_path_c)?;
                                if m.len() != loaded.valid_idx_len {
                                    f.set_len(loaded.valid_idx_len)?;
                                }
                                f.seek(SeekFrom::End(0))?;
                                Some(f)
                            }
                            Ok(_) => {
                                return Err(StorageError::SymlinkDetected(
                                    idx_path_c.display().to_string(),
                                ))
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                            Err(e) => return Err(StorageError::Io(e)),
                        };
                        (
                            loaded.meta,
                            false,
                            loaded.committed_frontier,
                            loaded.part_len,
                            idx_f,
                        )
                    } else {
                        remove_staging_files_if_safe(&part_path_c, &meta_path_c, &idx_path_c);
                        write_resume_header(&meta_path_c, &fresh_meta)?;
                        (fresh_meta, true, 0u64, 0u64, None)
                    };

                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(should_truncate)
                    .open(&part_path_c)?;

                let mut intervals = Vec::new();
                let mut initial_bytes = 0u64;
                for (&idx, &len) in &meta.chunk_lens {
                    let s = (idx as u64).saturating_mul(CHUNK_SIZE as u64);
                    let e = s.saturating_add(len as u64);
                    initial_bytes =
                        initial_bytes.saturating_add(record_written_interval(&mut intervals, s, e));
                }
                Ok((
                    file,
                    idx_file,
                    meta,
                    intervals,
                    initial_bytes,
                    committed_frontier,
                    part_len,
                    canon_base,
                ))
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))??;

        Ok(Box::new(LocalFsFileSink {
            raw_root,
            raw_dest_base,
            dest_base: canon_dest_base,
            tmp_dir,
            safe_rel_path: spec.safe_rel_path,
            destination: spec.destination,
            expected_total_size: spec.total_size,
            part_path,
            meta_path,
            idx_path,
            file: Some(file),
            idx_file,
            meta,
            written_intervals: intervals,
            bytes_written: initial_bytes,
            committed_frontier,
            part_len,
            reservation,
            active_guard: Some(active_guard),
            dedup_index: self.dedup_index.clone(),
            rename_lock: self.rename_lock.clone(),
            pending_idx_records: Vec::new(),
            bytes_since_sync: 0,
            idx_sync_dirty: false,
            chunk_mem_hashes: HashMap::new(),
        }))
    }
}

struct LocalFsFileSink {
    raw_root: PathBuf,
    raw_dest_base: PathBuf,
    dest_base: PathBuf,
    tmp_dir: PathBuf,
    safe_rel_path: PathBuf,
    destination: ReceiveDestination,
    expected_total_size: Option<u64>,
    part_path: PathBuf,
    meta_path: PathBuf,
    idx_path: PathBuf,
    file: Option<std::fs::File>,
    idx_file: Option<std::fs::File>,
    meta: ResumeMeta,
    written_intervals: Vec<(u64, u64)>,
    bytes_written: u64,
    committed_frontier: u64,
    part_len: u64,
    reservation: SpaceReservation,
    active_guard: Option<ActiveStemGuard>,
    dedup_index: Arc<Mutex<HashSet<(String, [u8; 32])>>>,
    rename_lock: Arc<Mutex<()>>,
    pending_idx_records: Vec<(u32, u32, [u8; 32])>,
    bytes_since_sync: u64,
    /// Index bytes were appended but `idxf.sync_data()` has not yet succeeded.
    idx_sync_dirty: bool,
    chunk_mem_hashes: HashMap<u32, ChunkMemHash>,
}

#[async_trait]
impl FileSink for LocalFsFileSink {
    async fn write_slice(
        &mut self,
        chunk_idx: u32,
        slice_offset: u32,
        data: &[u8],
    ) -> Result<(), StorageError> {
        let within_chunk = (slice_offset as u64)
            .checked_add(data.len() as u64)
            .ok_or_else(|| StorageError::PathRejected("slice offset overflow".to_string()))?;
        if within_chunk > CHUNK_SIZE as u64 {
            return Err(StorageError::PathRejected(format!(
                "slice [{slice_offset}..{within_chunk}) exceeds CHUNK_SIZE {CHUNK_SIZE}"
            )));
        }
        if bitmap_get(&self.meta.verified_chunks, chunk_idx) {
            return Err(StorageError::PathRejected(format!(
                "chunk {chunk_idx} is already committed and immutable"
            )));
        }

        let abs_offset = (chunk_idx as u64)
            .checked_mul(CHUNK_SIZE as u64)
            .and_then(|o| o.checked_add(slice_offset as u64))
            .ok_or_else(|| StorageError::PathRejected("slice offset overflow".to_string()))?;
        let end_offset = abs_offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| StorageError::PathRejected("slice end overflow".to_string()))?;
        if end_offset > MAX_SAFE_FILE_SIZE_BYTES {
            return Err(StorageError::PathRejected(
                "slice exceeds maximum safe file size".to_string(),
            ));
        }
        if let Some(expected) = self.expected_total_size {
            if end_offset > expected {
                return Err(StorageError::SizeMismatch {
                    expected,
                    actual: end_offset,
                });
            }
        }
        if abs_offset > self.committed_frontier.saturating_add(MAX_INFLIGHT_CHUNK_WINDOW) {
            return Err(StorageError::PathRejected(
                "slice offset jump exceeds in-flight chunk window".to_string(),
            ));
        }
        if would_exceed_interval_limit(
            &self.written_intervals,
            abs_offset,
            end_offset,
            MAX_WRITTEN_INTERVALS,
        ) {
            return Err(StorageError::PathRejected(
                "too many fragmented write intervals in active chunk".to_string(),
            ));
        }

        let mut file = self
            .file
            .take()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("sink file handle closed")))?;
        let payload = data.to_vec();
        let (file_back, res) = tokio::task::spawn_blocking(move || {
            let r = (|| -> Result<(), StorageError> {
                file.seek(SeekFrom::Start(abs_offset))?;
                file.write_all(&payload)?;
                Ok(())
            })();
            (file, r)
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        self.file = Some(file_back);
        res?;

        let newly_written =
            record_written_interval(&mut self.written_intervals, abs_offset, end_offset);
        self.bytes_written = self.bytes_written.saturating_add(newly_written);
        // Release reservation against physical `.part` extension (handles sparse gaps conservatively).
        let extended = end_offset.saturating_sub(self.part_len);
        self.part_len = self.part_len.max(end_offset);
        self.reservation.mark_written(extended);

        // Track a sequential in-memory BLAKE3 for this chunk so commit_chunk can skip disk readback.
        // Never cache committed chunks, and bound the map to 2x the receiver chunk window.
        if !bitmap_get(&self.meta.verified_chunks, chunk_idx) {
            let track = self.chunk_mem_hashes.contains_key(&chunk_idx)
                || self.chunk_mem_hashes.len() < MAX_CHUNK_MEM_HASH_ENTRIES;
            if track {
                use std::collections::hash_map::Entry;
                match self.chunk_mem_hashes.entry(chunk_idx) {
                    Entry::Vacant(v) => {
                        if slice_offset == 0 {
                            let mut hasher = StreamHasher::new();
                            hasher.update(data);
                            v.insert(ChunkMemHash::Sequential {
                                hasher,
                                next_offset: data.len() as u32,
                            });
                        } else {
                            v.insert(ChunkMemHash::Fallback);
                        }
                    }
                    Entry::Occupied(mut o) => {
                        let state = o.get_mut();
                        if let ChunkMemHash::Sequential {
                            hasher,
                            next_offset,
                        } = state
                        {
                            if slice_offset == *next_offset
                                && (slice_offset as usize).saturating_add(data.len())
                                    <= CHUNK_SIZE
                            {
                                hasher.update(data);
                                *next_offset = next_offset.saturating_add(data.len() as u32);
                            } else {
                                *state = ChunkMemHash::Fallback;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn commit_chunk(
        &mut self,
        chunk_idx: u32,
        chunk_len: u32,
        expected_digest: &[u8; 32],
    ) -> Result<(), StorageError> {
        if (chunk_len as usize) > CHUNK_SIZE {
            return Err(StorageError::PathRejected(format!(
                "chunk_len {chunk_len} exceeds CHUNK_SIZE {CHUNK_SIZE}"
            )));
        }
        let abs_offset = (chunk_idx as u64)
            .checked_mul(CHUNK_SIZE as u64)
            .ok_or_else(|| StorageError::PathRejected("chunk offset overflow".to_string()))?;
        let end_offset = abs_offset
            .checked_add(chunk_len as u64)
            .ok_or_else(|| StorageError::PathRejected("chunk end overflow".to_string()))?;
        if end_offset > MAX_SAFE_FILE_SIZE_BYTES {
            return Err(StorageError::PathRejected(
                "chunk exceeds maximum safe file size".to_string(),
            ));
        }
        if let Some(expected) = self.expected_total_size {
            if end_offset > expected {
                return Err(StorageError::SizeMismatch {
                    expected,
                    actual: end_offset,
                });
            }
        }

        // Idempotent handling for repeated commit of an already-committed chunk.
        if bitmap_get(&self.meta.verified_chunks, chunk_idx) {
            if self.meta.chunk_lens.get(&chunk_idx) != Some(&chunk_len) {
                return Err(StorageError::PathRejected(format!(
                    "chunk {chunk_idx} already committed with different length"
                )));
            }
            if self.meta.chunk_hashes.get(&chunk_idx) != Some(expected_digest) {
                return Err(StorageError::ChunkHashMismatch(chunk_idx));
            }
            return Ok(());
        }

        if abs_offset > self.committed_frontier.saturating_add(MAX_INFLIGHT_CHUNK_WINDOW) {
            return Err(StorageError::PathRejected(
                "chunk offset jump exceeds in-flight chunk window".to_string(),
            ));
        }

        // Prefer the sequential in-memory hash; fall back to disk readback on out-of-order slices.
        let mem_hash = match self.chunk_mem_hashes.remove(&chunk_idx) {
            Some(ChunkMemHash::Sequential {
                hasher,
                next_offset,
            }) if next_offset == chunk_len => Some(hasher.finalize()),
            _ if chunk_len == 0 => Some(StreamHasher::new().finalize()),
            _ => None,
        };

        let mut file = self
            .file
            .take()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("sink file handle closed")))?;
        let mut idx_file = self.idx_file.take();
        let idx_path = self.idx_path.clone();
        let expected_hash = *expected_digest;
        let mut pending = std::mem::take(&mut self.pending_idx_records);
        let mut bytes_since_sync = self.bytes_since_sync;
        let mut idx_sync_dirty = self.idx_sync_dirty;

        let (file_back, idx_back, pending_back, bytes_back, idx_dirty_back, res) =
            tokio::task::spawn_blocking(move || {
                let r = (|| -> Result<[u8; 32], StorageError> {
                    let actual = match mem_hash {
                        Some(hash) => {
                            if hash != expected_hash {
                                return Err(StorageError::ChunkHashMismatch(chunk_idx));
                            }
                            hash
                        }
                        None => {
                            file.flush()?;
                            file.seek(SeekFrom::Start(abs_offset))?;
                            let mut buf = vec![0u8; chunk_len as usize];
                            file.read_exact(&mut buf)?;
                            let mut hasher = StreamHasher::new();
                            hasher.update(&buf);
                            let actual = hasher.finalize();
                            if actual != expected_hash {
                                return Err(StorageError::ChunkHashMismatch(chunk_idx));
                            }
                            actual
                        }
                    };

                    pending.push((chunk_idx, chunk_len, actual));
                    bytes_since_sync =
                        bytes_since_sync.saturating_add(chunk_len as u64);
                    if bytes_since_sync >= SYNC_BATCH_BYTES
                        || pending.len() >= MAX_PENDING_IDX_RECORDS
                    {
                        sync_pending_idx(
                            &mut file,
                            &mut idx_file,
                            &idx_path,
                            &mut pending,
                            &mut bytes_since_sync,
                            &mut idx_sync_dirty,
                        )?;
                    }
                    Ok(actual)
                })();
                (
                    file,
                    idx_file,
                    pending,
                    bytes_since_sync,
                    idx_sync_dirty,
                    r,
                )
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        self.file = Some(file_back);
        self.idx_file = idx_back;
        self.pending_idx_records = pending_back;
        self.bytes_since_sync = bytes_back;
        self.idx_sync_dirty = idx_dirty_back;
        let actual = res?;

        if !bitmap_get(&self.meta.verified_chunks, chunk_idx) {
            bitmap_set(&mut self.meta.verified_chunks, chunk_idx);
        }
        self.meta.chunk_lens.insert(chunk_idx, chunk_len);
        self.meta.chunk_hashes.insert(chunk_idx, actual);
        if end_offset > abs_offset {
            record_written_interval(&mut self.written_intervals, abs_offset, end_offset);
        }
        self.committed_frontier = self.committed_frontier.max(end_offset);
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    fn own_reserved_bytes(&self) -> u64 {
        self.reservation.reserved_bytes()
    }

    async fn finalize(
        mut self: Box<Self>,
        final_total_size: u64,
        expected_file_digest: &[u8; 32],
    ) -> Result<FinalizedFile, StorageError> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| StorageError::Io(std::io::Error::other("sink file handle closed")))?;
        let mut idx_file = self.idx_file.take();
        let mut pending_idx = std::mem::take(&mut self.pending_idx_records);
        let mut bytes_since_sync = self.bytes_since_sync;
        let mut idx_sync_dirty = self.idx_sync_dirty;
        let part_path = self.part_path.clone();
        let meta_path = self.meta_path.clone();
        let idx_path = self.idx_path.clone();
        let raw_root = self.raw_root.clone();
        let raw_dest_base = self.raw_dest_base.clone();
        let dest_base = self.dest_base.clone();
        let tmp_dir = self.tmp_dir.clone();
        let safe_rel_path = self.safe_rel_path.clone();
        let expected_hash = *expected_file_digest;
        let rename_lock = self.rename_lock.clone();
        let dedup_index = self.dedup_index.clone();
        let dest_k = dest_key(self.destination).to_string();
        let expected_total_size = self.expected_total_size;
        let active_guard = self.active_guard.take();

        let result = tokio::task::spawn_blocking(move || -> Result<FinalizedFile, StorageError> {
            // Flush buffered index records (data sync before index append) before verifying.
            sync_pending_idx(
                &mut file,
                &mut idx_file,
                &idx_path,
                &mut pending_idx,
                &mut bytes_since_sync,
                &mut idx_sync_dirty,
            )?;
            drop(idx_file);
            file.flush()?;
            if let Some(expected) = expected_total_size {
                if expected != final_total_size {
                    drop(file);
                    remove_staging_files_if_safe(&part_path, &meta_path, &idx_path);
                    return Err(StorageError::SizeMismatch {
                        expected,
                        actual: final_total_size,
                    });
                }
            }
            let actual_size = file.metadata()?.len();
            if actual_size != final_total_size {
                drop(file);
                remove_staging_files_if_safe(&part_path, &meta_path, &idx_path);
                return Err(StorageError::SizeMismatch {
                    expected: final_total_size,
                    actual: actual_size,
                });
            }

            // Verify whole-file BLAKE3 before atomic promotion.
            file.seek(SeekFrom::Start(0))?;
            let mut hasher = StreamHasher::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let actual_digest = hasher.finalize();
            if actual_digest != expected_hash {
                drop(file);
                remove_staging_files_if_safe(&part_path, &meta_path, &idx_path);
                return Err(StorageError::FileHashMismatch);
            }

            // Ensure verified bytes are durable on stable storage before atomic promotion.
            file.sync_data()?;
            // Close file handle before move (required on Windows).
            drop(file);

            // Re-validate root, staging dir, staging files, and destination dir right before promotion.
            ensure_not_reparse_or_symlink(&raw_root)?;
            ensure_not_reparse_or_symlink(&raw_dest_base)?;
            ensure_not_reparse_or_symlink(&tmp_dir)?;
            ensure_not_reparse_or_symlink(&part_path)?;
            ensure_not_reparse_or_symlink(&meta_path)?;
            ensure_not_reparse_or_symlink(&idx_path)?;

            let canon_root = std::fs::canonicalize(&raw_root)?;
            let canon_base = std::fs::canonicalize(&dest_base)?;
            let canon_raw_base = std::fs::canonicalize(&raw_dest_base)?;
            if canon_raw_base != canon_base
                || (canon_base != canon_root && !is_within_root(&canon_root, &canon_base))
            {
                return Err(StorageError::SymlinkDetected(
                    raw_dest_base.display().to_string(),
                ));
            }
            let canon_tmp = std::fs::canonicalize(&tmp_dir)?;
            if !is_within_root(&canon_root, &canon_tmp) {
                return Err(StorageError::SymlinkDetected(
                    tmp_dir.display().to_string(),
                ));
            }
            let canon_part = std::fs::canonicalize(&part_path)?;
            if !is_within_root(&canon_tmp, &canon_part) {
                return Err(StorageError::SymlinkDetected(
                    part_path.display().to_string(),
                ));
            }

            // Walk and create parent segments on the canonicalized `\\?\` base path,
            // rejecting any symlink/junction/reparse point BEFORE creating nested directories.
            let parent_rel = safe_rel_path.parent().unwrap_or_else(|| Path::new(""));
            let file_name = safe_rel_path
                .file_name()
                .ok_or_else(|| StorageError::PathRejected("missing filename".to_string()))?;

            let mut cur = canon_base.clone();
            for comp in parent_rel.components() {
                let Component::Normal(seg) = comp else {
                    return Err(StorageError::PathRejected(
                        safe_rel_path.display().to_string(),
                    ));
                };
                cur.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if is_reparse_or_symlink(&meta) {
                        return Err(StorageError::SymlinkDetected(cur.display().to_string()));
                    }
                } else {
                    match std::fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            let meta = std::fs::symlink_metadata(&cur)?;
                            if is_reparse_or_symlink(&meta) {
                                return Err(StorageError::SymlinkDetected(cur.display().to_string()));
                            }
                            if !meta.is_dir() {
                                return Err(StorageError::PathRejected(cur.display().to_string()));
                            }
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                let canon_cur = std::fs::canonicalize(&cur)?;
                if !is_within_root(&canon_base, &canon_cur) {
                    return Err(StorageError::SymlinkDetected(
                        canon_cur.display().to_string(),
                    ));
                }
                cur = canon_cur;
            }

            let target_path = cur.join(file_name);
            if !is_within_root(&canon_base, &target_path) {
                return Err(StorageError::SymlinkDetected(
                    target_path.display().to_string(),
                ));
            }

            // Atomically place into a unique non-existing path without ever overwriting files or dangling symlinks.
            let final_path = {
                let _guard = rename_lock.lock().unwrap();
                move_non_replacing_unique(&part_path, &target_path)?
            };
            remove_staging_files_if_safe(&part_path, &meta_path, &idx_path);

            dedup_index.lock().unwrap().insert((dest_k, actual_digest));

            let final_name = final_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();

            Ok(FinalizedFile {
                final_path,
                final_name,
                bytes_received: final_total_size,
                file_digest: actual_digest,
            })
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;

        drop(active_guard);
        self.reservation.release();
        result
    }

    async fn abort(mut self: Box<Self>, keep_for_resume: bool) -> Result<(), StorageError> {
        let file = self.file.take();
        let mut idx_file = self.idx_file.take();
        let mut pending_idx = std::mem::take(&mut self.pending_idx_records);
        let mut bytes_since_sync = self.bytes_since_sync;
        let mut idx_sync_dirty = self.idx_sync_dirty;
        let part_path = self.part_path.clone();
        let meta_path = self.meta_path.clone();
        let idx_path = self.idx_path.clone();
        let active_guard = self.active_guard.take();
        let sync_res = tokio::task::spawn_blocking(move || -> Result<(), StorageError> {
            if keep_for_resume {
                let mut f = file.ok_or_else(|| {
                    StorageError::Io(std::io::Error::other("sink file handle closed"))
                })?;
                sync_pending_idx(
                    &mut f,
                    &mut idx_file,
                    &idx_path,
                    &mut pending_idx,
                    &mut bytes_since_sync,
                    &mut idx_sync_dirty,
                )?;
                f.flush()?;
                drop(idx_file);
                Ok(())
            } else {
                drop(idx_file);
                if let Some(mut f) = file {
                    let _ = f.flush();
                    drop(f);
                }
                remove_staging_files_if_safe(&part_path, &meta_path, &idx_path);
                Ok(())
            }
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?;
        // Always release the staging guard + reservation, even when resume flushing failed.
        drop(active_guard);
        self.reservation.release();
        sync_res
    }

}

/// Checks every existing path component beneath `base` to reject symlinks, junctions, and reparse points.
fn ensure_no_reparse_components(base: &Path, rel: &Path) -> Result<(), StorageError> {
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        ensure_not_reparse_or_symlink(&cur)?;
    }
    Ok(())
}

fn build_collision_name(stem: &str, suffix: &str, ext: &str) -> String {
    let reserved = suffix.encode_utf16().count() + ext.encode_utf16().count();
    let max_stem = NTFS_MAX_SEGMENT_UTF16.saturating_sub(reserved);
    let kept_stem = truncate_utf16(stem, max_stem);
    format!("{kept_stem}{suffix}{ext}")
}

/// Atomically moves `src` to `dst` WITHOUT replacing an existing file or dangling symlink.
#[cfg(windows)]
fn move_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let src_w: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_w: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // dwFlags = 0: NEVER pass MOVEFILE_REPLACE_EXISTING.
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(any(target_os = "android", target_os = "linux"))]
fn move_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const AT_FDCWD: i32 = -100;
    const RENAME_NOREPLACE: u32 = 1;
    const EEXIST: i32 = 17;
    const ENOSYS: i32 = 38;
    const EINVAL: i32 = 22;

    #[cfg(target_arch = "aarch64")]
    const SYS_RENAMEAT2: isize = 276;
    #[cfg(target_arch = "x86_64")]
    const SYS_RENAMEAT2: isize = 316;
    #[cfg(target_arch = "arm")]
    const SYS_RENAMEAT2: isize = 382;
    #[cfg(target_arch = "x86")]
    const SYS_RENAMEAT2: isize = 353;

    extern "C" {
        fn syscall(num: isize, ...) -> isize;
    }

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in src path"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in dst path"))?;

    // Android SELinux forbids `link(2)` (`hard_link`) on `app_data_file` (EACCES / os error 13).
    // Use `renameat2(..., RENAME_NOREPLACE)` directly via `syscall` (API 26+ safe; atomic, no replace).
    let rc = unsafe {
        syscall(
            SYS_RENAMEAT2,
            AT_FDCWD,
            src_c.as_ptr(),
            AT_FDCWD,
            dst_c.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(EEXIST) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            err,
        )),
        Some(ENOSYS | EINVAL) => {
            // Fallback for older kernels/filesystems lacking RENAME_NOREPLACE (caller holds rename_lock
            // and verified dst does not exist via symlink_metadata).
            std::fs::rename(src, dst)
        }
        _ => Err(err),
    }
}

#[cfg(all(not(windows), not(any(target_os = "android", target_os = "linux"))))]
fn move_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::hard_link(src, dst)?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

fn is_already_exists_error(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AlreadyExists || matches!(e.raw_os_error(), Some(80 | 183))
}

fn try_place_candidate(part_path: &Path, candidate: &Path) -> Result<bool, StorageError> {
    match std::fs::symlink_metadata(candidate) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                return Err(StorageError::SymlinkDetected(
                    candidate.display().to_string(),
                ));
            }
            return Ok(false);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(StorageError::Io(e)),
    }

    match move_no_replace(part_path, candidate) {
        Ok(()) => Ok(true),
        Err(e) if is_already_exists_error(&e) => {
            // Re-check in case a symlink/reparse point appeared concurrently.
            if let Ok(meta) = std::fs::symlink_metadata(candidate) {
                if is_reparse_or_symlink(&meta) {
                    return Err(StorageError::SymlinkDetected(
                        candidate.display().to_string(),
                    ));
                }
            }
            Ok(false)
        }
        Err(e) => Err(StorageError::Io(e)),
    }
}

fn move_non_replacing_unique(part_path: &Path, target_path: &Path) -> Result<PathBuf, StorageError> {
    if try_place_candidate(part_path, target_path)? {
        return Ok(target_path.to_path_buf());
    }

    let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = target_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = target_path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();

    for idx in 1..10_000u32 {
        let candidate = parent.join(build_collision_name(&stem, &format!(" ({idx})"), &ext));
        if try_place_candidate(part_path, &candidate)? {
            return Ok(candidate);
        }
    }
    let fallback = parent.join(build_collision_name(
        &stem,
        &format!("-{}", uuid::Uuid::new_v4()),
        &ext,
    ));
    if try_place_candidate(part_path, &fallback)? {
        return Ok(fallback);
    }
    Err(StorageError::Unavailable(format!(
        "failed to allocate unique filename for {}",
        target_path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_stem_is_collision_free_and_bounded() {
        let a = LocalFsReceiveStorage::staging_stem_for("peer-1", "批次一", 1);
        let b = LocalFsReceiveStorage::staging_stem_for("peer-1", "批次二", 1);
        let c = LocalFsReceiveStorage::staging_stem_for("peer-2", "批次一", 1);
        let long = LocalFsReceiveStorage::staging_stem_for("peer-1", &"x".repeat(500), 42);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert!(long.len() <= 30);
    }

    #[test]
    fn interval_accounting_ignores_duplicate_writes() {
        let mut iv = Vec::new();
        assert_eq!(record_written_interval(&mut iv, 0, 100), 100);
        // Exact duplicate write contributes 0 new bytes.
        assert_eq!(record_written_interval(&mut iv, 0, 100), 0);
        // Partial overlap contributes only non-overlapping delta.
        assert_eq!(record_written_interval(&mut iv, 50, 150), 50);
        // Gap write then bridge.
        assert_eq!(record_written_interval(&mut iv, 200, 300), 100);
        assert_eq!(record_written_interval(&mut iv, 120, 220), 50);
        assert_eq!(iv, vec![(0, 300)]);
    }

    #[tokio::test]
    async fn duplicate_active_stem_rejected_and_refcount_preserves_protection() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalFsReceiveStorage::new(dir.path().to_path_buf()).unwrap();
        let ledger = crate::storage::VolumeSpaceLedger::new();
        let info = crate::storage::VolumeSpaceInfo {
            volume_key: "T:\\".into(),
            total_bytes: 10 * crate::storage::GIB,
            available_bytes: 10 * crate::storage::GIB,
            is_system_volume: false,
        };
        let r1 = ledger
            .reserve(
                &info,
                &crate::storage::SpaceRequest {
                    total_size: Some(64),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let r2 = ledger
            .reserve(
                &info,
                &crate::storage::SpaceRequest {
                    total_size: Some(64),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();

        let spec = FileOpenSpec {
            batch_id: "dup".into(),
            file_id: 1,
            safe_rel_path: PathBuf::from("a.bin"),
            total_size: Some(64),
            destination: ReceiveDestination::Default,
            dedup_hash: None,
            resume_existing: false,
        };
        let sink1 = storage
            .open_sink_for_peer("peer-a", spec.clone(), r1)
            .await
            .unwrap();
        // Second concurrent open for same (peer, batch, file_id) must be rejected.
        assert!(storage
            .open_sink_for_peer("peer-a", spec, r2)
            .await
            .is_err());

        // Refcount simulation: holding an extra guard keeps stem protected even after sink1 drops.
        let stem = LocalFsReceiveStorage::staging_stem_for("peer-a", "dup", 1);
        *storage.active_stems.lock().unwrap().get_mut(&stem).unwrap() += 1;
        let extra = ActiveStemGuard {
            active_stems: storage.active_stems.clone(),
            stem: stem.clone(),
        };
        sink1.abort(true).await.unwrap();
        assert!(storage.active_stems.lock().unwrap().contains_key(&stem));
        drop(extra);
        assert!(!storage.active_stems.lock().unwrap().contains_key(&stem));
    }

    #[tokio::test]
    async fn unknown_size_sparse_offset_jump_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalFsReceiveStorage::new(dir.path().to_path_buf()).unwrap();
        let ledger = crate::storage::VolumeSpaceLedger::new();
        let info = crate::storage::VolumeSpaceInfo {
            volume_key: "T:\\".into(),
            total_bytes: 10 * crate::storage::GIB,
            available_bytes: 10 * crate::storage::GIB,
            is_system_volume: false,
        };
        let r = ledger
            .reserve(
                &info,
                &crate::storage::SpaceRequest {
                    total_size: None,
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let mut sink = storage
            .open_sink_for_peer(
                "peer-u",
                FileOpenSpec {
                    batch_id: "unk".into(),
                    file_id: 1,
                    safe_rel_path: PathBuf::from("sparse.bin"),
                    total_size: None,
                    destination: ReceiveDestination::Default,
                    dedup_hash: None,
                    resume_existing: false,
                },
                r,
            )
            .await
            .unwrap();
        // Attempting to seek straight to 100 GiB on an UNKNOWN_SIZE stream must fail.
        let err = sink.write_slice(100_000, 0, b"X").await.unwrap_err();
        assert!(matches!(err, StorageError::PathRejected(_)));
        sink.abort(false).await.unwrap();
    }

    #[tokio::test]
    async fn batched_sync_writes_idx_at_threshold_and_abort_and_falls_back_on_reorder() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalFsReceiveStorage::new(dir.path().to_path_buf()).unwrap();
        let ledger = crate::storage::VolumeSpaceLedger::new();
        let info = crate::storage::VolumeSpaceInfo {
            volume_key: "T:////".into(),
            total_bytes: 10 * crate::storage::GIB,
            available_bytes: 10 * crate::storage::GIB,
            is_system_volume: false,
        };
        let total = 9 * CHUNK_SIZE as u64;
        let r = ledger
            .reserve(
                &info,
                &crate::storage::SpaceRequest {
                    total_size: Some(total),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let spec = FileOpenSpec {
            batch_id: "batch-sync".into(),
            file_id: 9,
            safe_rel_path: PathBuf::from("sync.bin"),
            total_size: Some(total),
            destination: ReceiveDestination::Default,
            dedup_hash: None,
            resume_existing: false,
        };
        let mut sink = storage
            .open_sink_for_peer("peer-sync", spec, r)
            .await
            .unwrap();
        let stem = LocalFsReceiveStorage::staging_stem_for("peer-sync", "batch-sync", 9);
        let idx_path = dir.path().join(".portallan-tmp").join(format!("{stem}.resume.idx"));
        let full = vec![0xABu8; CHUNK_SIZE];
        let full_hash = blake3_digest(&full);

        // 7 commits (7 MiB) stay buffered: no per-chunk sync_data / idx writes yet.
        for c in 0..7u32 {
            sink.write_slice(c, 0, &full).await.unwrap();
            sink.commit_chunk(c, CHUNK_SIZE as u32, &full_hash).await.unwrap();
        }
        assert!(
            !idx_path.exists(),
            "idx must stay buffered below the 8 MiB batch threshold"
        );

        // Out-of-order slices fall back to disk readback but still verify correctly.
        let mut reordered = vec![0u8; CHUNK_SIZE];
        for (i, b) in reordered.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        for (off, data) in [
            (portallan_proto::SLICE_SIZE as u32, &reordered[portallan_proto::SLICE_SIZE..]),
            (0u32, &reordered[..portallan_proto::SLICE_SIZE]),
        ] {
            sink.write_slice(7, off, data).await.unwrap();
        }
        sink.commit_chunk(7, CHUNK_SIZE as u32, &blake3_digest(&reordered))
            .await
            .unwrap();
        // 8th commit hits SYNC_BATCH_BYTES and flushes all 8 index records.
        sink.write_slice(8, 0, &full).await.unwrap();
        sink.commit_chunk(8, CHUNK_SIZE as u32, &full_hash).await.unwrap();
        assert_eq!(std::fs::metadata(&idx_path).unwrap().len(), 8 * RESUME_IDX_RECORD_LEN as u64);

        // abort(keep_for_resume=true) flushes pending index records for a partially synced file.
        let r2 = ledger
            .reserve(
                &info,
                &crate::storage::SpaceRequest {
                    total_size: Some(CHUNK_SIZE as u64),
                    already_written_bytes: 0,
                    is_duplicate_skip: false,
                },
                0,
            )
            .unwrap();
        let spec2 = FileOpenSpec {
            batch_id: "batch-abort".into(),
            file_id: 10,
            safe_rel_path: PathBuf::from("partial.bin"),
            total_size: Some(CHUNK_SIZE as u64),
            destination: ReceiveDestination::Default,
            dedup_hash: None,
            resume_existing: false,
        };
        let mut sink2 = storage
            .open_sink_for_peer("peer-sync", spec2, r2)
            .await
            .unwrap();
        sink2.write_slice(0, 0, &full).await.unwrap();
        sink2.commit_chunk(0, CHUNK_SIZE as u32, &full_hash).await.unwrap();
        let stem2 = LocalFsReceiveStorage::staging_stem_for("peer-sync", "batch-abort", 10);
        let idx2 = dir.path().join(".portallan-tmp").join(format!("{stem2}.resume.idx"));
        assert!(!idx2.exists());
        sink2.abort(true).await.unwrap();
        assert_eq!(std::fs::metadata(&idx2).unwrap().len(), RESUME_IDX_RECORD_LEN as u64);
        sink.abort(false).await.unwrap();
    }

    #[test]
    fn sync_pending_idx_failure_keeps_pending_and_retry_has_no_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let part_path = dir.path().join("x.part");
        let idx_path = dir.path().join("x.resume.idx");
        std::fs::write(&part_path, [0u8; 4096]).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part_path)
            .unwrap();
        let mut idx_file = None;
        let mut pending = vec![
            (0u32, 16u32, [3u8; 32]),
            (1u32, 8u32, [4u8; 32]),
        ];
        let mut bytes_since_sync = 24u64;
        let mut idx_sync_dirty = false;

        // Force the initial idx open to fail (path is a directory): pending/bytes must stay intact.
        std::fs::create_dir(&idx_path).unwrap();
        assert!(sync_pending_idx(
            &mut file,
            &mut idx_file,
            &idx_path,
            &mut pending,
            &mut bytes_since_sync,
            &mut idx_sync_dirty,
        )
        .is_err());
        assert_eq!(pending.len(), 2);
        assert_eq!(bytes_since_sync, 24);
        assert!(!idx_sync_dirty);
        std::fs::remove_dir(&idx_path).unwrap();

        // Retry succeeds and writes each record exactly once (no duplicate append).
        sync_pending_idx(
            &mut file,
            &mut idx_file,
            &idx_path,
            &mut pending,
            &mut bytes_since_sync,
            &mut idx_sync_dirty,
        )
        .unwrap();
        assert!(pending.is_empty());
        assert_eq!(bytes_since_sync, 0);
        assert!(!idx_sync_dirty);
        assert_eq!(
            std::fs::metadata(&idx_path).unwrap().len(),
            2 * RESUME_IDX_RECORD_LEN as u64
        );
    }
}
