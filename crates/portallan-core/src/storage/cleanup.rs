use super::paths::is_reparse_or_symlink;
use super::{CleanupReport, StorageError};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

fn staging_stem_from_filename(name: &str) -> Option<&str> {
    name.strip_suffix(".resume.tmp")
        .or_else(|| name.strip_suffix(".resume.idx"))
        .or_else(|| name.strip_suffix(".part"))
        .or_else(|| name.strip_suffix(".resume"))
}

fn is_safe_tmp_dir(tmp_dir: &Path) -> Result<bool, StorageError> {
    match std::fs::symlink_metadata(tmp_dir) {
        Ok(meta) => {
            if is_reparse_or_symlink(&meta) {
                tracing::warn!(
                    "skipping orphan cleanup: staging directory is a symlink/reparse point ({})",
                    tmp_dir.display()
                );
                return Ok(false);
            }
            Ok(meta.is_dir())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(e)),
    }
}

/// Counts total bytes occupied by orphan `.part` / `.resume` / `.resume.idx` / `.resume.tmp` staging files.
pub fn scan_orphan_bytes(tmp_dir: &Path) -> Result<u64, StorageError> {
    scan_orphan_bytes_excluding(tmp_dir, &HashSet::new())
}

/// Counts orphan staging bytes excluding stems belonging to currently active in-flight streams.
pub fn scan_orphan_bytes_excluding(
    tmp_dir: &Path,
    active_stems: &HashSet<String>,
) -> Result<u64, StorageError> {
    if !is_safe_tmp_dir(tmp_dir)? {
        return Ok(0);
    }
    let mut total = 0u64;
    for entry in std::fs::read_dir(tmp_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = staging_stem_from_filename(&name) else {
            continue;
        };
        if active_stems.contains(stem) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            if !is_reparse_or_symlink(&meta) && meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// Removes `.part` / `.resume` / `.resume.idx` / `.resume.tmp` staging files older than `max_age_secs`
/// (pass `0` to purge all inactive).
pub fn purge_orphans(tmp_dir: &Path, max_age_secs: u64) -> Result<CleanupReport, StorageError> {
    purge_orphans_excluding(tmp_dir, max_age_secs, &HashSet::new())
}

/// Removes inactive orphan staging files while preserving all stems in `active_stems`.
pub fn purge_orphans_excluding(
    tmp_dir: &Path,
    max_age_secs: u64,
    active_stems: &HashSet<String>,
) -> Result<CleanupReport, StorageError> {
    if !is_safe_tmp_dir(tmp_dir)? {
        return Ok(CleanupReport::default());
    }
    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_secs);
    let mut report = CleanupReport::default();

    for entry in std::fs::read_dir(tmp_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = staging_stem_from_filename(&name) else {
            continue;
        };
        if active_stems.contains(stem) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if is_reparse_or_symlink(&meta) || !meta.is_file() {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .unwrap_or(Duration::ZERO);
        if max_age_secs == 0 || age >= max_age {
            let len = meta.len();
            if std::fs::remove_file(entry.path()).is_ok() {
                report.removed_files += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(len);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_excludes_active_stems_and_sweeps_resume_tmp_and_idx() {
        let dir = tempfile::tempdir().unwrap();
        let active_part = dir.path().join("abc-1.part");
        let active_resume = dir.path().join("abc-1.resume");
        let active_idx = dir.path().join("abc-1.resume.idx");
        let stale_part = dir.path().join("old-2.part");
        let stale_tmp = dir.path().join("old-2.resume.tmp");
        let stale_idx = dir.path().join("old-2.resume.idx");
        std::fs::write(&active_part, b"12345").unwrap();
        std::fs::write(&active_resume, b"{}").unwrap();
        std::fs::write(&active_idx, b"idx!").unwrap();
        std::fs::write(&stale_part, b"1234567").unwrap();
        std::fs::write(&stale_tmp, b"tmp").unwrap();
        std::fs::write(&stale_idx, b"12").unwrap();

        let mut active = HashSet::new();
        active.insert("abc-1".to_string());

        assert_eq!(scan_orphan_bytes_excluding(dir.path(), &active).unwrap(), 12);
        let rep = purge_orphans_excluding(dir.path(), 0, &active).unwrap();
        assert_eq!(rep.removed_files, 3);
        assert_eq!(rep.freed_bytes, 12);
        assert!(active_part.exists());
        assert!(active_resume.exists());
        assert!(active_idx.exists());
        assert!(!stale_part.exists());
        assert!(!stale_tmp.exists());
        assert!(!stale_idx.exists());
    }
}
