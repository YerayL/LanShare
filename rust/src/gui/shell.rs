//! Native shell integration. All calls run on the window's STA thread.
use std::ffi::{c_void, OsString};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::{self, null, null_mut};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{GlobalFree, HWND, POINT};
use windows_sys::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Shell::{
    DragFinish, DragQueryFileW, FileOpenDialog, Shell_NotifyIconW, FOS_DONTADDTORECENT,
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
    HDROP, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    SIGDN_FILESYSPATH,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
    TrackPopupMenu, HICON, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_NULL,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// windows-sys supplies the shell constants but omits COM method bindings. These
// are prefixes of the SDK's IFileOpenDialogVtbl and IShellItemVtbl (ShObjIdl_core.h).
type Raw = *mut c_void;
const IID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
#[repr(C)]
struct UnknownVtbl {
    _query_interface_add_ref: [Raw; 2],
    release: unsafe extern "system" fn(Raw) -> u32,
}
#[repr(C)]
struct DialogVtbl {
    _unknown: UnknownVtbl,
    show: unsafe extern "system" fn(Raw, HWND) -> HRESULT,
    _file_types_and_events: [Raw; 5],
    set_options: unsafe extern "system" fn(Raw, u32) -> HRESULT,
    get_options: unsafe extern "system" fn(Raw, *mut u32) -> HRESULT,
    _folders_and_file_name: [Raw; 6],
    set_title: unsafe extern "system" fn(Raw, *const u16) -> HRESULT,
    _labels: [Raw; 2],
    get_result: unsafe extern "system" fn(Raw, *mut Raw) -> HRESULT,
}
#[repr(C)]
struct ItemVtbl {
    _unknown: UnknownVtbl,
    _bind_and_parent: [Raw; 2],
    get_display_name: unsafe extern "system" fn(Raw, i32, *mut *mut u16) -> HRESULT,
}

/// Owns one reference returned by CoCreateInstance or IFileDialog::GetResult.
struct ComObject(Raw);

impl ComObject {
    unsafe fn vtable<T>(&self) -> &T {
        &**self.0.cast::<*const T>()
    }
}

impl Drop for ComObject {
    fn drop(&mut self) {
        unsafe { (self.vtable::<UnknownVtbl>().release)(self.0) };
    }
}

/// The owner must be a live window on a thread initialized with OleInitialize.
pub unsafe fn pick(owner: HWND, folder: bool) -> Option<PathBuf> {
    let mut ptr = null_mut();
    if CoCreateInstance(
        &FileOpenDialog,
        null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_FILE_OPEN_DIALOG,
        &mut ptr,
    ) < 0
        || ptr.is_null()
    {
        return None;
    }
    let dialog = ComObject(ptr);
    let v = dialog.vtable::<DialogVtbl>();
    let mut flags = 0;
    if (v.get_options)(ptr, &mut flags) < 0 {
        return None;
    }
    flags |= FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_PATHMUSTEXIST | FOS_DONTADDTORECENT;
    flags |= if folder {
        FOS_PICKFOLDERS
    } else {
        FOS_FILEMUSTEXIST
    };
    let title = wide(if folder {
        "选择要共享的文件夹"
    } else {
        "选择要共享的文件"
    });
    (v.set_title)(ptr, title.as_ptr());
    if (v.set_options)(ptr, flags) < 0 || (v.show)(ptr, owner) < 0 {
        return None;
    }

    let mut item = null_mut();
    if (v.get_result)(ptr, &mut item) < 0 || item.is_null() {
        return None;
    }
    let result = ComObject(item);
    let mut path = null_mut();
    if (result.vtable::<ItemVtbl>().get_display_name)(item, SIGDN_FILESYSPATH, &mut path) < 0
        || path.is_null()
    {
        return None;
    }
    // GetDisplayName returns a CoTaskMem-allocated, NUL-terminated UTF-16 path.
    let mut len = 0;
    while *path.add(len) != 0 {
        len += 1;
    }
    let value = OsString::from_wide(std::slice::from_raw_parts(path, len));
    CoTaskMemFree(path.cast());
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// Consumes the HDROP from WM_DROPFILES even when multiple items were dropped.
pub unsafe fn dropped(drop: HDROP) -> Option<PathBuf> {
    if drop.is_null() {
        return None;
    }
    let mut path = None;
    if DragQueryFileW(drop, u32::MAX, null_mut(), 0) == 1 {
        let len = DragQueryFileW(drop, 0, null_mut(), 0);
        if len > 0 && len <= 32767 {
            let mut buf = vec![0; len as usize + 1];
            if DragQueryFileW(drop, 0, buf.as_mut_ptr(), len + 1) == len {
                path = Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
            }
        }
    }
    DragFinish(drop);
    path
}

pub unsafe fn copy(owner: HWND, text: &str) -> bool {
    if owner.is_null() || text.contains('\0') {
        return false;
    }
    let utf16 = wide(text);
    let memory = GlobalAlloc(GMEM_MOVEABLE, utf16.len() * size_of::<u16>());
    if memory.is_null() {
        return false;
    }
    let dest = GlobalLock(memory).cast::<u16>();
    if dest.is_null() {
        GlobalFree(memory);
        return false;
    }
    ptr::copy_nonoverlapping(utf16.as_ptr(), dest, utf16.len());
    GlobalUnlock(memory);
    let mut copied = false;
    if OpenClipboard(owner) != 0 {
        copied =
            EmptyClipboard() != 0 && !SetClipboardData(CF_UNICODETEXT.into(), memory).is_null();
        CloseClipboard();
    }
    // SetClipboardData transfers ownership to Windows only on success.
    if !copied {
        GlobalFree(memory);
    }
    copied
}

fn tray_data(owner: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: owner,
        uID: 1,
        ..unsafe { zeroed() }
    }
}

pub unsafe fn tray(owner: HWND, icon: HICON, active: bool, add: bool) -> bool {
    let mut info = tray_data(owner);
    info.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    info.uCallbackMessage = WM_APP + 3;
    info.hIcon = icon;
    let text = if active {
        "LanShare · 共享中"
    } else {
        "LanShare · 未共享"
    };
    let mut tip = [0; 128];
    for (unit, ch) in tip.iter_mut().zip(text.encode_utf16()) {
        *unit = ch;
    }
    info.szTip = tip;
    // Explorer can restart while the app is minimized. Restore a missing icon.
    let op = if add { NIM_ADD } else { NIM_MODIFY };
    Shell_NotifyIconW(op, &info) != 0 || (!add && Shell_NotifyIconW(NIM_ADD, &info) != 0)
}

pub unsafe fn remove_tray(owner: HWND) {
    Shell_NotifyIconW(NIM_DELETE, &tray_data(owner));
}

pub unsafe fn tray_menu(owner: HWND, active: bool) -> u32 {
    let mut point = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut point) == 0 {
        return 0;
    }
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return 0;
    }
    AppendMenuW(menu, MF_STRING, 1, wide("显示主窗口").as_ptr());
    if active {
        AppendMenuW(menu, MF_STRING, 2, wide("复制链接").as_ptr());
        AppendMenuW(menu, MF_STRING, 3, wide("停止共享").as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, 4, wide("退出").as_ptr());
    // For a notification icon, foreground activation and a trailing benign
    // message let clicks outside the menu dismiss it reliably.
    SetForegroundWindow(owner);
    let command = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        point.x,
        point.y,
        0,
        owner,
        null(),
    );
    PostMessageW(owner, WM_NULL, 0, 0);
    DestroyMenu(menu);
    command as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Shell::DROPFILES;

    // Construct the WM_DROPFILES payload in memory without touching the user's
    // clipboard or requiring the paths to exist.
    fn drop_names(names: &[&str]) -> Option<PathBuf> {
        let mut buf: Vec<u16> = names.iter().flat_map(|name| wide(name)).collect();
        buf.push(0);
        let offset = size_of::<DROPFILES>();
        unsafe {
            let mem = GlobalAlloc(GMEM_MOVEABLE, offset + buf.len() * size_of::<u16>());
            assert!(!mem.is_null());
            let header = GlobalLock(mem).cast::<DROPFILES>();
            assert!(!header.is_null());
            header.write(DROPFILES {
                pFiles: offset as u32,
                fWide: 1,
                ..zeroed()
            });
            ptr::copy_nonoverlapping(buf.as_ptr(), header.add(1).cast(), buf.len());
            GlobalUnlock(mem);
            dropped(mem)
        }
    }

    #[test]
    fn accepts_one_unicode_drop_without_choosing_among_multiple_items() {
        let path = r"D:\相册 📷\夏天 2026.jpg";
        assert_eq!(drop_names(&[path]), Some(PathBuf::from(path)));
        assert_eq!(drop_names(&[path, r"D:\其他"]), None);
    }
}
