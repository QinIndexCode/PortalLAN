use std::path::Path;

/// Reads plain UTF-16 text from the Windows clipboard (`CF_UNICODETEXT`).
#[cfg(windows)]
pub fn read_clipboard_text() -> Result<String, String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("无法打开剪贴板".into());
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            CloseClipboard();
            return Err("剪贴板中没有文本".into());
        }
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return Err("锁定剪贴板内存失败".into());
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        GlobalUnlock(handle);
        CloseClipboard();
        Ok(text)
    }
}

/// Writes plain UTF-16 text to the Windows clipboard (`CF_UNICODETEXT`).
#[cfg(windows)]
pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("无法打开剪贴板".into());
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            CloseClipboard();
            return Err("分配剪贴板内存失败".into());
        }
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            CloseClipboard();
            return Err("锁定剪贴板内存失败".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(mem);
        SetClipboardData(CF_UNICODETEXT, mem);
        CloseClipboard();
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn read_clipboard_text() -> Result<String, String> {
    Err("clipboard unsupported on this platform".into())
}

#[cfg(not(windows))]
pub fn write_clipboard_text(_text: &str) -> Result<(), String> {
    Ok(())
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "PortalLAN";

#[cfg(windows)]
pub fn is_auto_start_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ,
    };
    let sub: Vec<u16> = RUN_KEY.encode_utf16().chain(std::iter::once(0)).collect();
    let val: Vec<u16> = RUN_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut hkey = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let mut data_len = 0u32;
        let rc = RegQueryValueExW(
            hkey,
            val.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut data_len,
        );
        RegCloseKey(hkey);
        rc == 0 && data_len > 0
    }
}

#[cfg(windows)]
pub fn set_auto_start_enabled(enabled: bool) -> Result<bool, String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_SZ,
    };
    let sub: Vec<u16> = RUN_KEY.encode_utf16().chain(std::iter::once(0)).collect();
    let val: Vec<u16> = RUN_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut hkey = std::ptr::null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed: {rc}"));
        }
        if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd = format!("\"{}\" --hidden", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let rc2 = RegSetValueExW(
                hkey,
                val.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr() as *const u8,
                (wide.len() * 2) as u32,
            );
            RegCloseKey(hkey);
            if rc2 != 0 {
                return Err(format!("RegSetValueExW failed: {rc2}"));
            }
            Ok(true)
        } else {
            let _ = RegDeleteValueW(hkey, val.as_ptr());
            RegCloseKey(hkey);
            Ok(false)
        }
    }
}

#[cfg(not(windows))]
pub fn is_auto_start_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_auto_start_enabled(_enabled: bool) -> Result<bool, String> {
    Ok(false)
}

// ---------- Per-user Explorer Right-Click Context Menu (no admin required) ----------

const CTX_FILE_KEY: &str = "Software\\Classes\\*\\shell\\PortalLAN";
const CTX_DIR_KEY: &str = "Software\\Classes\\Directory\\shell\\PortalLAN";

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn reg_set_sz(hkey: windows_sys::Win32::System::Registry::HKEY, name: Option<&str>, val: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_SZ};
    let wide_val = to_wide(val);
    let wide_name = name.map(to_wide);
    let name_ptr = wide_name.as_ref().map(|v| v.as_ptr()).unwrap_or(std::ptr::null());
    let rc = unsafe {
        RegSetValueExW(
            hkey,
            name_ptr,
            0,
            REG_SZ,
            wide_val.as_ptr() as *const u8,
            (wide_val.len() * 2) as u32,
        )
    };
    if rc != 0 {
        return Err(format!("RegSetValueExW failed: {rc}"));
    }
    Ok(())
}

#[cfg(windows)]
fn register_shell_verb(base_key: &str, exe_path: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE,
    };

    let sub = to_wide(base_key);
    let mut hkey = std::ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(format!("RegCreateKeyExW({base_key}) failed: {rc}"));
    }
    let res: Result<(), String> = (|| {
        reg_set_sz(hkey, None, "通过 PortalLAN 发送")?;
        reg_set_sz(hkey, Some("MUIVerb"), "通过 PortalLAN 发送")?;
        reg_set_sz(hkey, Some("Icon"), &format!("\"{exe_path}\",0"))?;
        reg_set_sz(hkey, Some("MultiSelectModel"), "Player")?;
        Ok(())
    })();
    unsafe { RegCloseKey(hkey) };
    res?;

    let cmd_key = format!("{base_key}\\command");
    let cmd_sub = to_wide(&cmd_key);
    let mut hcmd = std::ptr::null_mut();
    let rc2 = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            cmd_sub.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hcmd,
            std::ptr::null_mut(),
        )
    };
    if rc2 != 0 {
        return Err(format!("RegCreateKeyExW({cmd_key}) failed: {rc2}"));
    }
    let res2 = reg_set_sz(hcmd, None, &format!("\"{exe_path}\" --send \"%1\""));
    unsafe { RegCloseKey(hcmd) };
    res2
}

