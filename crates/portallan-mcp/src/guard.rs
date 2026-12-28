use async_trait::async_trait;
use portallan_proto::sanitize::is_within_root;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GuardError {
    #[error("path does not exist or cannot be resolved: {0}")]
    NotFound(String),
    #[error("path is not a regular file: {0}")]
    NotRegularFile(String),
    #[error("blocked sensitive path ({rule}): {path}")]
    BlockedSensitivePath { rule: String, path: String },
    #[error("path outside whitelist and rejected by user: {0}")]
    DeniedByUser(String),
    #[error("TOCTOU verification failed: file target changed during open")]
    ToctouMismatch,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct ConfirmRequest {
    pub canonical_path: PathBuf,
    pub size_bytes: u64,
    pub target_alias: String,
    pub destination: String,
}

#[async_trait]
pub trait ConfirmCallback: Send + Sync {
    async fn confirm_send(&self, req: ConfirmRequest) -> bool;
}

/// Default fail-closed prompt used when no interactive UI confirmation callback is attached.
pub struct DenyAllConfirm;

#[async_trait]
impl ConfirmCallback for DenyAllConfirm {
    async fn confirm_send(&self, _req: ConfirmRequest) -> bool {
        false
    }
}

#[derive(Clone)]
pub struct GuardPolicy {
    pub whitelist: Vec<PathBuf>,
    pub portallan_config_root: Option<PathBuf>,
    pub confirm_callback: Arc<dyn ConfirmCallback>,
}

impl Default for GuardPolicy {
    fn default() -> Self {
        Self {
            whitelist: Vec::new(),
            portallan_config_root: None,
            confirm_callback: Arc::new(DenyAllConfirm),
        }
    }
}

pub struct GuardDecision {
    pub file: File,
    pub canonical_path: PathBuf,
    pub size_bytes: u64,
    pub decision_label: &'static str, // "allow_whitelist" | "allow_prompt"
}

const HARD_BLACKLIST_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".azure",
    ".gcloud",
    "system32/config",
    "microsoft/vault",
    "microsoft/credentials",
    "microsoft/protect",
    ".config/gcloud",
];

const HARD_BLACKLIST_FILES: &[&str] = &[
    ".env",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "login data",
    "cookies",
    "web data",
    "key4.db",
    "logins.json",
    "shadow",
    "sam",
];

const HARD_BLACKLIST_EXTS: &[&str] = &["pem", "key", "pfx", "p12", "kdbx", "jks"];

/// Strips Windows extended-length prefixes (`\\?\` and `\\?\UNC\`) and normalizes separators.
pub fn normalize_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let stripped = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    };
    PathBuf::from(stripped)
}

fn comparable_key(path: &Path) -> PathBuf {
    let norm = normalize_path(path);
    #[cfg(windows)]
    {
        PathBuf::from(norm.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        norm
    }
}

/// Immutable hard blacklist checked BEFORE whitelist; cannot be overridden by user config.
pub fn matches_hard_blacklist(canon: &Path, config_root: Option<&Path>) -> Option<&'static str> {
    let norm = normalize_path(canon);
    let lower_slash = norm.to_string_lossy().replace('\\', "/").to_ascii_lowercase();

    // Never allow exfiltrating PortalLAN's own DPAPI vault, SQLite DB, or mcp.json token.
    if let Some(cfg) = config_root {
        let cfg_canon = std::fs::canonicalize(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        let ck = comparable_key(&cfg_canon);
        let nk = comparable_key(&norm);
        if nk == ck || is_within_root(&ck, &nk) {
            return Some("portallan_config_dir");
        }
    }

    for dir_rule in HARD_BLACKLIST_DIRS {
        let needle_mid = format!("/{dir_rule}/");
        let needle_end = format!("/{dir_rule}");
        if lower_slash.contains(&needle_mid)
            || lower_slash.ends_with(&needle_end)
            || lower_slash == *dir_rule
        {
            return Some(dir_rule);
        }
    }

    for comp in norm.components() {
        if let Component::Normal(os) = comp {
            let seg = os.to_string_lossy().to_ascii_lowercase();
            if seg == ".env" || seg.starts_with(".env.") {
                return Some(".env");
            }
            if seg.starts_with("id_rsa.")
                || seg.starts_with("id_ed25519.")
                || seg.starts_with("id_ecdsa.")
            {
                return Some("ssh_private_key");
            }
        }
    }

    if let Some(name) = norm.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase()) {
        for f in HARD_BLACKLIST_FILES {
            if name == *f {
                return Some(f);
            }
        }
        if name.ends_with("cookies") && lower_slash.contains("network/cookies") {
            return Some("browser_cookies");
        }
    }

    if let Some(ext) = norm.extension().map(|s| s.to_string_lossy().to_ascii_lowercase()) {
        for bad_ext in HARD_BLACKLIST_EXTS {
            if ext == *bad_ext {
                return Some(bad_ext);
            }
        }
    }

    None
}

