//! Native Win32 modal Settings dialog built from an in-memory `DLGTEMPLATE`.
//!
//! Avoids pulling in any external GUI framework so `onedrive_fast.wfx64` stays
//! small, loads instantaneously inside Total Commander, and opens centered over
//! TC's main window.

#[cfg(windows)]
use crate::config::Settings;

#[cfg(windows)]
mod win {
    use super::Settings;
    use crate::config;
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr, sync::Mutex};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            BS_AUTOCHECKBOX, DS_CENTER, DS_MODALFRAME, DS_SETFONT, DialogBoxIndirectParamW,
            ES_AUTOHSCROLL, EndDialog, GetDlgItemTextW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK,
            MessageBoxW, SendDlgItemMessageW, SetDlgItemTextW, WM_CLOSE, WM_COMMAND,
            WM_INITDIALOG, WS_BORDER, WS_CAPTION, WS_CHILD, WS_POPUP, WS_SYSMENU, WS_TABSTOP,
            WS_VISIBLE,
        },
    };

    const ID_OK: u16 = 1;
    const ID_CANCEL: u16 = 2;
    const ID_RESUME: u16 = 1001;
    const ID_THREADS: u16 = 1002;
    const ID_DL_CHUNK: u16 = 1003;
    const ID_UL_CHUNK: u16 = 1004;
    const ID_PROXY: u16 = 1005;
    const ID_CLIENT_ID: u16 = 1006;

    const CLASS_BUTTON: u16 = 0x0080;
    const CLASS_EDIT: u16 = 0x0081;
    const CLASS_STATIC: u16 = 0x0082;
    const BS_DEFPUSHBUTTON_U32: u32 = 0x0001;
    const BM_GETCHECK: u32 = 0x00F0;
    const BM_SETCHECK: u32 = 0x00F1;
    const BST_UNCHECKED: usize = 0;
    const BST_CHECKED: usize = 1;

    static ACTIVE_SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);
    static SAVED_FLAG: Mutex<bool> = Mutex::new(false);

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn push_u32(buf: &mut Vec<u16>, v: u32) {
        buf.push((v & 0xFFFF) as u16);
        buf.push((v >> 16) as u16);
    }

    fn align_dword(buf: &mut Vec<u16>) {
        if !buf.len().is_multiple_of(2) {
            buf.push(0);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_item(
        buf: &mut Vec<u16>,
        item_count: &mut u16,
        style: u32,
        x: i16,
        y: i16,
        cx: i16,
        cy: i16,
        id: u16,
        class_atom: u16,
        text: &str,
    ) {
        align_dword(buf);
        push_u32(buf, style | WS_CHILD | WS_VISIBLE);
        push_u32(buf, 0); // dwExtendedStyle
        buf.push(x as u16);
        buf.push(y as u16);
        buf.push(cx as u16);
        buf.push(cy as u16);
        buf.push(id);
        buf.push(0xFFFF);
        buf.push(class_atom);
        buf.extend_from_slice(&to_wide(text));
        buf.push(0); // extra creation data length
        *item_count += 1;
    }

    fn build_template() -> Vec<u32> {
        let mut buf = Vec::with_capacity(1024);
        let style = WS_POPUP
            | WS_CAPTION
            | WS_SYSMENU
            | WS_VISIBLE
            | DS_MODALFRAME as u32
            | DS_CENTER as u32
            | DS_SETFONT as u32;
        push_u32(&mut buf, style);
        push_u32(&mut buf, 0); // dwExtendedStyle
        let count_idx = buf.len();
        buf.push(0); // cdit (patched automatically after all push_item calls)
        buf.push(0); // x
        buf.push(0); // y
        buf.push(300); // width in dialog units
        buf.push(172); // height in dialog units
        buf.push(0); // menu
        buf.push(0); // window class
        buf.extend_from_slice(&to_wide("OneDrive Fast 设置 (Settings)"));
        buf.push(9); // font size
        buf.extend_from_slice(&to_wide("Segoe UI"));

        let mut item_count = 0u16;
        push_item(
            &mut buf,
            &mut item_count,
            BS_AUTOCHECKBOX as u32 | WS_TABSTOP,
            12,
            12,
            276,
            14,
            ID_RESUME,
            CLASS_BUTTON,
            "启用断点续传 (下载 .odpart / 大文件上传会话续传)",
        );

        push_item(
            &mut buf,
            &mut item_count,
            0,
            12,
            36,
            130,
            12,
            2001,
            CLASS_STATIC,
            "下载并发线程数 (1 - 16):",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            150,
            34,
            56,
            14,
            ID_THREADS,
            CLASS_EDIT,
            "",
        );

        push_item(
            &mut buf,
            &mut item_count,
            0,
            12,
            58,
            130,
            12,
            2002,
            CLASS_STATIC,
            "下载分块大小 (MiB, 1 - 32):",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            150,
            56,
            56,
            14,
            ID_DL_CHUNK,
            CLASS_EDIT,
            "",
        );

        push_item(
            &mut buf,
            &mut item_count,
            0,
            12,
            80,
            130,
            12,
            2003,
            CLASS_STATIC,
            "上传分片大小 (MiB, 4 - 60):",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            150,
            78,
            56,
            14,
            ID_UL_CHUNK,
            CLASS_EDIT,
            "",
        );

        push_item(
            &mut buf,
            &mut item_count,
            0,
            12,
            102,
            130,
            12,
            2004,
            CLASS_STATIC,
            "HTTP/HTTPS 代理 (留空直连):",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            150,
            100,
            138,
            14,
            ID_PROXY,
            CLASS_EDIT,
            "",
        );

        push_item(
            &mut buf,
            &mut item_count,
            0,
            12,
            124,
            130,
            12,
            2005,
            CLASS_STATIC,
            "OAuth Client ID:",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            150,
            122,
            138,
            14,
            ID_CLIENT_ID,
            CLASS_EDIT,
            "",
        );

        push_item(
            &mut buf,
            &mut item_count,
            BS_DEFPUSHBUTTON_U32 | WS_TABSTOP,
            174,
            148,
            54,
            16,
            ID_OK,
            CLASS_BUTTON,
            "保存",
        );
        push_item(
            &mut buf,
            &mut item_count,
            WS_TABSTOP,
            234,
            148,
            54,
            16,
            ID_CANCEL,
            CLASS_BUTTON,
            "取消",
        );

        buf[count_idx] = item_count;
        align_dword(&mut buf);
        // Pack into Vec<u32> to guarantee 4-byte DWORD alignment required by DialogBoxIndirectParamW.
        buf.as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u32::from(lo) | (u32::from(hi) << 16))
            .collect()
    }

    fn read_dlg_text(hwnd: HWND, id: u16) -> String {
        let mut buf = [0u16; 512];
        let len = unsafe { GetDlgItemTextW(hwnd, id as i32, buf.as_mut_ptr(), buf.len() as i32) };
        if len == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }

    unsafe extern "system" fn dlg_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> isize {
        match msg {
            WM_INITDIALOG => {
                let s = ACTIVE_SETTINGS
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_default();
                unsafe {
                    SendDlgItemMessageW(
                        hwnd,
                        ID_RESUME as i32,
                        BM_SETCHECK,
                        if s.resume_enabled {
                            BST_CHECKED
                        } else {
                            BST_UNCHECKED
                        },
                        0,
                    );
                    SetDlgItemTextW(hwnd, ID_THREADS as i32, to_wide(&s.download_threads.to_string()).as_ptr());
                    SetDlgItemTextW(hwnd, ID_DL_CHUNK as i32, to_wide(&s.download_chunk_mb.to_string()).as_ptr());
                    SetDlgItemTextW(hwnd, ID_UL_CHUNK as i32, to_wide(&s.upload_chunk_mb.to_string()).as_ptr());
                    SetDlgItemTextW(hwnd, ID_PROXY as i32, to_wide(&s.proxy_url).as_ptr());
                    SetDlgItemTextW(hwnd, ID_CLIENT_ID as i32, to_wide(&s.client_id).as_ptr());
                }
                1
            }
            WM_COMMAND => {
                let cmd = (wparam & 0xFFFF) as u16;
                if cmd == ID_OK {
                    let check_state =
                        unsafe { SendDlgItemMessageW(hwnd, ID_RESUME as i32, BM_GETCHECK, 0, 0) };
                    let resume = (check_state as usize) == BST_CHECKED;
                    let threads = read_dlg_text(hwnd, ID_THREADS).trim().parse::<u8>().unwrap_or(6);
                    let dl_chunk = read_dlg_text(hwnd, ID_DL_CHUNK).trim().parse::<u8>().unwrap_or(4);
                    let ul_chunk = read_dlg_text(hwnd, ID_UL_CHUNK).trim().parse::<u8>().unwrap_or(10);
                    let proxy_url = read_dlg_text(hwnd, ID_PROXY);
                    let client_id = read_dlg_text(hwnd, ID_CLIENT_ID);

                    let updated = Settings {
                        resume_enabled: resume,
                        download_threads: threads,
                        download_chunk_mb: dl_chunk,
                        upload_chunk_mb: ul_chunk,
                        proxy_url,
                        client_id,
                    }
                    .normalized();
                    let _ = config::save_settings(&updated);
                    *ACTIVE_SETTINGS.lock().unwrap() = Some(updated);
                    *SAVED_FLAG.lock().unwrap() = true;
                    unsafe {
                        EndDialog(hwnd, ID_OK as isize);
                    }
                    1
                } else if cmd == ID_CANCEL {
                    unsafe {
                        EndDialog(hwnd, ID_CANCEL as isize);
                    }
                    1
                } else {
                    0
                }
            }
            WM_CLOSE => {
                unsafe {
                    EndDialog(hwnd, ID_CANCEL as isize);
                }
                1
            }
            _ => 0,
        }
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn show_settings_dialog(parent: HWND) -> bool {
        let current = config::load_settings();
        *ACTIVE_SETTINGS.lock().unwrap() = Some(current);
        *SAVED_FLAG.lock().unwrap() = false;
        let template = build_template();
        let hinst = unsafe { GetModuleHandleW(ptr::null()) };
        unsafe {
            DialogBoxIndirectParamW(
                hinst,
                template.as_ptr().cast(),
                parent,
                Some(dlg_proc),
                0,
            );
        }
        *SAVED_FLAG.lock().unwrap()
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn message_box(parent: HWND, title: &str, text: &str, is_error: bool) {
        let t = to_wide(title);
        let m = to_wide(text);
        let flags = MB_OK | if is_error { MB_ICONERROR } else { MB_ICONINFORMATION };
        unsafe {
            MessageBoxW(parent, m.as_ptr(), t.as_ptr(), flags);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dialog_template_has_visible_flag_and_exact_item_count() {
            let tpl = build_template();
            assert!((tpl[0] & WS_VISIBLE) != 0, "DLGTEMPLATE must include WS_VISIBLE");
            let cdit = (tpl[2] & 0xFFFF) as u16;
            assert_eq!(cdit, 13, "DLGTEMPLATE item count must match actual controls");
        }
    }
}

#[cfg(windows)]
pub use win::{message_box, show_settings_dialog};

#[cfg(not(windows))]
pub fn show_settings_dialog(_parent: *mut core::ffi::c_void) -> bool {
    let _ = crate::config::load_settings();
    false
}

#[cfg(not(windows))]
pub fn message_box(_parent: *mut core::ffi::c_void, _title: &str, _text: &str, _is_error: bool) {}
