use super::{CleanupReport, StorageError};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Counts total bytes occupied by orphan `.part` / `.resume` staging files.
pub fn scan_orphan_bytes(tmp_dir: &Path) -> Result<u64, StorageError> {
    if !tmp_dir.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    for entry in std::fs::read_dir(tmp_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".part") && !name.ends_with(".resume") {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(entry.path()) {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// Removes `.part` / `.resume` staging files older than `max_age_secs` (pass `0` to purge all inactive).
pub fn purge_orphans(tmp_dir: &Path, max_age_secs: u64) -> Result<CleanupReport, StorageError> {
    if !tmp_dir.exists() {
        return Ok(CleanupReport::default());
    }
    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_secs);
    let mut report = CleanupReport::default();

    for entry in std::fs::read_dir(tmp_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".part") && !name.ends_with(".resume") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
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
