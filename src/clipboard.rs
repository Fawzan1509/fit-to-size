use anyhow::{bail, Context, Result};
use std::{fs, path::Path, ptr::null_mut, thread, time::Duration};
use windows_sys::Win32::{
    Foundation::{GlobalFree, POINT},
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT},
    },
    UI::Shell::DROPFILES,
};

const CF_HDROP: u32 = 15;

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Builds a `CF_HDROP` (`DROPFILES` + double-null-terminated UTF-16 path) buffer.
pub fn build_cf_hdrop_payload(path: &Path) -> Vec<u8> {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    let clean = s.trim_start_matches(r"\\?\");
    let wide: Vec<u16> = clean.encode_utf16().chain([0, 0]).collect();

    let header_size = std::mem::size_of::<DROPFILES>();
    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };

    let mut payload = Vec::with_capacity(header_size + wide.len() * 2);
    let header_bytes =
        unsafe { std::slice::from_raw_parts((&header as *const DROPFILES).cast::<u8>(), header_size) };
    payload.extend_from_slice(header_bytes);
    for unit in wide {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    payload
}

/// Copies a single file path onto the Windows clipboard as `CF_HDROP` so Ctrl+V pastes the file.
pub fn copy_file(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("Cannot copy missing file to clipboard: {}", path.display());
    }

    let payload = build_cf_hdrop_payload(path);
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, payload.len()) };
    if hmem.is_null() {
        bail!("GlobalAlloc failed while preparing clipboard file list");
    }

    let locked = unsafe { GlobalLock(hmem) };
    if locked.is_null() {
        unsafe { GlobalFree(hmem) };
        bail!("GlobalLock failed while preparing clipboard file list");
    }
    unsafe {
        std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
        let _ = GlobalUnlock(hmem);
    }

    let mut opened = false;
    for _ in 0..5 {
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if !opened {
        unsafe { GlobalFree(hmem) };
        bail!("Could not open Windows clipboard (in use by another application)");
    }
    let _guard = ClipboardGuard;

    if unsafe { EmptyClipboard() } == 0 {
        unsafe { GlobalFree(hmem) };
        bail!("EmptyClipboard failed");
    }

    let handle = unsafe { SetClipboardData(CF_HDROP, hmem) };
    if handle.is_null() {
        unsafe { GlobalFree(hmem) };
        bail!("SetClipboardData(CF_HDROP) failed");
    }

    Ok(())
}

pub fn open_folder_and_select(path: &Path) -> Result<()> {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let clean = abs.to_string_lossy();
    let clean = clean.trim_start_matches(r"\\?\");
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.arg(format!("/select,{clean}"))
        .spawn()
        .context("Failed to launch Windows Explorer")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_hdrop_payload_has_valid_dropfiles_header_and_double_null() {
        let path = Path::new(r"C:\Temp\sample_50pct.mp4");
        let bytes = build_cf_hdrop_payload(path);
        let header_size = std::mem::size_of::<DROPFILES>();
        assert_eq!(header_size, 20);
        assert!(bytes.len() > header_size + 4);

        let p_files = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(p_files, 20);
        let f_wide = i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        assert_eq!(f_wide, 1);

        // Must end with UTF-16 double-null terminator (4 zero bytes)
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 0, 0]);
    }
}
