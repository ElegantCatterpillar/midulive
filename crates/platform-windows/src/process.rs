//! Process information and thread scheduling.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetThreadPriority, THREAD_PRIORITY,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
};

/// Runs `work` on its own thread named `name`, catching panics.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err() {
            log::error!("A detached thread panicked");
        }
    });
    if let Err(e) = spawned {
        log::error!("Could not create thread {name}: {e}");
    }
}

/// CPU seconds (user + kernel) consumed by the process.
pub fn cpu_time_secs() -> f64 {
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: the pseudo handle is always valid and the four out pointers are live.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) }.is_err() {
        return 0.0;
    }
    let secs = |t: FILETIME| ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7;
    secs(kernel) + secs(user)
}

/// Thread quality-of-service class (mapped to Windows thread priorities).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadQos {
    /// Per-frame or per-audio-block deadlines.
    UserInteractive,
    /// Work someone is waiting for (decoding, network).
    UserInitiated,
    /// Background work with no strict deadline.
    Utility,
}

/// Sets the priority of the calling thread. Returns `false` if Windows rejects it.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let priority: THREAD_PRIORITY = match qos {
        ThreadQos::UserInteractive => THREAD_PRIORITY_TIME_CRITICAL,
        ThreadQos::UserInitiated => THREAD_PRIORITY_ABOVE_NORMAL,
        ThreadQos::Utility => THREAD_PRIORITY_NORMAL,
    };
    // SAFETY: only changes the priority of the calling thread's pseudo handle.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }.is_ok()
}

/// Physical memory of the process (working set), in bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: `counters` has the size passed in `cb`.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) }.ok()?;
    Some(counters.WorkingSetSize as u64)
}

/// Text value of a macOS `sysctl` key. Windows equivalents are answered where they exist.
pub fn sysctl_string(name: &str) -> Option<String> {
    match name {
        "machdep.cpu.brand_string" => std::env::var("PROCESSOR_IDENTIFIER").ok(),
        _ => None,
    }
}

/// Numeric value of a macOS `sysctl` key. Windows equivalents are answered where they exist.
pub fn sysctl_u64(name: &str) -> Option<u64> {
    match name {
        "hw.ncpu" | "hw.logicalcpu" => std::thread::available_parallelism().ok().map(|n| n.get() as u64),
        _ => None,
    }
}

/// Keeps the system (and, if asked, the display) awake while it lives.
/// TODO(windows): PowerCreateRequest / PowerSetRequest. For now it only records the request.
pub struct Activity {
    _keep_display: bool,
}

impl Activity {
    pub fn begin(keep_display: bool, _reason: &str) -> Self {
        Self { _keep_display: keep_display }
    }
}
