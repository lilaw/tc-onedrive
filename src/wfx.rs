//! Total Commander WFX (File System Plugin) Unicode ABI bindings and exports.
//!
//! Exports both the required 4 ANSI stub symbols (`FsInit`, `FsFindFirst`,
//! `FsFindNext`, `FsFindClose`) so Total Commander recognizes the DLL as a
//! valid WFX plugin, and the full Unicode (`*W`) implementation.

#![allow(clippy::missing_safety_doc)]

use crate::{
    auth,
    config,
    download::{self, TransferOutcome},
    graph::{self, DriveItem, GraphClient},
    settings_ui, upload,
};
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    panic::catch_unwind,
    path::{Path, PathBuf},
    ptr,
    sync::{Mutex, OnceLock},
};

#[cfg(windows)]
type Hwnd = windows_sys::Win32::Foundation::HWND;
#[cfg(not(windows))]
type Hwnd = *mut c_void;

// Virtual items shown at the plugin root (`\\\OneDrive Fast\`).
const VIRTUAL_ADD_ACCOUNT: &str = "[+ 登录新账号]";
const VIRTUAL_SETTINGS: &str = "[⚙ 插件设置]";

// Exact return codes from Total Commander `fsplugin.h`.
const FS_FILE_OK: c_int = 0;
const FS_FILE_EXISTS: c_int = 1;
#[allow(dead_code)]
const FS_FILE_NOTFOUND: c_int = 2;
const FS_FILE_READERROR: c_int = 3;
const FS_FILE_WRITEERROR: c_int = 4;
const FS_FILE_USERABORT: c_int = 5;
const FS_FILE_NOTSUPPORTED: c_int = 6;

const FS_COPYFLAGS_OVERWRITE: c_int = 1;
const FS_COPYFLAGS_RESUME: c_int = 2;

const FS_EXEC_OK: c_int = 0;
const FS_EXEC_ERROR: c_int = 1;
const FS_EXEC_YOURSELF: c_int = -1;
const FS_EXEC_SYMLINK: c_int = -2;

// `FsGetBackgroundFlags`: support background download, upload, and user prompt (F5 -> F2).
const BG_DOWNLOAD: c_int = 1;
const BG_UPLOAD: c_int = 2;
const BG_ASK_USER: c_int = 4;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const ERROR_PATH_NOT_FOUND_U32: u32 = 3;
const ERROR_NO_MORE_FILES_U32: u32 = 18;
const MAX_PATH: usize = 260;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FileTime {
    pub dw_low_date_time: u32,
    pub dw_high_date_time: u32,
}