/// Component-level whitelist check (e.g. `C:\Docs` does NOT match `C:\DocsSecret`).
pub fn is_whitelisted(canon: &Path, whitelist: &[PathBuf]) -> bool {
    let target_key = comparable_key(canon);
    for raw_w in whitelist {
        let w_canon = std::fs::canonicalize(raw_w).unwrap_or_else(|_| raw_w.clone());
        let wk = comparable_key(&w_canon);
        if target_key == wk || is_within_root(&wk, &target_key) {
            return true;
        }
    }
    false
}

/// Resolves canonical path, enforces immutable hard blacklist, opens OS handle immediately,
/// verifies the OPENED handle's final path matches (TOCTOU mitigation), checks whitelist,
/// and falls back to desktop confirmation prompt if outside whitelist.
pub async fn open_and_verify_send_file(
    raw_path: &Path,
    policy: &GuardPolicy,
    target_alias: &str,
    destination: &str,
) -> Result<GuardDecision, GuardError> {
    let canon = std::fs::canonicalize(raw_path)
        .map_err(|_| GuardError::NotFound(raw_path.display().to_string()))?;
    let canon_norm = normalize_path(&canon);

    if let Some(rule) = matches_hard_blacklist(&canon_norm, policy.portallan_config_root.as_deref()) {
        return Err(GuardError::BlockedSensitivePath {
            rule: rule.to_string(),
            path: canon_norm.display().to_string(),
        });
    }

    // Open handle immediately and verify final path from the opened handle itself (TOCTOU guard).
    let file = File::open(&canon)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(GuardError::NotRegularFile(canon_norm.display().to_string()));
    }

    let handle_path = final_path_from_handle(&file, &canon_norm)?;
    if comparable_key(&handle_path) != comparable_key(&canon_norm) {
        return Err(GuardError::ToctouMismatch);
    }
    if let Some(rule) = matches_hard_blacklist(&handle_path, policy.portallan_config_root.as_deref())
    {
        return Err(GuardError::BlockedSensitivePath {
            rule: rule.to_string(),
            path: handle_path.display().to_string(),
        });
    }

    let size_bytes = meta.len();
    if is_whitelisted(&handle_path, &policy.whitelist) {
        return Ok(GuardDecision {
            file,
            canonical_path: handle_path,
            size_bytes,
            decision_label: "allow_whitelist",
        });
    }

    let approved = policy
        .confirm_callback
        .confirm_send(ConfirmRequest {
            canonical_path: handle_path.clone(),
            size_bytes,
            target_alias: target_alias.to_string(),
            destination: destination.to_string(),
        })
        .await;
    if approved {
        Ok(GuardDecision {
            file,
            canonical_path: handle_path,
            size_bytes,
            decision_label: "allow_prompt",
        })
    } else {
        Err(GuardError::DeniedByUser(handle_path.display().to_string()))
    }
}

#[cfg(windows)]
fn final_path_from_handle(file: &File, _fallback: &Path) -> Result<PathBuf, GuardError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_DOS};

    let handle = file.as_raw_handle() as _;
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, VOLUME_NAME_DOS) };
    if needed == 0 {
        return Err(GuardError::Io(std::io::Error::last_os_error()));
    }
    let mut buf = vec![0u16; needed as usize + 1];
    let written = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_DOS)
    };
    if written == 0 {
        return Err(GuardError::Io(std::io::Error::last_os_error()));
    }
    let raw = String::from_utf16_lossy(&buf[..written as usize]);
    Ok(normalize_path(Path::new(&raw)))
}

#[cfg(not(windows))]
fn final_path_from_handle(_file: &File, fallback: &Path) -> Result<PathBuf, GuardError> {
    Ok(normalize_path(fallback))
}
