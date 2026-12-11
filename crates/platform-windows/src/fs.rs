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

/// Swaps folders `a` and `b`, which have to be on the same volume. Windows has no
/// atomic swap, so `b` steps aside, `a` takes its place and `b` takes `a`'s; when
/// a step fails, the earlier ones are undone and both stay where they were. A
/// folder with a file open in it (a running program, an antivirus scan) can't
/// move: the caller retries. If undoing fails too, the error says where `b` was
/// left.
pub fn swap(a: &Path, b: &Path) -> std::io::Result<()> {
    if a == b {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let mut aside = b.as_os_str().to_owned();
    aside.push(format!(".swap-{}", std::process::id()));
    let aside = std::path::PathBuf::from(aside);
    std::fs::rename(b, &aside)?;
    if let Err(error) = std::fs::rename(a, b) {
        return Err(stranded(undo(&aside, b), error, &aside, b));
    }
    if let Err(error) = std::fs::rename(&aside, a) {
        let undone = undo(b, a).and_then(|()| undo(&aside, b));
        return Err(stranded(undone, error, &aside, b));
    }
    Ok(())
}

/// Undoes a step of `swap`, giving a file opened in the meantime 5 seconds to close.
fn undo(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if tries == 20 => return Err(error),
            Err(_) => tries += 1,
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

/// The error of a failed step of `swap`, naming where `b` is when it couldn't be undone.
fn stranded(undone: std::io::Result<()>, error: std::io::Error, aside: &Path, b: &Path) -> std::io::Error {
    match undone {
        Ok(()) => error,
        Err(undo) => std::io::Error::other(format!(
            "{error}; undoing it failed too ({undo}): what was in {} is now in {}",
            b.display(),
            aside.display()
        )),
    }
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
    }

    /// A fresh folder with `a/file` holding "new" and `b/file` holding "old".
    fn two_folders(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("midulive-swap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("file"), "new").unwrap();
        std::fs::write(b.join("file"), "old").unwrap();
        (root, a, b)
    }

    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<_> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn swaps_two_folders() {
        let (root, a, b) = two_folders("ok");
        super::swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(b.join("file")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(a.join("file")).unwrap(), "old");
        assert_eq!(entries(&root), ["a", "b"], "nothing left aside");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn refuses_to_swap_a_folder_with_itself() {
        let (root, a, _) = two_folders("same");
        assert_eq!(super::swap(&a, &a).unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read_to_string(a.join("file")).unwrap(), "new");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn leaves_both_folders_in_place_when_the_swap_fails() {
        let (root, a, b) = two_folders("busy");
        // An open file inside `a` without delete sharing keeps `a` from moving.
        let busy = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(0x1 /* FILE_SHARE_READ */).open(a.join("file")).unwrap()
        };
        assert!(super::swap(&a, &b).is_err());
        drop(busy);
        assert_eq!(std::fs::read_to_string(a.join("file")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(b.join("file")).unwrap(), "old");
        assert_eq!(entries(&root), ["a", "b"], "nothing left aside");
        assert!(super::swap(&a, &root.join("missing")).is_err());
        assert_eq!(entries(&root), ["a", "b"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn says_where_the_folder_was_left_when_undoing_fails() {
        let aside = std::path::Path::new(r"C:\apps\Midulive.swap-7");
        let b = std::path::Path::new(r"C:\apps\Midulive");
        let busy = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let undone = super::stranded(Ok(()), busy(), aside, b);
        assert_eq!(undone.kind(), std::io::ErrorKind::PermissionDenied);
        let stuck = super::stranded(Err(busy()), busy(), aside, b).to_string();
        assert!(stuck.contains(r"what was in C:\apps\Midulive is now in C:\apps\Midulive.swap-7"), "{stuck}");
    }
}
