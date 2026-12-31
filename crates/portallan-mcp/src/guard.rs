use async_trait::async_trait;
use portallan_proto::sanitize::is_within_root;
use std::fs::File;
use std::path::{Path, PathBuf};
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
    #[error("request cancelled by client disconnect")]
    Cancelled,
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

/// Opened and handle-verified file awaiting whitelist/confirmation decision.
pub struct PreparedSendFile {
    pub file: File,
    pub canonical_path: PathBuf,
    pub size_bytes: u64,
    pub whitelisted: bool,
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
    "login data for account",
    "cookies",
    "cookies-journal",
    "cookies.sqlite",
    "cookies.sqlite-wal",
    "cookies.sqlite-shm",
    "local state",
    "web data",
    "key4.db",
    "cert9.db",
    "logins.json",
    "credentials.json",
    "terraform.tfstate",
    "terraform.tfstate.backup",
    "wallet.dat",
    "shadow",
    "sam",
    "vault.bin",
    "mcp.json",
    "portallan.db",
    "state.db",
    "state.db-wal",
    "state.db-shm",
];

const HARD_BLACKLIST_EXTS: &[&str] = &["pem", "key", "pfx", "p12", "kdbx", "jks"];

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Detects symlinks and (on Windows) NTFS reparse points such as directory junctions.
pub fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn is_ascii_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn strip_windows_extended_prefix(s: &str) -> String {
    if let Some(rest) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
        .or_else(|| s.strip_prefix(r"\\.\UNC\"))
        .or_else(|| s.strip_prefix(r"\\.\unc\"))
    {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\\.\")) {
        // Strip extended/device prefix ONLY when followed by a normal DOS drive path (e.g. `C:\...`).
        // Preserve `\\?\Volume{GUID}\...`, `\\?\GLOBALROOT\...`, and `\\.\pipe\...` intact so they
        // are never corrupted into relative-looking paths.
        if is_ascii_drive_prefix(rest) {
            return rest.to_string();
        }
    }
    s.to_string()
}

/// Strips Windows extended-length DOS prefixes (`\\?\C:\`, `\\.\C:\`, `\\?\UNC\`) while
/// preserving raw device/volume namespaces (`\\?\GLOBALROOT\`, `\\?\Volume{GUID}\`, `\\.\pipe\`).
pub fn normalize_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    PathBuf::from(strip_windows_extended_prefix(&s))
}

/// Rejects raw Windows device namespaces (`\\.\pipe\...`, `\\.\COM1`, `\\?\GLOBALROOT\...`,
/// and forward-slash variants like `//./pipe/...` or `//?/GLOBALROOT/...`)
/// before `canonicalize` or `File::open` can block or bypass DOS path rules.
pub fn is_blocked_device_path(raw_path: &Path) -> bool {
    let unified = raw_path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if unified.starts_with("//?/globalroot/") || unified.starts_with("//?/pipe/") {
        return true;
    }
    if let Some(rest) = unified.strip_prefix("//./") {
        if !rest.starts_with("unc/") && !is_ascii_drive_prefix(rest) {
            return true;
        }
    }
    false
}

pub fn comparable_key(path: &Path) -> PathBuf {
    let norm = normalize_path(path);
    #[cfg(windows)]
    {
        PathBuf::from(norm.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        norm
    }
}

/// Splits a normalized path into non-prefix segments while preserving Windows `\` semantics on all OSes.
fn split_path_segments_cleaned(norm: &Path) -> (Vec<String>, bool) {
    let s = norm.to_string_lossy();
    let stripped = strip_windows_extended_prefix(&s);
    let unified = stripped.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    let mut has_ads = false;

    for (idx, raw_seg) in unified.split('/').enumerate() {
        if raw_seg.is_empty() {
            continue;
        }
        // Skip DOS drive prefix (e.g. `C:`) at index 0.
        if idx == 0 && raw_seg.len() == 2 && is_ascii_drive_prefix(raw_seg) {
            continue;
        }
        // Detect and strip NTFS Alternate Data Stream suffix (`file.pem:stream`, `.env::$DATA`).
        let (base_raw, ads_suffix) = match raw_seg.split_once(':') {
            Some((b, a)) => {
                has_ads = true;
                (b, Some(a))
            }
            None => (raw_seg, None),
        };
        let _ = ads_suffix;
        let base_clean = base_raw
            .trim_end_matches(|c| c == '.' || c == ' ')
            .to_lowercase();
        if !base_clean.is_empty() {
            parts.push(base_clean);
        }
    }
    (parts, has_ads)
}

/// Immutable hard blacklist checked BEFORE whitelist; cannot be overridden by user config.
pub fn matches_hard_blacklist(canon: &Path, config_root: Option<&Path>) -> Option<&'static str> {
    let norm = normalize_path(canon);
    let raw_lower = norm.to_string_lossy().replace('\\', "/").to_lowercase();

    if raw_lower.starts_with("//?/globalroot/") || raw_lower.starts_with("//?/pipe/") {
        return Some("windows_device_path");
    }
    if let Some(rest) = raw_lower.strip_prefix("//./") {
        if !rest.starts_with("unc/") && !is_ascii_drive_prefix(rest) {
            return Some("windows_device_path");
        }
    }

    // Never allow exfiltrating PortalLAN's own DPAPI vault, SQLite DB, or mcp.json token.
    if let Some(cfg) = config_root {
        let cfg_canon = std::fs::canonicalize(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        let ck = comparable_key(&cfg_canon);
        let nk = comparable_key(&norm);
        if nk == ck || is_within_root(&ck, &nk) {
            return Some("portallan_config_dir");
        }
    }

    let (segments, has_ads) = split_path_segments_cleaned(&norm);
    let clean_joined = segments.join("/");
    let lower_slash = format!("/{clean_joined}");

    for dir_rule in HARD_BLACKLIST_DIRS {
        let needle_mid = format!("/{dir_rule}/");
        let needle_end = format!("/{dir_rule}");
        if lower_slash.contains(&needle_mid)
            || lower_slash.ends_with(&needle_end)
            || clean_joined == *dir_rule
        {
            return Some(dir_rule);
        }
    }

    if lower_slash.contains("/.docker/config.json")
        || lower_slash.ends_with("/.docker/config.json")
        || clean_joined == ".docker/config.json"
    {
        return Some("docker_config");
    }

    for seg in &segments {
        if seg == ".env" || seg.starts_with(".env.") {
            return Some(".env");
        }
        if seg.starts_with("id_rsa.")
            || seg.starts_with("id_ed25519.")
            || seg.starts_with("id_ecdsa.")
            || seg.starts_with("id_dsa.")
        {
            return Some("ssh_private_key");
        }
    }

    if let Some(name) = segments.last() {
        for f in HARD_BLACKLIST_FILES {
            if name == *f {
                return Some(f);
            }
        }
        if name.ends_with("cookies") && lower_slash.contains("network/cookies") {
            return Some("browser_cookies");
        }
        if let Some((_, ext)) = name.rsplit_once('.') {
            for bad_ext in HARD_BLACKLIST_EXTS {
                if ext == *bad_ext {
                    return Some(bad_ext);
                }
            }
        }
    }

    // Reject NTFS Alternate Data Streams (e.g. `foo.txt:hidden`) outside the drive prefix on Windows.
    // On Unix/Android, `:` is a legitimate filename character (e.g. timestamps like `10:00:00.log`).
    if cfg!(windows) && has_ads {
        return Some("ntfs_ads");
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

/// Blocking step: canonicalizes `raw_path`, enforces device-path and hard-blacklist rules,
/// opens the OS handle immediately, verifies the OPENED handle's final path matches (TOCTOU guard),
/// and checks whitelist membership. Run inside `tokio::task::spawn_blocking`.
pub fn prepare_send_file(raw_path: &Path, policy: &GuardPolicy) -> Result<PreparedSendFile, GuardError> {
    if is_blocked_device_path(raw_path) {
        return Err(GuardError::BlockedSensitivePath {
            rule: "windows_device_path".to_string(),
            path: raw_path.display().to_string(),
        });
    }
    if cfg!(windows) {
        let raw_norm = normalize_path(raw_path);
        let (_, raw_ads) = split_path_segments_cleaned(&raw_norm);
        if raw_ads {
            let rule = matches_hard_blacklist(&raw_norm, policy.portallan_config_root.as_deref())
                .unwrap_or("ntfs_ads");
            return Err(GuardError::BlockedSensitivePath {
                rule: rule.to_string(),
                path: raw_norm.display().to_string(),
            });
        }
    }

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

    let whitelisted = is_whitelisted(&handle_path, &policy.whitelist);
    Ok(PreparedSendFile {
        file,
        canonical_path: handle_path,
        size_bytes: meta.len(),
        whitelisted,
    })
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
    let raw = raw_path.to_path_buf();
    let pol = policy.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_send_file(&raw, &pol))
        .await
        .map_err(|e| GuardError::Io(std::io::Error::other(e)))??;

    if prepared.whitelisted {
        return Ok(GuardDecision {
            file: prepared.file,
            canonical_path: prepared.canonical_path,
            size_bytes: prepared.size_bytes,
            decision_label: "allow_whitelist",
        });
    }

    let approved = policy
        .confirm_callback
        .confirm_send(ConfirmRequest {
            canonical_path: prepared.canonical_path.clone(),
            size_bytes: prepared.size_bytes,
            target_alias: target_alias.to_string(),
            destination: destination.to_string(),
        })
        .await;
    if approved {
        Ok(GuardDecision {
            file: prepared.file,
            canonical_path: prepared.canonical_path,
            size_bytes: prepared.size_bytes,
            decision_label: "allow_prompt",
        })
    } else {
        Err(GuardError::DeniedByUser(
            prepared.canonical_path.display().to_string(),
        ))
    }
}

/// Verifies an opened handle resolves to `expected_canon` and stays strictly within `canon_root`.
pub(crate) fn verify_handle_within_root(
    file: &File,
    canon_root: &Path,
    expected_canon: &Path,
) -> Result<PathBuf, GuardError> {
    let handle_path = final_path_from_handle(file, expected_canon)?;
    let handle_key = comparable_key(&handle_path);
    let expected_key = comparable_key(expected_canon);
    let root_key = comparable_key(canon_root);
    if handle_key != expected_key || !is_within_root(&root_key, &handle_key) {
        return Err(GuardError::ToctouMismatch);
    }
    Ok(handle_path)
}

#[cfg(windows)]
fn final_path_from_handle(file: &File, _fallback: &Path) -> Result<PathBuf, GuardError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_DOS};

    let handle = file.as_raw_handle() as _;
    let needed =
        unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, VOLUME_NAME_DOS) };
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

#[cfg(any(target_os = "linux", target_os = "android"))]
fn final_path_from_handle(file: &File, _fallback: &Path) -> Result<PathBuf, GuardError> {
    use std::os::unix::io::AsRawFd;

    let proc_link = format!("/proc/self/fd/{}", file.as_raw_fd());
    let target = std::fs::read_link(&proc_link)?;
    Ok(normalize_path(&target))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn final_path_from_handle(_file: &File, fallback: &Path) -> Result<PathBuf, GuardError> {
    Ok(normalize_path(fallback))
}
