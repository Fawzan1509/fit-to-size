use anyhow::{bail, Result};
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject, INFINITE},
};

use crate::log;

const DEFAULT_MUTEX_NAME: &str = "Local\\FitToSizeCompressionQueue";

/// Serializes compression jobs across concurrent Explorer invocations.
pub struct QueueGuard(HANDLE);

unsafe impl Send for QueueGuard {}

impl QueueGuard {
    pub fn acquire() -> Result<Self> {
        Self::acquire_named(DEFAULT_MUTEX_NAME)
    }

    pub fn acquire_named(name: &str) -> Result<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let handle = unsafe { CreateMutexW(null_mut(), 0, wide.as_ptr()) };
        if handle.is_null() {
            let err = unsafe { GetLastError() };
            bail!("CreateMutexW failed with Win32 error {err}");
        }

        let wait = unsafe { WaitForSingleObject(handle, INFINITE) };
        match wait {
            WAIT_OBJECT_0 => Ok(Self(handle)),
            WAIT_ABANDONED => {
                log::info("Acquired abandoned queue mutex (previous job exited unexpectedly)");
                Ok(Self(handle))
            }
            other => {
                unsafe { CloseHandle(handle) };
                bail!("WaitForSingleObject failed with status {other}");
            }
        }
    }
}

impl Drop for QueueGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    #[test]
    fn named_mutex_serializes_concurrent_threads() {
        let name = format!("Local\\FitToSizeTestMutex_{}", std::process::id());
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        for _ in 0..3 {
            let name = name.clone();
            let active = Arc::clone(&active);
            let max_seen = Arc::clone(&max_seen);
            handles.push(thread::spawn(move || {
                let _guard = QueueGuard::acquire_named(&name).unwrap();
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(30));
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
    }
}
