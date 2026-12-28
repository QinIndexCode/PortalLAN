use portallan_proto::sanitize::{is_within_root, sanitize_relative_path};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use thiserror::Error;

pub const DEFAULT_MAX_READ_BYTES: usize = 64 * 1024;
pub const HARD_MAX_READ_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum InboxError {
    #[error("agent-inbox directory unavailable: {0}")]
    Unavailable(String),
    #[error("invalid inbox relative path: {0}")]
    InvalidPath(String),
    #[error("symlink escape rejected inside agent-inbox")]
    SymlinkRejected,
    #[error("file not found in agent-inbox: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxReadResult {
    pub rel_path: String,
    pub size_bytes: u64,
    pub truncated: bool,
    pub is_text: bool,
    pub text_preview: Option<String>,
    pub absolute_path: String,
}

/// Lists regular non-symlink files strictly inside `<receive_root>/agent-inbox/`.
pub fn list_inbox_files(inbox_root: &Path) -> Result<Vec<InboxEntry>, InboxError> {
    if !inbox_root.exists() {
        return Ok(Vec::new());
    }
    let canon_root = std::fs::canonicalize(inbox_root)
        .map_err(|e| InboxError::Unavailable(e.to_string()))?;
    let mut entries = Vec::new();
    walk_inbox(&canon_root, &canon_root, &mut entries)?;
    entries.sort_by(|a, b| b.modified_unix.cmp(&a.modified_unix));
    Ok(entries)
}

fn walk_inbox(root: &Path, dir: &Path, out: &mut Vec<InboxEntry>) -> Result<(), InboxError> {
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_inbox(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| InboxError::SymlinkRejected)?
                .to_string_lossy()
                .replace('\\', "/");
            let modified_unix = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(InboxEntry {
                rel_path: rel,
                size_bytes: meta.len(),
                modified_unix,
            });
        }
    }
    Ok(())
}

/// Reads metadata and bounded UTF-8 text preview strictly inside `agent-inbox/`.
pub fn read_inbox_file(
    inbox_root: &Path,
    rel_name: &str,
    max_bytes: Option<usize>,
) -> Result<InboxReadResult, InboxError> {
    let safe_rel =
        sanitize_relative_path(rel_name).map_err(|e| InboxError::InvalidPath(e.to_string()))?;
    let canon_root = std::fs::canonicalize(inbox_root)
        .map_err(|e| InboxError::Unavailable(e.to_string()))?;

    // Check every existing path component for symlink escapes.
    let mut walk = canon_root.clone();
    for comp in safe_rel.components() {
        walk.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&walk) {
            if meta.file_type().is_symlink() {
                return Err(InboxError::SymlinkRejected);
            }
        }
    }

    let joined: PathBuf = canon_root.join(&safe_rel);
    if !joined.exists() {
        return Err(InboxError::NotFound(rel_name.to_string()));
    }
    let canon_target = std::fs::canonicalize(&joined)?;
    if !is_within_root(&canon_root, &canon_target) {
        return Err(InboxError::SymlinkRejected);
    }

    let meta = std::fs::metadata(&canon_target)?;
    if !meta.is_file() {
        return Err(InboxError::InvalidPath("not a regular file".into()));
    }
    let cap = max_bytes
        .unwrap_or(DEFAULT_MAX_READ_BYTES)
        .min(HARD_MAX_READ_BYTES);
    let bytes = std::fs::read(&canon_target)?;
    let total = bytes.len();
    let slice = &bytes[..total.min(cap)];
    let truncated = total > cap;

    let (is_text, text_preview) = match std::str::from_utf8(slice) {
        Ok(s) => (true, Some(s.to_string())),
        Err(_) => (false, None),
    };

    Ok(InboxReadResult {
        rel_path: safe_rel.to_string_lossy().replace('\\', "/"),
        size_bytes: meta.len(),
        truncated,
        is_text,
        text_preview,
        absolute_path: crate::guard::normalize_path(&canon_target)
            .display()
            .to_string(),
    })
}
