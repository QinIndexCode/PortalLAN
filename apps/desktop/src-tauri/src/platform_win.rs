use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_CLIPBOARD_U16: usize = 2 * 1024 * 1024; // 4 MiB UTF-16 safety cap
static DIALOG_OPEN: AtomicBool = AtomicBool::new(false);

struct DialogGuard;

impl DialogGuard {
    fn try_acquire() -> Option<Self> {
        DIALOG_OPEN
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for DialogGuard {
    fn drop(&mut self) {
        DIALOG_OPEN.store(false, Ordering::SeqCst);
    }
}

/// Applies native Windows 11 rounded corners (`DWMWCP_ROUND`) and theme-matched
/// `1px` DWM frame border color. Returns `true` when native rounding is active
/// so the frontend can drop its square CSS outer border (preventing corner clipping).
#[cfg(windows)]
pub fn apply_dwm_frame(hwnd: isize, is_dark: bool, small_radius: bool) -> bool {
    use core::ffi::c_void;
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;
    const DWMWCP_ROUNDSMALL: u32 = 3;

    if hwnd == 0 {
        return false;
    }
    let h = hwnd as *mut c_void;
    unsafe {
        let dark_val: i32 = if is_dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let pref: u32 = if small_radius {
            DWMWCP_ROUNDSMALL
        } else {
            DWMWCP_ROUND
        };
        let hr = DwmSetWindowAttribute(
            h,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        // COLORREF is 0x00BBGGRR: dark #35353B, light #CFCBC0
        let border: u32 = if is_dark { 0x003B_3535 } else { 0x00C0_CBCF };
        let _ = DwmSetWindowAttribute(
            h,
            DWMWA_BORDER_COLOR,
            &border as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        hr == 0
    }
}

#[cfg(not(windows))]
pub fn apply_dwm_frame(_hwnd: isize, _is_dark: bool, _small_radius: bool) -> bool {
    false
}

pub fn normalize_locale(raw: &str) -> &'static str {
    crate::i18n::DesktopLocale::from_raw(raw).code()
}

pub fn context_menu_verb(locale: &str) -> &'static str {
    crate::i18n::context_menu_verb(locale)
}

pub fn format_shell_command(exe_path: &str, is_dir: bool) -> String {
    let safe_exe = exe_path.trim_end_matches('\\').replace('"', "");
    if is_dir {
        // Append `\.` so a trailing backslash (e.g. `D:\`) cannot escape the closing quote.
        format!("\"{safe_exe}\" --send \"%1\\.\"")
    } else {
        format!("\"{safe_exe}\" --send \"%1\"")
    }
}

#[cfg(windows)]
unsafe fn open_clipboard_with_retry() -> bool {
    use windows_sys::Win32::System::DataExchange::OpenClipboard;
    for attempt in 0..8 {
        if OpenClipboard(std::ptr::null_mut()) != 0 {
            return true;
        }
        if attempt < 7 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    false
}

/// Reads plain UTF-16 text from the Windows clipboard (`CF_UNICODETEXT`).
#[cfg(windows)]
pub fn read_clipboard_text() -> Result<String, String> {
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if !open_clipboard_with_retry() {
            return Err("Failed to open clipboard".into());
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            CloseClipboard();
            return Err("Clipboard does not contain text".into());
        }
        let byte_size = GlobalSize(handle);
        if byte_size < 2 {
            CloseClipboard();
            return Ok(String::new());
        }
        let max_u16 = (byte_size / std::mem::size_of::<u16>()).min(MAX_CLIPBOARD_U16);
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() {
            CloseClipboard();
            return Err("Failed to lock clipboard memory".into());
        }
        let mut len = 0usize;
        while len < max_u16 && *ptr.add(len) != 0 {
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
        CloseClipboard, EmptyClipboard, SetClipboardData,
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };

    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| "Clipboard text is too large".to_string())?;

    unsafe {
        if !open_clipboard_with_retry() {
            return Err("Failed to open clipboard".into());
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            return Err("Failed to clear clipboard".into());
        }
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            CloseClipboard();
            return Err("Failed to allocate clipboard memory".into());
        }
        let dst = GlobalLock(mem) as *mut u16;
        if dst.is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return Err("Failed to lock clipboard memory".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(mem);
        let res = SetClipboardData(CF_UNICODETEXT, mem);
        if res.is_null() {
            // Ownership stays with caller when SetClipboardData fails.
            GlobalFree(mem);
            CloseClipboard();
            return Err("Failed to write clipboard data".into());
        }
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
fn register_shell_verb(
    base_key: &str,
    exe_path: &str,
    is_dir: bool,
    verb: &str,
) -> Result<(), String> {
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
        reg_set_sz(hkey, None, verb)?;
        reg_set_sz(hkey, Some("MUIVerb"), verb)?;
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
    let res2 = reg_set_sz(hcmd, None, &format_shell_command(exe_path, is_dir));
    unsafe { RegCloseKey(hcmd) };
    res2
}

#[cfg(windows)]
pub fn refresh_auto_start_if_enabled() {
    if is_auto_start_enabled() {
        let _ = set_auto_start_enabled(true);
    }
}

#[cfg(not(windows))]
pub fn refresh_auto_start_if_enabled() {}

#[cfg(windows)]
pub fn is_context_menu_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY_CURRENT_USER, KEY_READ};
    for key in [CTX_FILE_KEY, CTX_DIR_KEY] {
        let sub = to_wide(key);
        let mut hkey = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc != 0 {
            return false;
        }
        unsafe { RegCloseKey(hkey) };
    }
    true
}

#[cfg(windows)]
pub fn set_context_menu_enabled(enabled: bool, locale: &str) -> Result<bool, String> {
    use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let exe_str = exe.display().to_string();
        let verb = context_menu_verb(locale);
        register_shell_verb(CTX_FILE_KEY, &exe_str, false, verb)?;
        register_shell_verb(CTX_DIR_KEY, &exe_str, true, verb)?;
        Ok(true)
    } else {
        for key in [CTX_FILE_KEY, CTX_DIR_KEY] {
            let sub = to_wide(key);
            let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, sub.as_ptr()) };
            if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
                return Err(format!("RegDeleteTreeW({key}) failed: {rc}"));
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
pub fn set_context_menu_enabled(_enabled: bool, _locale: &str) -> Result<bool, String> {
    Ok(false)
}

// ---------- Native Win32 Multi-File & Folder Pickers (dedicated STA thread) ----------

#[cfg(windows)]
const HR_ERROR_CANCELLED: i32 = 0x8007_04C7u32 as i32;

#[cfg(windows)]
fn run_on_sta_thread<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    std::thread::spawn(move || {
        use windows_sys::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
        };
        let com_rc = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if com_rc < 0 {
            return Err(format!("COM STA init failed: 0x{:08X}", com_rc as u32));
        }
        let res = f();
        unsafe { CoUninitialize() };
        res
    })
    .join()
    .map_err(|_| "File dialog thread exited unexpectedly".to_string())?
}

