use super::StorageError;
use std::path::{Path, PathBuf};

/// Returns the platform app-state directory (`%LOCALAPPDATA%\PortalLAN` on Windows).
/// Keeps config, SQLite, DPAPI vault, and `mcp.json` isolated from `receive_root`.
pub fn config_root() -> Result<PathBuf, StorageError> {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return Ok(PathBuf::from(local).join("PortalLAN"));
            }
        }
        Err(StorageError::Unavailable(
            "LOCALAPPDATA environment variable not set".to_string(),
        ))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME")
            .map_err(|_| StorageError::Unavailable("HOME not set".to_string()))?;
        Ok(PathBuf::from(home).join(".local/share/PortalLAN"))
    }
}

/// Resolves default receive directory via Windows `SHGetKnownFolderPath(FOLDERID_Downloads)`
/// rather than hardcoding `C:\Users\...\Downloads`.
pub fn default_receive_root() -> Result<PathBuf, StorageError> {
    #[cfg(windows)]
    {
        let downloads = windows_downloads_dir()?;
        Ok(downloads.join("PortalLAN"))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME")
            .map_err(|_| StorageError::Unavailable("HOME not set".to_string()))?;
        Ok(PathBuf::from(home).join("Downloads").join("PortalLAN"))
    }
}

#[cfg(windows)]
fn windows_downloads_dir() -> Result<PathBuf, StorageError> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::core::GUID;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};

    let folder_id: GUID = FOLDERID_Downloads;
    let mut ptr: *mut u16 = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(&folder_id, 0, std::ptr::null_mut(), &mut ptr) };
    if hr != 0 || ptr.is_null() {
        return Err(StorageError::Unavailable(format!(
            "SHGetKnownFolderPath(FOLDERID_Downloads) failed with HRESULT 0x{hr:08x}"
        )));
    }
    let path = unsafe {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let os = OsString::from_wide(slice);
        CoTaskMemFree(ptr as *const _);
        PathBuf::from(os)
    };
    Ok(path)
}

/// Strictly validates a configured `receive_root`.
/// If a custom external drive or directory is offline/unwritable, returns an error
/// and NEVER silently falls back to `C:\`.
pub fn validate_receive_root(path: &Path) -> Result<(), StorageError> {
    std::fs::create_dir_all(path).map_err(|e| {
        StorageError::Unavailable(format!(
            "receive directory unavailable ({}): {e}",
            path.display()
        ))
    })?;
    let inbox = path.join("agent-inbox");
    std::fs::create_dir_all(&inbox).map_err(|e| {
        StorageError::Unavailable(format!(
            "agent-inbox unavailable ({}): {e}",
            inbox.display()
        ))
    })?;
    let tmp = path.join(".portallan-tmp");
    std::fs::create_dir_all(&tmp).map_err(|e| {
        StorageError::Unavailable(format!(
            "temp staging dir unavailable ({}): {e}",
            tmp.display()
        ))
    })?;
    // Verify writability with a short-lived probe file.
    let probe = tmp.join(format!(".write-probe-{}", uuid::Uuid::new_v4()));
    std::fs::write(&probe, b"ok").map_err(|e| {
        StorageError::Unavailable(format!(
            "receive directory not writable ({}): {e}",
            path.display()
        ))
    })?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}