impl From<u64> for FileTime {
    fn from(ticks: u64) -> Self {
        Self {
            dw_low_date_time: (ticks & 0xFFFF_FFFF) as u32,
            dw_high_date_time: (ticks >> 32) as u32,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Win32FindDataW {
    pub dw_file_attributes: u32,
    pub ft_creation_time: FileTime,
    pub ft_last_access_time: FileTime,
    pub ft_last_write_time: FileTime,
    pub n_file_size_high: u32,
    pub n_file_size_low: u32,
    pub dw_reserved0: u32,
    pub dw_reserved1: u32,
    pub c_file_name: [u16; MAX_PATH],
    pub c_alternate_file_name: [u16; 14],
}

impl Default for Win32FindDataW {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RemoteInfoStruct {
    pub size_low: u32,
    pub size_high: u32,
    pub last_write_time: FileTime,
    pub attr: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FsDefaultParamStruct {
    pub size: c_int,
    pub plugin_interface_version_low: u32,
    pub plugin_interface_version_hi: u32,
    pub default_ini_name: [c_char; MAX_PATH],
}

type ProgressProcW = Option<unsafe extern "system" fn(c_int, *const u16, *const u16, c_int) -> c_int>;
type LogProcW = Option<unsafe extern "system" fn(c_int, c_int, *const u16)>;

struct PluginState {
    plugin_nr: c_int,
    progress_proc_w: ProgressProcW,
    log_proc_w: LogProcW,
}

fn plugin_state() -> &'static Mutex<PluginState> {
    static STATE: OnceLock<Mutex<PluginState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(PluginState {
            plugin_nr: 0,
            progress_proc_w: None,
            log_proc_w: None,
        })
    })
}

struct FindHandle {
    items: Vec<Win32FindDataW>,
    index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualPath {
    Root,
    AddAccount,
    Settings,
    AccountRoot(String),
    Remote { account: String, rel: String },
}

/// Parses a Total Commander WFX path such as `\`, `\user@outlook.com\视频\a.mp4`.
pub fn parse_virtual_path(raw: &str) -> VirtualPath {
    let trimmed = raw.trim_matches(['\\', '/']);
    if trimmed.is_empty() {
        return VirtualPath::Root;
    }
    if trimmed == VIRTUAL_ADD_ACCOUNT {
        return VirtualPath::AddAccount;
    }
    if trimmed == VIRTUAL_SETTINGS {
        return VirtualPath::Settings;
    }
    match trimmed.split_once(['\\', '/']) {
        None => VirtualPath::AccountRoot(trimmed.to_owned()),
        Some((account, rest)) => {
            let rel = rest.replace('\\', "/");
            if rel.is_empty() {
                VirtualPath::AccountRoot(account.to_owned())
            } else {
                VirtualPath::Remote {
                    account: account.to_owned(),
                    rel,
                }
            }
        }
    }
}

unsafe fn wstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while len < 32_768 && unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

fn write_wstr_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
    dst.fill(0);
    for (slot, unit) in dst.iter_mut().take(N.saturating_sub(1)).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

fn make_find_entry(name: &str, is_dir: bool, size: u64, mtime_ticks: u64) -> Win32FindDataW {
    let mut data = Win32FindDataW {
        dw_file_attributes: if is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        },
        ft_last_write_time: FileTime::from(mtime_ticks),
        ft_creation_time: FileTime::from(mtime_ticks),
        ft_last_access_time: FileTime::from(mtime_ticks),
        n_file_size_high: (size >> 32) as u32,
        n_file_size_low: (size & 0xFFFF_FFFF) as u32,
        ..Win32FindDataW::default()
    };
    write_wstr_fixed(&mut data.c_file_name, name);
    data
}

fn drive_item_to_find(item: &DriveItem) -> Win32FindDataW {
    let ticks = item
        .effective_last_modified()
        .map(graph::rfc3339_to_filetime)
        .unwrap_or(0);
    make_find_entry(
        &item.name,
        item.is_dir(),
        if item.is_dir() { 0 } else { item.effective_size() },
        ticks,
    )
}

fn report_progress(source: &str, target: &str, percent: i32) -> bool {
    let (nr, cb) = {
        let st = plugin_state().lock().unwrap();
        (st.plugin_nr, st.progress_proc_w)
    };
    let Some(func) = cb else {
        return true;
    };
    let src_w: Vec<u16> = source.encode_utf16().chain(std::iter::once(0)).collect();
    let dst_w: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe { func(nr, src_w.as_ptr(), dst_w.as_ptr(), percent.clamp(0, 100)) };
    res == 0
}

fn log_msg(msg: &str) {
    let (nr, cb) = {
        let st = plugin_state().lock().unwrap();
        (st.plugin_nr, st.log_proc_w)
    };
    if let Some(func) = cb {
        let w: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { func(nr, 1, w.as_ptr()) };
    }
}

fn invalid_handle() -> *mut c_void {
    (-1isize) as *mut c_void
}

fn set_win32_last_error(code: u32) {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::Foundation::SetLastError(code);
    }
    #[cfg(not(windows))]
    {
        let _ = code;
    }
}

// ============================================================================
// Required Total Commander WFX exports (ANSI stubs + full Unicode *W API)
// ============================================================================

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsGetDefRootName(def_root_name: *mut c_char, max_len: c_int) {
    let _ = catch_unwind(|| {
        if def_root_name.is_null() || max_len <= 1 {
            return;
        }
        let name = b"OneDrive Fast\0";
        let copy_len = name.len().min(max_len as usize);
        unsafe {
            ptr::copy_nonoverlapping(name.as_ptr().cast::<c_char>(), def_root_name, copy_len);
            *def_root_name.add(max_len as usize - 1) = 0;
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsSetDefaultParams(dps: *mut FsDefaultParamStruct) {
    let _ = catch_unwind(|| {
        if dps.is_null() {
            return;
        }
        let ini = unsafe { CStr::from_ptr((*dps).default_ini_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        if let Some(parent) = Path::new(&ini).parent()
            && !parent.as_os_str().is_empty()
        {
            config::set_data_dir(parent.join("tc_onedrive"));
        }
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsInit(
    plugin_nr: c_int,
    _progress_proc: *const c_void,
    _log_proc: *const c_void,
    _request_proc: *const c_void,
) -> c_int {
    plugin_state().lock().unwrap().plugin_nr = plugin_nr;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsInitW(
    plugin_nr: c_int,
    progress_proc_w: ProgressProcW,
    log_proc_w: LogProcW,
    _request_proc_w: *const c_void,
) -> c_int {
    let mut st = plugin_state().lock().unwrap();
    st.plugin_nr = plugin_nr;
    st.progress_proc_w = progress_proc_w;
    st.log_proc_w = log_proc_w;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsGetBackgroundFlags() -> c_int {
    BG_DOWNLOAD | BG_UPLOAD | BG_ASK_USER
}

// Required ANSI stubs so Total Commander recognizes this DLL as a valid WFX plugin.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsFindFirst(
    _path: *const c_char,
    _find_data: *mut c_void,
) -> *mut c_void {
    invalid_handle()
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsFindNext(_handle: *mut c_void, _find_data: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsFindClose(handle: *mut c_void) -> c_int {
    let _ = catch_unwind(|| {
        if !handle.is_null() && handle != invalid_handle() {
            unsafe {
                drop(Box::from_raw(handle.cast::<FindHandle>()));
            }
        }
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsFindFirstW(
    path: *const u16,
    find_data: *mut Win32FindDataW,
) -> *mut c_void {
    let res = catch_unwind(|| {
        if find_data.is_null() {
            return invalid_handle();
        }
        let raw_path = unsafe { wstr_to_string(path) };
        let items: Vec<Win32FindDataW> = match parse_virtual_path(&raw_path) {
            VirtualPath::Root => {
                let mut list = vec![
                    make_find_entry(VIRTUAL_ADD_ACCOUNT, false, 0, 0),
                    make_find_entry(VIRTUAL_SETTINGS, false, 0, 0),
                ];
                // Report saved accounts as connection entries (FILE_ATTRIBUTE_NORMAL, same as
                // Ghisler's official Cloud/SFTP plugins) so pressing Delete/F8 logs out via
                // FsDeleteFileW without TC recursively deleting cloud files, while Enter opens
                // the account folder via FS_EXEC_SYMLINK.
                for acc in auth::list_accounts() {
                    list.push(make_find_entry(&acc, false, 0, 0));
                }
                list
            }
            VirtualPath::AccountRoot(account) => {
                let settings = config::load_settings();
                match GraphClient::new(account, settings).and_then(|c| c.list_dir("", true)) {
                    Ok(entries) => entries.iter().map(drive_item_to_find).collect(),
                    Err(err) => {
                        log_msg(&format!("OneDrive list root error: {err:#}"));
                        set_win32_last_error(ERROR_PATH_NOT_FOUND_U32);
                        return invalid_handle();
                    }
                }
            }
            VirtualPath::Remote { account, rel } => {
                let settings = config::load_settings();
                match GraphClient::new(account, settings).and_then(|c| c.list_dir(&rel, true)) {
                    Ok(entries) => entries.iter().map(drive_item_to_find).collect(),
                    Err(err) => {
                        log_msg(&format!("OneDrive list error ({rel}): {err:#}"));
                        set_win32_last_error(ERROR_PATH_NOT_FOUND_U32);
                        return invalid_handle();
                    }
                }
            }
            VirtualPath::AddAccount | VirtualPath::Settings => Vec::new(),
        };
        if items.is_empty() {
            // Total Commander checks GetLastError() == ERROR_NO_MORE_FILES (18) to distinguish
            // a valid empty folder from a missing/unreachable folder.
            set_win32_last_error(ERROR_NO_MORE_FILES_U32);
            return invalid_handle();
        }
        unsafe {
            *find_data = items[0];
        }
        Box::into_raw(Box::new(FindHandle { items, index: 1 })).cast()
    });
    res.unwrap_or_else(|_| invalid_handle())
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsFindNextW(
    handle: *mut c_void,
    find_data: *mut Win32FindDataW,
) -> c_int {
    let res = catch_unwind(|| {
        if handle.is_null() || handle == invalid_handle() || find_data.is_null() {
            return 0;
        }
        let fh = unsafe { &mut *(handle.cast::<FindHandle>()) };
        if fh.index >= fh.items.len() {
            set_win32_last_error(ERROR_NO_MORE_FILES_U32);
            return 0;
        }
        unsafe {
            *find_data = fh.items[fh.index];
        }
        fh.index += 1;
        1
    });
    res.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsExecuteFileW(
    main_win: Hwnd,
    remote_name: *mut u16,
    verb: *const u16,
) -> c_int {
    let res = catch_unwind(|| {
        let raw_name = unsafe { wstr_to_string(remote_name) };
        let verb_s = unsafe { wstr_to_string(verb) }.to_ascii_lowercase();

        if verb_s == "properties" {
            settings_ui::show_settings_dialog(main_win);
            return FS_EXEC_OK;
        }

        match parse_virtual_path(&raw_name) {
            VirtualPath::AddAccount => {
                let settings = config::load_settings();
                match auth::browser_login(&settings) {
                    Ok(email) => {
                        // Return FS_EXEC_SYMLINK pointing to `\<email>\` so Total Commander
                        // immediately refreshes and enters the newly logged-in OneDrive account
                        // without requiring a manual Ctrl+R (same as Ghisler's Cloud Plugin).
                        if !remote_name.is_null() {
                            let target = format!("\\{email}\\");
                            let units: Vec<u16> = target
                                .encode_utf16()
                                .take(MAX_PATH.saturating_sub(1))
                                .chain(std::iter::once(0))
                                .collect();
                            unsafe {
                                ptr::copy_nonoverlapping(units.as_ptr(), remote_name, units.len());
                            }
                        }
                        FS_EXEC_SYMLINK
                    }
                    Err(err) => {
                        settings_ui::message_box(
                            main_win,
                            "OneDrive Fast 登录失败",
                            &format!("{err:#}"),
                            true,
                        );
                        FS_EXEC_ERROR
                    }
                }
            }
            VirtualPath::Settings => {
                settings_ui::show_settings_dialog(main_win);
                FS_EXEC_OK
            }
            VirtualPath::AccountRoot(account) if verb_s == "open" || verb_s.is_empty() => {
                if !remote_name.is_null() {
                    let target = format!("\\{account}\\");
                    let units: Vec<u16> = target
                        .encode_utf16()
                        .take(MAX_PATH.saturating_sub(1))
                        .chain(std::iter::once(0))
                        .collect();
                    unsafe {
                        ptr::copy_nonoverlapping(units.as_ptr(), remote_name, units.len());
                    }
                }
                FS_EXEC_SYMLINK
            }
            _ => FS_EXEC_YOURSELF,
        }
    });
    res.unwrap_or(FS_EXEC_ERROR)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsGetFileW(
    remote_name: *const u16,
    local_name: *mut u16,
    copy_flags: c_int,
    _remote_info: *const RemoteInfoStruct,
) -> c_int {
    let res = catch_unwind(|| {
        let remote = unsafe { wstr_to_string(remote_name) };
        let local = unsafe { wstr_to_string(local_name) };
        let local_path = PathBuf::from(&local);

        let VirtualPath::Remote { account, rel } = parse_virtual_path(&remote) else {
            return FS_FILE_READERROR;
        };

        if local_path.exists()
            && (copy_flags & FS_COPYFLAGS_OVERWRITE) == 0
            && (copy_flags & FS_COPYFLAGS_RESUME) == 0
        {
            return FS_FILE_EXISTS;
        }

        let settings = config::load_settings();
        let client = match GraphClient::new(account.clone(), settings.clone()) {
            Ok(c) => c,
            Err(e) => {
                log_msg(&format!("OneDrive client init error: {e:#}"));
                return FS_FILE_READERROR;
            }
        };
        let item = match client.get_item_by_path(&rel) {
            Ok(i) => i,
            Err(e) => {
                log_msg(&format!("OneDrive metadata error ({rel}): {e:#}"));
                return FS_FILE_READERROR;
            }
        };
        let Some(download_url) = item.download_url.clone() else {
            log_msg(&format!("OneDrive missing downloadUrl for {rel}"));
            return FS_FILE_READERROR;
        };
        let version_tag = item
            .ctag
            .clone()
            .or_else(|| item.etag.clone())
            .unwrap_or_default();
        let refresh_item_id = item.id.clone();
        let refresh_drive_id = item.drive_id().map(str::to_owned);
        let remote_mtime = item
            .effective_last_modified()
            .map(graph::rfc3339_to_filetime)
            .and_then(graph::filetime_to_system_time);
        let refresh_acc = account.clone();
        let refresh_settings = settings.clone();

        let outcome = download::download_file_mt(
            &client.http_transfer,
            &settings,
            &item.id,
            &version_tag,
            item.effective_size(),
            download_url,
            &local_path,
            move || {
                let c = GraphClient::new(refresh_acc.clone(), refresh_settings.clone())?;
                c.refresh_download_url(refresh_drive_id.as_deref(), &refresh_item_id)
            },
            |pct| report_progress(&remote, &local, pct),
        );

        match outcome {
            Ok(TransferOutcome::Ok) => {
                if let Some(mtime) = remote_mtime
                    && let Ok(f) = std::fs::File::options().write(true).open(&local_path)
                {
                    let _ = f.set_modified(mtime);
                }
                FS_FILE_OK
            }
            Ok(TransferOutcome::Aborted) => FS_FILE_USERABORT,
            Err(err) => {
                log_msg(&format!("OneDrive download error ({rel}): {err:#}"));
                FS_FILE_READERROR
            }
        }
    });
    res.unwrap_or(FS_FILE_READERROR)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsPutFileW(
    local_name: *const u16,
    remote_name: *mut u16,
    copy_flags: c_int,
) -> c_int {
    let res = catch_unwind(|| {
        let local = unsafe { wstr_to_string(local_name) };
        let remote = unsafe { wstr_to_string(remote_name) };
        let local_path = Path::new(&local);
        let VirtualPath::Remote { account, rel } = parse_virtual_path(&remote) else {
            return FS_FILE_WRITEERROR;
        };
        let settings = config::load_settings();
        let client = match GraphClient::new(account.clone(), settings.clone()) {
            Ok(c) => c,
            Err(e) => {
                log_msg(&format!("OneDrive client init error: {e:#}"));
                return FS_FILE_WRITEERROR;
            }
        };

        // Honor Total Commander's overwrite confirmation flow unless we are
        // resuming an already-started uploadSession for this exact local file.
        if (copy_flags & FS_COPYFLAGS_OVERWRITE) == 0
            && (copy_flags & FS_COPYFLAGS_RESUME) == 0
            && !upload::has_resumable_session(&account, &settings, local_path, &rel)
        {
            match client.item_exists(&rel) {
                Ok(true) => return FS_FILE_EXISTS,
                Ok(false) => {}
                Err(e) => {
                    log_msg(&format!("OneDrive existence check error ({rel}): {e:#}"));
                    return FS_FILE_WRITEERROR;
                }
            }
        }

        match upload::upload_file(&client, &settings, local_path, &rel, |pct| {
            report_progress(&local, &remote, pct)
        }) {
            Ok(TransferOutcome::Ok) => FS_FILE_OK,
            Ok(TransferOutcome::Aborted) => FS_FILE_USERABORT,
            Err(err) => {
                log_msg(&format!("OneDrive upload error ({rel}): {err:#}"));
                FS_FILE_WRITEERROR
            }
        }
    });
    res.unwrap_or(FS_FILE_WRITEERROR)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsMkDirW(path: *const u16) -> c_int {
    let res = catch_unwind(|| {
        let raw = unsafe { wstr_to_string(path) };
        let VirtualPath::Remote { account, rel } = parse_virtual_path(&raw) else {
            return 0;
        };
        let settings = config::load_settings();
        GraphClient::new(account, settings)
            .and_then(|c| c.create_folder(&rel))
            .is_ok() as c_int
    });
    res.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsDeleteFileW(remote_name: *const u16) -> c_int {
    let res = catch_unwind(|| {
        let raw = unsafe { wstr_to_string(remote_name) };
        match parse_virtual_path(&raw) {
            VirtualPath::AccountRoot(account) => {
                graph::invalidate_cache(&account);
                graph::clear_account_mounts(&account);
                auth::remove_account(&account).unwrap_or(false) as c_int
            }
            VirtualPath::Remote { account, rel } => {
                let settings = config::load_settings();
                GraphClient::new(account, settings)
                    .and_then(|c| c.delete_path(&rel))
                    .is_ok() as c_int
            }
            _ => 0,
        }
    });
    res.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsRemoveDirW(remote_name: *const u16) -> c_int {
    let res = catch_unwind(|| {
        let raw = unsafe { wstr_to_string(remote_name) };
        match parse_virtual_path(&raw) {
            VirtualPath::AccountRoot(account) => {
                graph::invalidate_cache(&account);
                graph::clear_account_mounts(&account);
                auth::remove_account(&account).unwrap_or(false) as c_int
            }
            VirtualPath::Remote { account, rel } => {
                let settings = config::load_settings();
                GraphClient::new(account, settings)
                    .and_then(|c| c.delete_path(&rel))
                    .is_ok() as c_int
            }
            _ => 0,
        }
    });
    res.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn FsRenMovFileW(
    old_name: *const u16,
    new_name: *const u16,
    r#move: c_int,
    over_write: c_int,
    _remote_info: *const RemoteInfoStruct,
) -> c_int {
    let res = catch_unwind(|| {
        if r#move == 0 {
            // Let Total Commander fall back to download + upload for remote-to-remote copies.
            return FS_FILE_NOTSUPPORTED;
        }
        let old_raw = unsafe { wstr_to_string(old_name) };
        let new_raw = unsafe { wstr_to_string(new_name) };
        match (parse_virtual_path(&old_raw), parse_virtual_path(&new_raw)) {
            (
                VirtualPath::Remote {
                    account: old_acc,
                    rel: old_rel,
                },
                VirtualPath::Remote {
                    account: new_acc,
                    rel: new_rel,
                },
            ) if old_acc == new_acc => {
                let settings = config::load_settings();
                let client = match GraphClient::new(old_acc, settings) {
                    Ok(c) => c,
                    Err(e) => {
                        log_msg(&format!("OneDrive client init error: {e:#}"));
                        return FS_FILE_WRITEERROR;
                    }
                };
                if over_write == 0
                    && old_rel != new_rel
                    && client.item_exists(&new_rel).unwrap_or(false)
                {
                    return FS_FILE_EXISTS;
                }
                match client.rename_or_move(&old_rel, &new_rel, over_write != 0) {
                    Ok(_) => FS_FILE_OK,
                    Err(e) => {
                        log_msg(&format!("OneDrive rename/move error: {e:#}"));
                        FS_FILE_WRITEERROR
                    }
                }
            }
            _ => FS_FILE_NOTSUPPORTED,
        }
    });
    res.unwrap_or(FS_FILE_WRITEERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_fsplugin_h_constants() {
        assert_eq!(FS_FILE_OK, 0);
        assert_eq!(FS_FILE_EXISTS, 1);
        assert_eq!(FS_FILE_NOTFOUND, 2);
        assert_eq!(FS_FILE_READERROR, 3);
        assert_eq!(FS_FILE_WRITEERROR, 4);
        assert_eq!(FS_FILE_USERABORT, 5);
        assert_eq!(FS_FILE_NOTSUPPORTED, 6);
    }

    #[test]
    fn parses_tc_virtual_paths() {
        assert_eq!(parse_virtual_path("\\"), VirtualPath::Root);
        assert_eq!(
            parse_virtual_path("\\[+ 登录新账号]"),
            VirtualPath::AddAccount
        );
        assert_eq!(parse_virtual_path("\\[⚙ 插件设置]"), VirtualPath::Settings);
        assert_eq!(
            parse_virtual_path("\\tablevars@outlook.com"),
            VirtualPath::AccountRoot("tablevars@outlook.com".into())
        );
        assert_eq!(
            parse_virtual_path("\\tablevars@outlook.com\\视频\\EP01.mp4"),
            VirtualPath::Remote {
                account: "tablevars@outlook.com".into(),
                rel: "视频/EP01.mp4".into(),
            }
        );
    }

    #[test]
    fn splits_large_file_sizes_into_high_low_dwords() {
        let size = (5u64 << 32) | 0x1234_5678u64;
        let entry = make_find_entry("movie.mkv", false, size, 0);
        assert_eq!(entry.n_file_size_high, 5);
        assert_eq!(entry.n_file_size_low, 0x1234_5678);
        assert_eq!(entry.dw_file_attributes, FILE_ATTRIBUTE_NORMAL);
    }
}