#[cfg(windows)]
fn pick_files_modern(owner_hwnd: Option<isize>, title: &str) -> Result<Result<Vec<String>, String>, ()> {
    use core::ffi::c_void;
    use windows_sys::core::{GUID, HRESULT};
    use windows_sys::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows_sys::Win32::UI::Shell::{
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
        FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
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

    #[repr(C)]
    struct ComObj {
        vtbl: *const *const c_void,
    }

    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type ShowFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
    type SetOptionsFn = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
    type GetOptionsFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
    type SetTitleFn = unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT;
    type GetResultsFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT;
    type GetCountFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
    type GetItemAtFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT;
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
        let set_title: SetTitleFn = std::mem::transmute(*vtbl.add(17));
        let get_results: GetResultsFn = std::mem::transmute(*vtbl.add(27));

        let mut opts: u32 = 0;
        let opt_hr = get_options(dlg_raw, &mut opts);
        if opt_hr < 0 {
            release(dlg_raw);
            return Ok(Err(format!("GetOptions failed: 0x{:08X}", opt_hr as u32)));
        }
        let set_hr = set_options(
            dlg_raw,
            opts | FOS_ALLOWMULTISELECT
                | FOS_FORCEFILESYSTEM
                | FOS_NOCHANGEDIR
                | FOS_FILEMUSTEXIST
                | FOS_PATHMUSTEXIST,
        );
        if set_hr < 0 {
            release(dlg_raw);
            return Ok(Err(format!("SetOptions failed: 0x{:08X}", set_hr as u32)));
        }

        let title_w = to_wide(title);
        let _ = set_title(dlg_raw, title_w.as_ptr());

        let show_hr = show(dlg_raw, owner_hwnd.unwrap_or(0) as *mut c_void);
        if show_hr < 0 {
            release(dlg_raw);
            if show_hr == HR_ERROR_CANCELLED {
                return Ok(Ok(Vec::new()));
            }
            return Ok(Err(format!("Dialog failed: 0x{:08X}", show_hr as u32)));
        }

        let mut arr_raw: *mut c_void = std::ptr::null_mut();
        let res_hr = get_results(dlg_raw, &mut arr_raw);
        let out = if res_hr >= 0 && !arr_raw.is_null() {
            let av = (*(arr_raw as *const ComObj)).vtbl;
            let a_release: ReleaseFn = std::mem::transmute(*av.add(2));
            let get_count: GetCountFn = std::mem::transmute(*av.add(7));
            let get_item_at: GetItemAtFn = std::mem::transmute(*av.add(8));
            let mut count: u32 = 0;
            let mut picked = Vec::new();
            let mut err_msg: Option<String> = None;
            let cnt_hr = get_count(arr_raw, &mut count);
            if cnt_hr < 0 {
                err_msg = Some(format!("GetCount failed: 0x{:08X}", cnt_hr as u32));
            } else {
                for i in 0..count {
                    let mut item_raw: *mut c_void = std::ptr::null_mut();
                    let item_hr = get_item_at(arr_raw, i, &mut item_raw);
                    if item_hr < 0 || item_raw.is_null() {
                        err_msg = Some(format!("GetItemAt({i}) failed: 0x{:08X}", item_hr as u32));
                        break;
                    }
                    let iv = (*(item_raw as *const ComObj)).vtbl;
                    let i_release: ReleaseFn = std::mem::transmute(*iv.add(2));
                    let get_display_name: GetDisplayNameFn = std::mem::transmute(*iv.add(5));
                    let mut path_ptr: *mut u16 = std::ptr::null_mut();
                    let dn_hr = get_display_name(item_raw, SIGDN_FILESYSPATH, &mut path_ptr);
                    if dn_hr < 0 || path_ptr.is_null() {
                        i_release(item_raw);
                        err_msg = Some(format!("GetDisplayName({i}) failed: 0x{:08X}", dn_hr as u32));
                        break;
                    }
                    let mut len = 0usize;
                    while *path_ptr.add(len) != 0 {
                        len += 1;
                    }
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(path_ptr, len));
                    CoTaskMemFree(path_ptr as *const c_void);
                    picked.push(s);
                    i_release(item_raw);
                }
            }
            a_release(arr_raw);
            match err_msg {
                Some(msg) => Err(msg),
                None => Ok(picked),
            }
        } else {
            Err(format!("GetResults failed: 0x{:08X}", res_hr as u32))
        };

        release(dlg_raw);
        Ok(out)
    }
}