#[cfg(windows)]
pub fn is_context_menu_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY_CURRENT_USER, KEY_READ};
    let sub = to_wide(CTX_FILE_KEY);
    let mut hkey = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc == 0 {
        unsafe { RegCloseKey(hkey) };
        true
    } else {
        false
    }
}

#[cfg(windows)]
pub fn set_context_menu_enabled(enabled: bool) -> Result<bool, String> {
    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_str = exe.display().to_string();
        register_shell_verb(CTX_FILE_KEY, &exe_str)?;
        register_shell_verb(CTX_DIR_KEY, &exe_str)?;
        Ok(true)
    } else {
        for key in [CTX_FILE_KEY, CTX_DIR_KEY] {
            let sub = to_wide(key);
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, sub.as_ptr());
            }
        }
        Ok(false)
    }
}

#[cfg(not(windows))]
pub fn is_context_menu_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_context_menu_enabled(_enabled: bool) -> Result<bool, String> {
    Ok(false)
}

// ---------- Native Win32 Multi-File & Folder Pickers ----------

#[cfg(windows)]
pub fn pick_files_dialog(owner_hwnd: Option<isize>) -> Result<Vec<String>, String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OPENFILENAMEW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
    };

    // 64 KiB wide buffer accommodates hundreds of multi-selected paths.
    let mut buf = vec![0u16; 65536];
    let filter = to_wide("所有文件 (*.*)\0*.*\0");
    let title = to_wide("选择要发送的文件");

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner_hwnd.unwrap_or(0) as *mut _;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return Ok(Vec::new());
    }

    // Parse `\0`-delimited segments terminated by `\0\0`.
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < buf.len() && buf[start] != 0 {
        let mut end = start;
        while end < buf.len() && buf[end] != 0 {
            end += 1;
        }
        parts.push(String::from_utf16_lossy(&buf[start..end]));
        start = end + 1;
    }

    if parts.is_empty() {
        Ok(Vec::new())
    } else if parts.len() == 1 {
        Ok(parts)
    } else {
        let dir = Path::new(&parts[0]);
        Ok(parts[1..]
            .iter()
            .map(|name| dir.join(name).display().to_string())
            .collect())
    }
}

#[cfg(not(windows))]
pub fn pick_files_dialog(_owner_hwnd: Option<isize>) -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
fn pick_folder_modern(
    owner_hwnd: Option<isize>,
    initial_dir: Option<&str>,
    title: &str,
) -> Result<Option<String>, ()> {
    use core::ffi::c_void;
    use windows_sys::core::{GUID, HRESULT};
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER,
    };
    use windows_sys::Win32::UI::Shell::{
        SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PICKFOLDERS,
        SIGDN_FILESYSPATH,
    };

    const CLSID_FILE_OPEN_DIALOG: GUID = GUID {
        data1: 0xdc1c5a9c,
        data2: 0xe88a,
        data3: 0x4dde,
        data4: [0xa5, 0xa1, 0x60, 0xf8, 0x2a, 0x20, 0xae, 0xf7],
    };
    const IID_IFILE_OPEN_DIALOG: GUID = GUID {
        data1: 0xd57c7288,
        data2: 0xd4ad,
        data3: 0x4768,
        data4: [0xbe, 0x02, 0x9d, 0x96, 0x95, 0x32, 0xd9, 0x60],
    };
    const IID_ISHELL_ITEM: GUID = GUID {
        data1: 0x43826d1e,
        data2: 0xe718,
        data3: 0x42ee,
        data4: [0xbc, 0x55, 0xa1, 0xe2, 0x61, 0xc3, 0x7b, 0xfe],
    };

    #[repr(C)]
    struct ComObj {
        vtbl: *const *const c_void,
    }

    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type ShowFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
    type SetOptionsFn = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
    type GetOptionsFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
    type SetFolderFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
    type SetTitleFn = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
    type GetResultFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
    type GetDisplayNameFn = unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> HRESULT;

    unsafe {
        let mut dlg_raw: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_OPEN_DIALOG,
            &mut dlg_raw,
        );
        if hr < 0 || dlg_raw.is_null() {
            return Err(());
        }

        let vtbl = (*(dlg_raw as *const ComObj)).vtbl;
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        let show: ShowFn = std::mem::transmute(*vtbl.add(3));
        let set_options: SetOptionsFn = std::mem::transmute(*vtbl.add(9));
        let get_options: GetOptionsFn = std::mem::transmute(*vtbl.add(10));
        let set_folder: SetFolderFn = std::mem::transmute(*vtbl.add(12));
        let set_title: SetTitleFn = std::mem::transmute(*vtbl.add(17));
        let get_result: GetResultFn = std::mem::transmute(*vtbl.add(20));

        let mut opts: u32 = 0;
        let _ = get_options(dlg_raw, &mut opts);
        let _ = set_options(
            dlg_raw,
            opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
        );

        let title_w = to_wide(title);
        let _ = set_title(dlg_raw, title_w.as_ptr());

        if let Some(dir) = initial_dir.filter(|s| !s.trim().is_empty()) {
            let dir_path = Path::new(dir.trim());
            if dir_path.exists() {
                let dir_w = to_wide(&dir_path.display().to_string());
                let mut folder_item: *mut c_void = std::ptr::null_mut();
                if SHCreateItemFromParsingName(
                    dir_w.as_ptr(),
                    std::ptr::null_mut(),
                    &IID_ISHELL_ITEM,
                    &mut folder_item,
                ) >= 0
                    && !folder_item.is_null()
                {
                    let _ = set_folder(dlg_raw, folder_item);
                    let fv = (*(folder_item as *const ComObj)).vtbl;
                    let f_release: ReleaseFn = std::mem::transmute(*fv.add(2));
                    f_release(folder_item);
                }
            }
        }

        let show_hr = show(dlg_raw, owner_hwnd.unwrap_or(0) as *mut c_void);
        if show_hr < 0 {
            release(dlg_raw);
            return Ok(None);
        }

        let mut item_raw: *mut c_void = std::ptr::null_mut();
        let res_hr = get_result(dlg_raw, &mut item_raw);
        let out = if res_hr >= 0 && !item_raw.is_null() {
            let iv = (*(item_raw as *const ComObj)).vtbl;
            let i_release: ReleaseFn = std::mem::transmute(*iv.add(2));
            let get_display_name: GetDisplayNameFn = std::mem::transmute(*iv.add(5));
            let mut path_ptr: *mut u16 = std::ptr::null_mut();
            let dn_hr = get_display_name(item_raw, SIGDN_FILESYSPATH, &mut path_ptr);
            let picked = if dn_hr >= 0 && !path_ptr.is_null() {
                let mut len = 0usize;
                while *path_ptr.add(len) != 0 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(path_ptr, len));
                CoTaskMemFree(path_ptr as *const c_void);
                Some(s)
            } else {
                None
            };
            i_release(item_raw);
            picked
        } else {
            None
        };

        release(dlg_raw);
        Ok(out)
    }
}

