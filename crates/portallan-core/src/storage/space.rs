use super::{StorageError, VolumeSpaceInfo, GIB};
use std::path::{Path, PathBuf};

/// Injectable provider for querying volume free space (allows deterministic space-limit testing).
pub trait SpaceProvider: Send + Sync {
    fn query_space(&self, path: &Path) -> Result<VolumeSpaceInfo, StorageError>;
}

#[derive(Debug, Default)]
pub struct RealSpaceProvider;

impl SpaceProvider for RealSpaceProvider {
    fn query_space(&self, path: &Path) -> Result<VolumeSpaceInfo, StorageError> {
        query_volume_space_os(path)
    }
}

#[derive(Debug, Clone)]
pub struct AlternateDriveRecommendation {
    pub current_root: PathBuf,
    pub current_free_bytes: u64,
    pub suggested_drive_root: PathBuf,
    pub suggested_free_bytes: u64,
}

/// Recommends switching off the system drive on first run if free space is `< 20 GiB`
/// and a larger local fixed drive exists.
pub fn recommend_alternate_drive(default_downloads: &Path) -> Option<AlternateDriveRecommendation> {
    let cur = query_volume_space_os(default_downloads).ok()?;
    if !cur.is_system_volume || cur.available_bytes >= 20 * GIB {
        return None;
    }
    let best = list_fixed_drives()
        .into_iter()
        .filter(|d| !d.is_system_volume && d.available_bytes > cur.available_bytes)
        .max_by_key(|d| d.available_bytes)?;
    Some(AlternateDriveRecommendation {
        current_root: default_downloads.to_path_buf(),
        current_free_bytes: cur.available_bytes,
        suggested_drive_root: PathBuf::from(best.volume_key).join("PortalLAN"),
        suggested_free_bytes: best.available_bytes,
    })
}

#[cfg(windows)]
pub fn query_volume_space_os(path: &Path) -> Result<VolumeSpaceInfo, StorageError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let probe_path = existing_ancestor(path)?;
    let wide: Vec<u16> = OsStr::new(&probe_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut free_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(StorageError::Unavailable(format!(
            "GetDiskFreeSpaceExW failed for {}: {}",
            probe_path.display(),
            std::io::Error::last_os_error()
        )));
    }

    let volume_key = extract_volume_key(&probe_path);
    let sys_drive = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".to_string())
        .to_ascii_uppercase();
    let is_system_volume = volume_key.trim_end_matches('\\').eq_ignore_ascii_case(&sys_drive);

    Ok(VolumeSpaceInfo {
        volume_key,
        total_bytes,
        available_bytes: free_available,
        is_system_volume,
    })
}

#[cfg(windows)]
fn list_fixed_drives() -> Vec<VolumeSpaceInfo> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u8 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root = format!("{letter}:\\");
        let wide: Vec<u16> = OsStr::new(&root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != DRIVE_FIXED {
            continue;
        }
        if let Ok(info) = query_volume_space_os(Path::new(&root)) {
            out.push(info);
        }
    }
    out
}

#[cfg(windows)]
fn extract_volume_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        format!("{}\\", &trimmed[..2].to_ascii_uppercase())
    } else {
        trimmed.to_string()
    }
}

#[cfg(not(windows))]
pub fn query_volume_space_os(path: &Path) -> Result<VolumeSpaceInfo, StorageError> {
    let _ = existing_ancestor(path)?;
    Ok(VolumeSpaceInfo {
        volume_key: "/".to_string(),
        total_bytes: 100 * GIB,
        available_bytes: 50 * GIB,
        is_system_volume: true,
    })
}

#[cfg(not(windows))]
fn list_fixed_drives() -> Vec<VolumeSpaceInfo> {
    Vec::new()
}

fn existing_ancestor(path: &Path) -> Result<PathBuf, StorageError> {
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        if !cur.pop() {
            return Err(StorageError::Unavailable(format!(
                "path volume does not exist: {}",
                path.display()
            )));
        }
    }
    Ok(cur)
}
