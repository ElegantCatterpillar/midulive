//! GPU statistics. Not available on Windows yet (PDH GPU Engine counters will back it).

/// GPU utilization percentage. Always `None` until the Windows counters are wired.
pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    None
}
