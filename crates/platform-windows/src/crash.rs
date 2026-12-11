//! Crash dumps: a minidump of the process when it dies from an unhandled
//! exception (access violation and the like), which a panic hook never sees.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::thread::Thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, LPTOP_LEVEL_EXCEPTION_FILTER, MINIDUMP_EXCEPTION_INFORMATION, MINIDUMP_TYPE,
    MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules, MiniDumpWriteDump, SetUnhandledExceptionFilter,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId};

/// Dumps kept in the folder, counting the one the next crash writes.
const KEEP_DUMPS: usize = 5;
const PREFIX: &str = "midulive-crash-";
/// Lets the next handler (Windows Error Reporting) see the crash too.
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
/// How long the crashed thread waits for the dump, the log line and the hook.
/// Past it the process dies anyway, so a stuck lock cannot keep it alive.
const WAIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 15 });

static DIR: OnceLock<PathBuf> = OnceLock::new();
static AFTER: OnceLock<fn()> = OnceLock::new();
static PREVIOUS: OnceLock<LPTOP_LEVEL_EXCEPTION_FILTER> = OnceLock::new();
/// The thread that writes the dump, started before any crash.
static DUMPER: OnceLock<Thread> = OnceLock::new();
static CRASHING: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);
static CRASHED_THREAD: AtomicU32 = AtomicU32::new(0);
static EXCEPTION: AtomicPtr<EXCEPTION_POINTERS> = AtomicPtr::new(std::ptr::null_mut());

/// From now on an unhandled exception writes `midulive-crash-<secs>-<pid>.dmp`
/// in `dir`, then runs `after` (for example, to flush the log). Old dumps are
/// pruned here so the folder does not grow.
///
/// The work runs on a thread started now, not on the thread that crashed:
/// that one may hold the heap, loader or log lock, and only waits up to
/// `WAIT` before the crash goes on to any earlier filter and Windows.
pub fn write_crash_dumps(dir: &Path, after: fn()) {
    if DIR.set(dir.to_path_buf()).is_err() {
        return;
    }
    let _ = AFTER.set(after);
    prune(dir);
    if let Ok(handle) = std::thread::Builder::new().name("crash-dump".into()).spawn(dump_on_crash) {
        let _ = DUMPER.set(handle.thread().clone());
    }
    // SAFETY: on_crash has the signature the filter expects and only reads
    // the statics set above.
    let previous = unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
    let _ = PREVIOUS.set(previous);
}

/// Runs on the crashed thread: it hands the crash to the dump thread and
/// waits for it without taking locks or allocating.
unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
    // A second crash, including one on the dump thread, is not handled again.
    if CRASHING.swap(true, Ordering::SeqCst) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // SAFETY: plain query of the current thread id.
    CRASHED_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    EXCEPTION.store(info.cast_mut(), Ordering::SeqCst);
    if let Some(dumper) = DUMPER.get() {
        dumper.unpark();
        let deadline = Instant::now() + WAIT;
        while !DONE.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    match PREVIOUS.get() {
        // SAFETY: the filter that was installed before ours, called with the
        // same exception it would have received.
        Some(Some(previous)) => unsafe { previous(info) },
        _ => EXCEPTION_CONTINUE_SEARCH,
    }
}

fn dump_on_crash() {
    while !CRASHING.load(Ordering::SeqCst) {
        std::thread::park();
    }
    if let Some(dir) = DIR.get() {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // SAFETY: plain query of the current process id.
        let pid = unsafe { GetCurrentProcessId() };
        let path = dir.join(format!("{PREFIX}{secs}-{pid}.dmp"));
        let exception = (CRASHED_THREAD.load(Ordering::SeqCst), EXCEPTION.load(Ordering::SeqCst).cast_const());
        match write_minidump(&path, Some(exception)) {
            Ok(()) => log::error!("Midulive crashed; dump written to {}", path.display()),
            Err(e) => log::error!("Midulive crashed; could not write a dump: {e}"),
        }
    }
    if let Some(after) = AFTER.get() {
        after();
    }
    DONE.store(true, Ordering::SeqCst);
}

