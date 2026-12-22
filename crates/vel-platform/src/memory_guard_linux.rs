//! Linux process memory footprint, glibc heap trimming, and `/proc/meminfo` pressure polling.
use crate::MemoryPressure;
use crate::metrics::parse_linux_status_kib;
use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const WARNING_FLOOR_KIB: u64 = 256 * 1024;
const CRITICAL_FLOOR_KIB: u64 = 128 * 1024;

pub(crate) struct PressureSource {
    next: Cell<Option<Instant>>,
    reported: Cell<Option<MemoryPressure>>,
}

impl PressureSource {
    pub(crate) fn new() -> Option<Self> {
        Some(Self {
            next: Cell::new(None),
            reported: Cell::new(None),
        })
    }

    pub(crate) fn poll(&self, now: Instant) -> Option<MemoryPressure> {
        if self.next.get().is_some_and(|next| now < next) {
            return None;
        }
        self.next.set(Some(now + SAMPLE_INTERVAL));
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let level = classify_meminfo_pressure(&meminfo);
        let previous = self.reported.replace(level);
        match (previous, level) {
            (None, Some(new)) => Some(new),
            (Some(old), Some(new)) if new > old => Some(new),
            _ => None,
        }
    }
}

pub(crate) fn classify_meminfo_pressure(meminfo: &str) -> Option<MemoryPressure> {
    let total = parse_linux_status_kib(meminfo, "MemTotal:").filter(|&n| n > 0)?;
    let available = parse_linux_status_kib(meminfo, "MemAvailable:")?;
    let pct = available.saturating_mul(100) / total;
    if pct < 5 || available < CRITICAL_FLOOR_KIB {
        Some(MemoryPressure::Critical)
    } else if pct < 10 || available < WARNING_FLOOR_KIB {
        Some(MemoryPressure::Warning)
    } else {
        None
    }
}

pub(crate) fn parse_smaps_rollup_footprint(rollup: &str) -> Option<u64> {
    let dirty = parse_linux_status_kib(rollup, "Private_Dirty:")?;
    let swap = parse_linux_status_kib(rollup, "SwapPss:")
        .or_else(|| parse_linux_status_kib(rollup, "Swap:"))
        .unwrap_or(0);
    Some(dirty.saturating_add(swap).saturating_mul(1024))
}

pub(crate) fn parse_status_footprint(status: &str) -> Option<u64> {
    if let Some(anon) = parse_linux_status_kib(status, "RssAnon:") {
        let swap = parse_linux_status_kib(status, "VmSwap:").unwrap_or(0);
        return Some(anon.saturating_add(swap).saturating_mul(1024));
    }
    parse_linux_status_kib(status, "VmRSS:").map(|kib| kib.saturating_mul(1024))
}

/// Process private memory footprint in bytes (anonymous dirty + swap), excluding clean
/// shared file mappings such as system fonts and shared libraries. Returns `None` if `/proc`
/// is not mounted rather than fabricating an estimate.
pub(crate) fn footprint() -> Option<u64> {
    if let Ok(rollup) = std::fs::read_to_string("/proc/self/smaps_rollup")
        && let Some(bytes) = parse_smaps_rollup_footprint(&rollup)
    {
        return Some(bytes);
    }
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_status_footprint(&status)
}

pub(crate) fn configure_allocator() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `mallopt` sets glibc's process-wide arena cap early in startup
        // before worker threads allocate per-thread arenas that `malloc_trim(0)`
        // cannot reclaim. Returning 0 is harmless if glibc ignores the hint.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
}

pub(crate) fn release_heap_pages() {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `malloc_trim(0)` asks glibc's allocator to release free pages at the top
        // of arenas back to the OS under glibc's own internal arena locks.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

thread_local! {
    static CLOSE_RELEASE: RefCell<crate::memory_pressure::CloseRelease> = RefCell::default();
}

pub(crate) fn request_close_release(bytes: usize) {
    let now = Instant::now();
    CLOSE_RELEASE.with_borrow_mut(|release| release.note(bytes, now));
}

pub(crate) fn request_startup_release() {
    request_close_release(crate::memory_pressure::LARGE_WORK_BYTES);
}

pub(crate) fn request_window_close_release() {
    if crate::memory_pressure::enabled() {
        request_close_release(crate::memory_pressure::LARGE_WORK_BYTES);
    }
}

pub(crate) const CLOSE_RELEASE_QUIET: Duration = Duration::from_millis(750);

pub(crate) fn flush_close_release(now: Instant, quiet: bool) -> Option<u64> {
    if !quiet {
        return None;
    }
    let released = CLOSE_RELEASE.with_borrow_mut(|release| release.take_due(now));
    if released.is_some() {
        release_heap_pages();
    }
    released
}

pub(crate) fn close_release_due() -> Option<Instant> {
    CLOSE_RELEASE.with_borrow(crate::memory_pressure::CloseRelease::wake)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footprint_parsers_prefer_private_anonymous_and_swap_over_shared_files() {
        let rollup = "Rss: 90000 kB\nPrivate_Clean: 1000 kB\nPrivate_Dirty: 24000 kB\nSwap: 2000 kB\nSwapPss: 1500 kB\n";
        assert_eq!(
            parse_smaps_rollup_footprint(rollup),
            Some((24000 + 1500) * 1024)
        );

        let status = "VmPeak:\t200000 kB\nVmRSS:\t85000 kB\nRssAnon:\t22000 kB\nRssFile:\t63000 kB\nVmSwap:\t500 kB\n";
        assert_eq!(parse_status_footprint(status), Some((22000 + 500) * 1024));
        assert_eq!(
            parse_status_footprint("VmRSS:\t16000 kB\n"),
            Some(16000 * 1024)
        );
        assert_eq!(parse_status_footprint("Name:\tvelocity\n"), None);
    }

    #[test]
    fn meminfo_pressure_thresholds_and_missing_data_do_not_fabricate() {
        assert_eq!(
            classify_meminfo_pressure("MemTotal: 16000000 kB\nMemAvailable: 8000000 kB\n"),
            None
        );
        assert_eq!(
            classify_meminfo_pressure("MemTotal: 16000000 kB\nMemAvailable: 1200000 kB\n"),
            Some(MemoryPressure::Warning)
        );
        assert_eq!(
            classify_meminfo_pressure("MemTotal: 16000000 kB\nMemAvailable: 400000 kB\n"),
            Some(MemoryPressure::Critical)
        );
        // Missing MemAvailable returns None rather than guessing from MemFree.
        assert_eq!(
            classify_meminfo_pressure("MemTotal: 16000000 kB\nMemFree: 10000 kB\n"),
            None
        );
        assert!(footprint().is_some_and(|bytes| bytes > 0));
    }
}
