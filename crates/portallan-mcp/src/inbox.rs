use crate::guard::{comparable_key, is_symlink_or_reparse, verify_handle_within_root};
use portallan_proto::sanitize::is_within_root;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use thiserror::Error;

pub const DEFAULT_MAX_READ_BYTES: usize = 64 * 1024;
pub const HARD_MAX_READ_BYTES: usize = 256 * 1024;
pub const MAX_INBOX_DEPTH: usize = 16;
pub const MAX_INBOX_ENTRIES: usize = 2_000;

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
pub struct InboxListResult {
    pub files: Vec<InboxEntry>,
    pub truncated: bool,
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

fn validate_inbox_root(inbox_root: &Path) -> Result<Option<(PathBuf, PathBuf)>, InboxError> {
    let root_meta = match std::fs::symlink_metadata(inbox_root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InboxError::Unavailable(e.to_string())),
    };
    if is_symlink_or_reparse(&root_meta) {
        return Err(InboxError::SymlinkRejected);
    }
    if !root_meta.is_dir() {
        return Err(InboxError::Unavailable(
            "agent-inbox path is not a directory".into(),
        ));
    }
    let canon_root = std::fs::canonicalize(inbox_root)
        .map_err(|e| InboxError::Unavailable(e.to_string()))?;
    let root_key = comparable_key(&canon_root);
    Ok(Some((canon_root, root_key)))
}

/// Validates an exact relative inbox path without mutating legitimate on-disk filenames
/// (so `>180`-char names, `CON.txt`, or special chars round-trip cleanly from `list_agent_inbox`).
fn validate_exact_inbox_rel_path(raw: &str) -> Result<PathBuf, InboxError> {
    if raw.is_empty() {
        return Err(InboxError::InvalidPath("path is empty".into()));
    }
    if raw.contains('\0') {
        return Err(InboxError::InvalidPath("path contains null byte".into()));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(InboxError::InvalidPath("absolute path forbidden".into()));
    }
    let b = raw.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Err(InboxError::InvalidPath("drive prefix forbidden".into()));
    }
    let mut out = PathBuf::new();
    for seg in raw.replace('\\', "/").split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(InboxError::InvalidPath("parent traversal forbidden".into()));
        }
        if seg.contains(':') {
            return Err(InboxError::InvalidPath(
                "alternate data stream syntax forbidden".into(),
            ));
        }
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => out.push(seg),
            _ => return Err(InboxError::InvalidPath(format!("invalid segment: {seg}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(InboxError::InvalidPath("no valid path segments remain".into()));
    }
    Ok(out)
}

/// Lists regular non-symlink, non-reparse files strictly inside `<receive_root>/agent-inbox/`.
pub fn list_inbox_files(inbox_root: &Path) -> Result<Vec<InboxEntry>, InboxError> {
    Ok(list_inbox_files_bounded(inbox_root)?.files)
}

/// Lists inbox files along with whether `MAX_INBOX_ENTRIES` truncated the listing.
pub fn list_inbox_files_bounded(inbox_root: &Path) -> Result<InboxListResult, InboxError> {
    let Some((canon_root, root_key)) = validate_inbox_root(inbox_root)? else {
        return Ok(InboxListResult {
            files: Vec::new(),
            truncated: false,
        });
    };
    let mut entries = Vec::new();
    let mut truncated = false;
    walk_inbox(
        &canon_root,
        &root_key,
        &canon_root,
        0,
        &mut entries,
        &mut truncated,
    );
    entries.sort_by(|a, b| b.modified_unix.cmp(&a.modified_unix));
    Ok(InboxListResult {
        files: entries,
        truncated,
    })
}

fn walk_inbox(
    root: &Path,
    root_key: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<InboxEntry>,
    truncated: &mut bool,
) {
    if depth > MAX_INBOX_DEPTH {
        *truncated = true;
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for item in read_dir {
        let Ok(item) = item else { continue };
        let path = item.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        if meta.is_dir() {
            let Ok(canon_sub) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !is_within_root(root_key, &comparable_key(&canon_sub)) {
                continue;
            }
            walk_inbox(root, root_key, &canon_sub, depth + 1, out, truncated);
        } else if meta.is_file() {
            if out.len() >= MAX_INBOX_ENTRIES {
                *truncated = true;
                return;
            }
            let Ok(canon_file) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !is_within_root(root_key, &comparable_key(&canon_file)) {
                continue;
            }
            let Ok(rel_path) = canon_file.strip_prefix(root) else {
                continue;
            };
            let rel = rel_path.to_string_lossy().replace('\\', "/");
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
}

/// Reads metadata and bounded UTF-8 text preview strictly inside `agent-inbox/`.
pub fn read_inbox_file(
    inbox_root: &Path,
    rel_name: &str,
    max_bytes: Option<usize>,
) -> Result<InboxReadResult, InboxError> {
    if matches!(max_bytes, Some(0)) {
        return Err(InboxError::InvalidPath("max_bytes must be >= 1".into()));
    }
    let cap = max_bytes
        .unwrap_or(DEFAULT_MAX_READ_BYTES)
        .min(HARD_MAX_READ_BYTES);

    let safe_rel = validate_exact_inbox_rel_path(rel_name)?;
    let Some((canon_root, root_key)) = validate_inbox_root(inbox_root)? else {
        return Err(InboxError::Unavailable("agent-inbox directory does not exist".into()));
    };

    // Check every existing path component for symlink/junction escapes.
    let mut walk = canon_root.clone();
    for comp in safe_rel.components() {
        walk.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&walk) {
            if is_symlink_or_reparse(&meta) {
                return Err(InboxError::SymlinkRejected);
            }
        }
    }

    let joined: PathBuf = canon_root.join(&safe_rel);
    let joined_meta = match std::fs::symlink_metadata(&joined) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(InboxError::NotFound(rel_name.to_string()));
        }
        Err(e) => return Err(InboxError::Io(e)),
    };
    if is_symlink_or_reparse(&joined_meta) {
        return Err(InboxError::SymlinkRejected);
    }

    let canon_target = std::fs::canonicalize(&joined)?;
    let target_key = comparable_key(&canon_target);
    if !is_within_root(&root_key, &target_key) {
        return Err(InboxError::SymlinkRejected);
    }

    let mut file = std::fs::File::open(&canon_target)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(InboxError::InvalidPath("not a regular file".into()));
    }
    let verified_path = verify_handle_within_root(&file, &canon_root, &canon_target)
        .map_err(|_| InboxError::SymlinkRejected)?;

    // Stream strictly up to `cap + 1` bytes for exact race-free truncation detection without RAM spikes.
    let read_limit = (cap as u64).saturating_add(1);
    let initial_cap = cap.min(meta.len().min(cap as u64) as usize).saturating_add(1);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.by_ref().take(read_limit).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > cap;
    if truncated {
        bytes.truncate(cap);
    }

    let (is_text, text_preview) = match std::str::from_utf8(&bytes) {
        Ok(s) => (true, Some(s.to_string())),
        Err(e) if truncated && e.error_len().is_none() => {
            match std::str::from_utf8(&bytes[..e.valid_up_to()]) {
                Ok(s) => (true, Some(s.to_string())),
                Err(_) => (false, None),
            }
        }
        Err(_) => (false, None),
    };

    Ok(InboxReadResult {
        rel_path: safe_rel.to_string_lossy().replace('\\', "/"),
        size_bytes: meta.len(),
        truncated,
        is_text,
        text_preview,
        absolute_path: crate::guard::normalize_path(&verified_path)
            .display()
            .to_string(),
    })
}
