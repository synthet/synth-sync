//! One synth-sync process per device home: the daemon and the tray share this lock, since two
//! nodes on one index and one listen port would fight.
use anyhow::Result;
use std::path::Path;

/// A short stable key for a home directory (used in mutex and task names).
pub fn home_key(home: &Path) -> String {
    let abs = std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf());
    let norm = abs.to_string_lossy().to_lowercase().replace('/', "\\");
    hex::encode(&blake3::hash(norm.as_bytes()).as_bytes()[..6])
}

/// Held while this process owns the home.
pub struct Guard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

// The handle is only closed on drop; moving the guard between threads is fine.
unsafe impl Send for Guard {}

/// `Ok(None)` when another synth-sync process already owns `home`.
#[cfg(windows)]
pub fn acquire(home: &Path) -> Result<Option<Guard>> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = format!("Local\\SynthSync-{}", home_key(home))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if handle.is_null() {
        anyhow::bail!("CreateMutexW: {}", std::io::Error::last_os_error());
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { CloseHandle(handle) };
        return Ok(None);
    }
    Ok(Some(Guard { handle }))
}

/// Elsewhere there is no tray; a second daemon fails to bind the port or lock the index.
#[cfg(not(windows))]
pub fn acquire(_home: &Path) -> Result<Option<Guard>> {
    Ok(Some(Guard {}))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_for_same_home_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let g = acquire(d.path()).unwrap();
        assert!(g.is_some());
        assert!(acquire(d.path()).unwrap().is_none());
        let other = tempfile::tempdir().unwrap();
        assert!(acquire(other.path()).unwrap().is_some());
        drop(g);
        assert!(acquire(d.path()).unwrap().is_some());
    }

    #[test]
    fn home_key_ignores_case_and_separators() {
        assert_eq!(
            home_key(Path::new("C:/X/Home")),
            home_key(Path::new("c:\\x\\home"))
        );
    }
}
