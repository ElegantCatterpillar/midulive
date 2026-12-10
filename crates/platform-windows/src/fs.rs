//! File system queries.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::PCWSTR;

/// Bytes available to the current user on the volume that holds `dir`.
pub fn free_bytes(dir: &Path) -> Option<u64> {
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None) }.ok()?;
    Some(available)
}

/// Whether `path` exists and is not read-only. Windows checks folder ACLs only
/// when the file is opened, so this is a hint, not a guarantee.
pub fn is_writable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}

/// Swaps `a` and `b` in one step. Windows has no atomic swap of two folders, and
/// the in-app update only runs on macOS, so this always fails.
pub fn swap(_a: &Path, _b: &Path) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_free_space_of_temp_dir() {
        assert!(super::free_bytes(&std::env::temp_dir()).is_some_and(|n| n > 0));
    }

    #[test]
    fn temp_dir_is_writable_and_missing_paths_are_not() {
        let temp = std::env::temp_dir();
        assert!(super::is_writable(&temp));
        assert!(!super::is_writable(&temp.join("midulive-missing-path")));
        assert!(super::swap(&temp, &temp).is_err());
    }
}
