//! GPU statistics from the `GPU Engine` performance counters (the ones Task Manager reads).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{PCWSTR, w};

const PDH_MORE_DATA: u32 = 0x8000_07D2;

/// Open PDH query on every GPU engine's utilization. Rate counters need two
/// collections, so the query stays open between samples.
struct Engines {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

// SAFETY: PDH handles are plain handles; access is serialized by the mutex.
unsafe impl Send for Engines {}

/// Whether the counters were opened. An unavailable query is retried after
/// `RETRY_AFTER`, so a failure at startup doesn't turn the reading off for good,
/// while a system without the counters doesn't pay for an open on every read.
enum State {
    Untried,
    Unavailable(Instant),
    Ready(Engines),
}

const RETRY_AFTER: Duration = Duration::from_secs(30);

static STATE: Mutex<State> = Mutex::new(State::Untried);

impl Engines {
    fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        let mut counter = PDH_HCOUNTER::default();
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            // The English path works on any system language.
            if PdhAddEnglishCounterW(query, w!(r"\GPU Engine(*)\Utilization Percentage"), 0, &mut counter) != 0 {
                PdhCloseQuery(query);
                return None;
            }
            PdhCollectQueryData(query);
        }
        // The first value of a rate counter needs a previous collection.
        std::thread::sleep(Duration::from_millis(100));
        Some(Self { query, counter })
    }

    /// Utilization of every engine instance since the previous collection.
    fn sample(&self) -> Option<Vec<(String, f64)>> {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let (mut size, mut count) = (0u32, 0u32);
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None) != PDH_MORE_DATA
            {
                return None;
            }
            // u64 storage keeps the item array aligned; the names follow it in the same buffer.
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) != 0 {
                return None;
            }
            let items = std::slice::from_raw_parts(items, count as usize);
            Some(
                items
                    .iter()
                    .filter(|item| item.FmtValue.CStatus == 0)
                    .map(|item| (item.szName.to_string().unwrap_or_default(), item.FmtValue.Anonymous.doubleValue))
                    .collect(),
            )
        }
    }
}

impl Drop for Engines {
    fn drop(&mut self) {
        // Closing the query also removes its counter.
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// Busiest engine, like Task Manager: instances are per process and engine
/// (`pid_<n>_luid_<adapter>_phys_<n>_eng_<n>_engtype_<kind>`), so each engine
/// adds up its processes.
fn busiest_engine(instances: &[(String, f64)]) -> Option<f32> {
    let mut engines: HashMap<&str, f64> = HashMap::new();
    for (name, value) in instances {
        let engine = name.find("luid_").map_or(name.as_str(), |at| &name[at..]);
        *engines.entry(engine).or_default() += value;
    }
    engines.into_values().reduce(f64::max).map(|u| u.clamp(0.0, 100.0) as f32)
}

/// GPU utilization percentage of the busiest engine on any adapter. The
/// registry id is a macOS concept and is ignored. `None` when the counters
/// are not available (no WDDM 2 driver).
pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let open = match &*state {
        State::Untried => true,
        State::Unavailable(since) => since.elapsed() >= RETRY_AFTER,
        State::Ready(_) => false,
    };
    if open {
        *state = Engines::open().map_or_else(|| State::Unavailable(Instant::now()), State::Ready);
    }
    let State::Ready(engines) = &*state else { return None };
    busiest_engine(&engines.sample()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busiest_engine_adds_up_processes_per_engine() {
        let instances = [
            ("pid_1_luid_0x0_0x1_phys_0_eng_0_engtype_3D".to_string(), 30.0),
            ("pid_2_luid_0x0_0x1_phys_0_eng_0_engtype_3D".to_string(), 25.0),
            ("pid_1_luid_0x0_0x1_phys_0_eng_3_engtype_VideoEncode".to_string(), 40.0),
        ];
        assert_eq!(busiest_engine(&instances), Some(55.0));
        assert_eq!(busiest_engine(&[]), None);
    }

    #[test]
    fn reads_the_gpu_utilization() {
        let u = accelerator_utilization(None).expect("GPU utilization");
        assert!((0.0..=100.0).contains(&u));
    }
}