/// Writes a minidump of this process to `path`. `exception` is the id of the
/// thread that crashed and the exception it raised, if any; without it the
/// dump shows the threads where they are now.
pub fn write_minidump(path: &Path, exception: Option<(u32, *const EXCEPTION_POINTERS)>) -> windows::core::Result<()> {
    let file = std::fs::File::create(path)?;
    let exception = exception.map(|(thread, pointers)| MINIDUMP_EXCEPTION_INFORMATION {
        ThreadId: thread,
        ExceptionPointers: pointers.cast_mut(),
        ClientPointers: false.into(),
    });
    let kind = MINIDUMP_TYPE(MiniDumpWithThreadInfo.0 | MiniDumpWithUnloadedModules.0);
    // SAFETY: the file handle stays open for the call and `exception`, when
    // set, points at a live struct on this stack frame.
    unsafe {
        MiniDumpWriteDump(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            HANDLE(file.as_raw_handle()),
            kind,
            exception.as_ref().map(|e| e as *const _),
            None,
            None,
        )
    }
}

/// Deletes the oldest dumps so that, with the next one, `KEEP_DUMPS` remain.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut dumps: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension().is_some_and(|x| x == "dmp")
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(PREFIX))
        })
        .collect();
    // Names start with the unix time, so name order is age order.
    dumps.sort();
    let excess = dumps.len().saturating_sub(KEEP_DUMPS - 1);
    for old in &dumps[..excess] {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const CHILD_DIR: &str = "MIDULIVE_TEST_CRASH_DIR";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("midulive-crash-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dumps(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "dmp"))
            .collect();
        found.sort();
        found
    }

    /// Runs `test` alone in a child process with `CHILD_DIR` set to `dir`.
    /// Dumping a process suspends its other threads, so a dump taken while
    /// sibling tests hold the heap or loader lock can hang the whole run.
    fn run_alone(test: &str, dir: &std::path::Path) -> std::process::ExitStatus {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR, dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
    }

    #[test]
    fn writes_a_minidump_of_this_process() {
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            write_minidump(&PathBuf::from(dir).join("now.dmp"), None).expect("minidump");
            return;
        }
        let dir = scratch("write");
        assert!(run_alone("crash::tests::writes_a_minidump_of_this_process", &dir).success());
        let bytes = std::fs::read(dir.join("now.dmp")).unwrap();
        assert_eq!(&bytes[..4], b"MDMP");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_only_the_newest_dumps() {
        let dir = scratch("prune");
        for i in 0..KEEP_DUMPS + 3 {
            std::fs::write(dir.join(format!("midulive-crash-{i:04}.dmp")), b"MDMP").unwrap();
        }
        std::fs::write(dir.join("midulive.log"), b"log").unwrap();
        prune(&dir);
        let left = dumps(&dir);
        assert_eq!(left.len(), KEEP_DUMPS - 1, "room is left for the next crash");
        assert!(left[0].ends_with(format!("midulive-crash-{:04}.dmp", 4)), "{left:?}");
        assert!(dir.join("midulive.log").exists(), "other files stay");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stuck_hook_does_not_keep_the_crashed_process_alive() {
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            // The hook stands in for a log flush that waits on a lock the
            // crashed thread was holding.
            write_crash_dumps(&PathBuf::from(dir), || {
                loop {
                    std::thread::park();
                }
            });
            // SAFETY: none; this child process is meant to crash here.
            unsafe { std::ptr::null::<u8>().read_volatile() };
            unreachable!();
        }
        let dir = scratch("stuck");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "crash::tests::a_stuck_hook_does_not_keep_the_crashed_process_alive", "--nocapture"])
            .args(["--test-threads=1"])
            .env(CHILD_DIR, &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(20) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("the crashed process was still alive after 20 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(status.code().map(|c| c as u32), Some(0xC000_0005), "the child dies of the access violation");
        assert_eq!(dumps(&dir).len(), 1, "the dump is written before the hook");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_access_violation_leaves_a_dump_and_runs_the_hook() {
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            write_crash_dumps(&dir, || {
                let _ =
                    std::fs::write(std::path::Path::new(&std::env::var_os(CHILD_DIR).unwrap()).join("hook"), b"ran");
            });
            // SAFETY: none; this child process is meant to crash here.
            unsafe { std::ptr::null::<u8>().read_volatile() };
            unreachable!();
        }
        let dir = scratch("child");
        let status = run_alone("crash::tests::an_access_violation_leaves_a_dump_and_runs_the_hook", &dir);
        assert_eq!(status.code().map(|c| c as u32), Some(0xC000_0005), "the child dies of the access violation");
        let found = dumps(&dir);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(&std::fs::read(&found[0]).unwrap()[..4], b"MDMP");
        assert!(dir.join("hook").exists(), "the hook runs after the dump");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