#[cfg(windows)]
pub fn pick_folder_dialog(
    owner_hwnd: Option<isize>,
    initial_dir: Option<&str>,
    title: &str,
) -> Result<Option<String>, String> {
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{
        SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
        BROWSEINFOW,
    };

    unsafe {
        let com_rc = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let need_uninit = com_rc >= 0;

        // Prefer modern Explorer-style IFileOpenDialog (address bar, Quick Access, search).
        let modern = pick_folder_modern(owner_hwnd, initial_dir, title);
        let result = match modern {
            Ok(picked) => Ok(picked),
            Err(()) => {
                // Fallback to legacy SHBrowseForFolderW only if IFileOpenDialog is unavailable.
                let title_w = to_wide(title);
                let mut display = vec![0u16; 260];
                let bi = BROWSEINFOW {
                    hwndOwner: owner_hwnd.unwrap_or(0) as *mut _,
                    pidlRoot: std::ptr::null_mut(),
                    pszDisplayName: display.as_mut_ptr(),
                    lpszTitle: title_w.as_ptr(),
                    ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
                    lpfn: None,
                    lParam: 0,
                    iImage: 0,
                };
                let pidl = SHBrowseForFolderW(&bi);
                if !pidl.is_null() {
                    let mut path_buf = vec![0u16; 32768];
                    let ok = SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr());
                    CoTaskMemFree(pidl as *const _);
                    if ok != 0 {
                        let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
                        if len > 0 {
                            Ok(Some(String::from_utf16_lossy(&path_buf[..len])))
                        } else {
                            Ok(None)
                        }
                    } else {
                        Ok(None)
                    }
                } else {
                    Ok(None)
                }
            }
        };

        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

#[cfg(not(windows))]
pub fn pick_folder_dialog(
    _owner_hwnd: Option<isize>,
    _initial_dir: Option<&str>,
    _title: &str,
) -> Result<Option<String>, String> {
    Ok(None)
}

// ---------- Single-Instance Named Mutex ----------

pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    pub is_primary: bool,
}

#[cfg(windows)]
impl SingleInstanceGuard {
    pub fn acquire() -> Self {
        use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let name = to_wide("Local\\PortalLAN_Desktop_SingleInstance");
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            let already = GetLastError() == ERROR_ALREADY_EXISTS;
            Self {
                handle,
                is_primary: !already && !handle.is_null(),
            }
        }
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
impl SingleInstanceGuard {
    pub fn acquire() -> Self {
        Self { is_primary: true }
    }
}

pub fn open_in_shell(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

pub fn reveal_in_shell(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if path.is_file() {
            std::process::Command::new("explorer")
                .arg(format!("/select,{}", path.display()))
                .spawn()
                .map_err(|e| e.to_string())?;
            Ok(())
        } else {
            open_in_shell(path)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}
