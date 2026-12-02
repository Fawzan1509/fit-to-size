use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Mutex,
};

const MAX_LOG_BYTES: u64 = 1024 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("FitToSize").join("log.txt")
}

fn timestamp() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        unsafe { GetLocalTime(&mut st) };
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        )
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("{secs}")
    }
}

pub fn write(level: &str, msg: &str) {
    let _guard = LOG_LOCK.lock().ok();
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() >= MAX_LOG_BYTES {
            let prev = path.with_extension("old.txt");
            let _ = fs::remove_file(&prev);
            let _ = fs::rename(&path, &prev);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{}] [{level}] {msg}", timestamp());
    }
}

pub fn info(msg: &str) {
    write("INFO", msg);
}

pub fn error(msg: &str) {
    write("ERROR", msg);
}

/// Deletes `log.txt` and `log.old.txt`, and removes the `FitToSize` folder if empty.
pub fn purge() -> std::io::Result<()> {
    let _guard = LOG_LOCK.lock().ok();
    purge_at(&log_path())
}

fn purge_at(path: &std::path::Path) -> std::io::Result<()> {
    let prev = path.with_extension("old.txt");
    for p in [path, &prev] {
        match fs::remove_file(p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_removes_logs_and_empty_dir() {
        let dir = std::env::temp_dir().join(format!("fts_log_purge_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let log_file = dir.join("log.txt");
        let old_file = dir.join("log.old.txt");
        fs::write(&log_file, b"current").unwrap();
        fs::write(&old_file, b"old").unwrap();

        purge_at(&log_file).unwrap();
        assert!(!log_file.exists());
        assert!(!old_file.exists());
        assert!(!dir.exists());
    }
}
