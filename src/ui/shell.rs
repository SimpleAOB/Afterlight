//! Windows shell actions for a clip: play, show in Explorer, copy the file to
//! the clipboard (paste into Discord, Explorer...), move to the Recycle Bin,
//! the image picker for custom posters, and plain text on the clipboard.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn wide_list(paths: &[&Path]) -> Vec<u16> {
    let mut v = Vec::new();
    for p in paths {
        v.extend(p.as_os_str().encode_wide());
        v.push(0);
    }
    v.push(0);
    v
}

pub fn open(path: &Path) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

pub fn show_in_folder(path: &Path) {
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
}

/// Put the file itself on the clipboard (like Ctrl+C in Explorer).
pub fn copy_file(path: &Path) -> Result<(), String> {
    unsafe {
        let list = wide_list(&[path]);
        let header = std::mem::size_of::<DROPFILES>();
        let size = header + list.len() * 2;
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size).map_err(|e| e.to_string())?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return Err("Out of memory".into());
        }
        let df = p as *mut DROPFILES;
        (*df).pFiles = header as u32;
        (*df).fWide = true.into();
        std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, p.add(header), list.len() * 2);
        let _ = GlobalUnlock(h);
        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(Some(h));
            return Err("The clipboard is busy".into());
        }
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0)));
        let _ = CloseClipboard();
        if let Err(e) = r {
            let _ = GlobalFree(Some(h));
            return Err(e.to_string());
        }
        Ok(())
    }
}

/// Move files to the Recycle Bin (undoable from there).
pub fn recycle(paths: &[&Path]) -> Result<(), String> {
    let list = wide_list(paths);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(format!("Windows couldn't delete it (code {r})"));
    }
    Ok(())
}

/// The standard Open dialog, filtered to images.
pub fn pick_image() -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let filters = [COMDLG_FILTERSPEC { pszName: w!("Images"), pszSpec: w!("*.jpg;*.jpeg;*.png;*.webp;*.bmp") }];
        let _ = dlg.SetFileTypes(&filters);
        let _ = dlg.SetTitle(w!("Choose a poster image"));
        dlg.Show(None).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

/// Put text on the clipboard.
pub fn copy_text(text: &str) -> Result<(), String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, wide.len() * 2).map_err(|e| e.to_string())?;
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return Err("Out of memory".into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        let _ = GlobalUnlock(h);
        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(Some(h));
            return Err("The clipboard is busy".into());
        }
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(h.0)));
        let _ = CloseClipboard();
        if let Err(e) = r {
            let _ = GlobalFree(Some(h));
            return Err(e.to_string());
        }
        Ok(())
    }
}