#[cfg(windows)]
pub fn pick_files_dialog(
    owner_hwnd: Option<isize>,
    title: &str,
    filter_label: &str,
) -> Result<Vec<String>, String> {
    let Some(dialog_guard) = DialogGuard::try_acquire() else {
        return Ok(Vec::new());
    };
    let title_owned = title.to_string();
    let filter_owned = filter_label.to_string();
    run_on_sta_thread(move || {
        let _guard = dialog_guard;
        match pick_files_modern(owner_hwnd, &title_owned) {
            Ok(res) => return res,
            Err(()) => {}
        }

        use windows_sys::Win32::UI::Controls::Dialogs::{
            CommDlgExtendedError, GetOpenFileNameW, OPENFILENAMEW, OFN_ALLOWMULTISELECT,
            OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        };
        const FNERR_BUFFERTOOSMALL: u32 = 0x3003;

        // Fallback wide buffer (65,536 UTF-16 code units = 128 KiB).
        let mut buf = vec![0u16; 65536];
        let filter = to_wide(&format!("{filter_owned} (*.*)\0*.*\0"));
        let title = to_wide(&title_owned);

        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner_hwnd.unwrap_or(0) as *mut _;
        ofn.lpstrFilter = filter.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_EXPLORER
            | OFN_ALLOWMULTISELECT
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR;

        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            let err = unsafe { CommDlgExtendedError() };
            if err == 0 {
                return Ok(Vec::new());
            }
            if err == FNERR_BUFFERTOOSMALL {
                return Err(
                    "Too many files selected for the file picker buffer; send in smaller batches or drop the folder"
                        .into(),
                );
            }
            return Err(format!("Failed to open file picker (0x{err:04X})"));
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
    })
}

#[cfg(not(windows))]
pub fn pick_files_dialog(
    _owner_hwnd: Option<isize>,
    _title: &str,
    _filter_label: &str,
) -> Result<Vec<String>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
fn pick_folder_modern(
    owner_hwnd: Option<isize>,
    initial_dir: Option<&str>,
    title: &str,
) -> Result<Result<Option<String>, String>, ()> {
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
        let opt_hr = get_options(dlg_raw, &mut opts);
        if opt_hr < 0 {
            release(dlg_raw);
            return Ok(Err(format!("GetOptions failed: 0x{:08X}", opt_hr as u32)));
        }
        let set_hr = set_options(
            dlg_raw,
            opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR,
        );
        if set_hr < 0 {
            release(dlg_raw);
            return Ok(Err(format!("SetOptions failed: 0x{:08X}", set_hr as u32)));
        }

        let title_w = to_wide(title);
        let _ = set_title(dlg_raw, title_w.as_ptr());

        // Skip synchronous exists() probe for UNC network paths to avoid 20-30s offline hangs.
        if let Some(dir) = initial_dir.map(str::trim).filter(|s| !s.is_empty() && !s.starts_with("\\\\")) {
            let dir_path = Path::new(dir);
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
            if show_hr == HR_ERROR_CANCELLED {
                return Ok(Ok(None));
            }
            return Ok(Err(format!("Dialog failed: 0x{:08X}", show_hr as u32)));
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
                Ok(Some(s))
            } else {
                Ok(None)
            };
            i_release(item_raw);
            picked
        } else {
            Err(format!("GetResult failed: 0x{:08X}", res_hr as u32))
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
    let Some(dialog_guard) = DialogGuard::try_acquire() else {
        return Ok(None);
    };
    let init_owned = initial_dir.map(|s| s.to_string());
    let title_owned = title.to_string();
    run_on_sta_thread(move || {
        let _guard = dialog_guard;
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{
            SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
            BROWSEINFOW,
        };

        // Prefer modern Explorer-style IFileOpenDialog (address bar, Quick Access, search).
        match pick_folder_modern(owner_hwnd, init_owned.as_deref(), &title_owned) {
            Ok(picked) => picked,
            Err(()) => unsafe {
                // Fallback to legacy SHBrowseForFolderW only if IFileOpenDialog is unavailable.
                let title_w = to_wide(&title_owned);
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
            },
        }
    })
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

#[cfg(windows)]
fn strip_verbatim_prefix(path: &Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        // Only strip verbatim drive paths (e.g. C:\...), keep \\?\Volume{GUID}\ intact.
        let bytes = rest.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            std::path::PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    }
}

pub fn open_in_shell(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let shell_path = strip_verbatim_prefix(path);
        std::process::Command::new("explorer")
            .arg(shell_path)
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
        let target = if path.exists() {
            path.to_path_buf()
        } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
            return open_in_shell(parent);
        } else {
            return Err(format!("Path does not exist: {}", strip_verbatim_prefix(path).display()));
        };

        if !target.is_file() {
            return open_in_shell(&target);
        }

        // Strip `\\?\` verbatim prefix before calling Shell APIs (`ILCreateFromPathW` rejects it).
        let shell_target = strip_verbatim_prefix(&target);

        // Use SHOpenFolderAndSelectItems instead of `explorer /select,` to handle
        // spaces, commas, quotes, and Unicode paths reliably and reuse open windows.
        run_on_sta_thread(move || {
            use windows_sys::Win32::UI::Shell::{
                ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
            };
            let wide = to_wide(&shell_target.display().to_string());
            unsafe {
                let pidl = ILCreateFromPathW(wide.as_ptr());
                if pidl.is_null() {
                    return Err(format!("Failed to locate file: {}", shell_target.display()));
                }
                let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                ILFree(pidl);
                if hr < 0 {
                    return Err(format!("Failed to open Explorer (0x{:08X})", hr as u32));
                }
            }
            Ok(())
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}
