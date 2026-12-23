//! Process-wide memory maintenance on the native UI thread's existing poll ticks.
use crate::{AppHandler, MemoryCacheBytes, MemoryPressure};
use std::time::{Duration, Instant};
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::SystemTime,
};

#[cfg(target_os = "linux")]
#[path = "memory_guard_linux.rs"]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
#[path = "memory_guard_macos.rs"]
pub(crate) mod macos;
#[cfg(windows)]
#[path = "memory_guard_windows.rs"]
pub(crate) mod windows;

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
const LOG_BYTES: u64 = 64 * 1024;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn set_log_path(path: PathBuf) {
    let _ = LOG_PATH.set(path);
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn append_log(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if file.metadata()?.len().saturating_add(entry.len() as u64) > LOG_BYTES {
        drop(file);
        file = std::fs::File::create(path)?;
    }
    file.write_all(entry.as_bytes())
}

#[cfg(any(not(any(windows, target_os = "linux")), test))]
const GIB: u64 = 1 << 30;
/// macOS returns large blocks with allocator relief and keeps the looser
/// ceiling. On Windows and Linux freed pages can stay retained in the process
/// heap or per-thread arenas until an explicit trim, so the watchdog engages
/// at a low target ceiling instead of waiting for a gigabyte of footprint.
#[cfg(any(windows, target_os = "linux"))]
const BASE_CEILING: u64 = 96 * 1024 * 1024;
#[cfg(not(any(windows, target_os = "linux")))]
const BASE_CEILING: u64 = GIB;
const QUIET: Duration = Duration::from_millis(750);
#[cfg(any(windows, target_os = "linux"))]
const BACKGROUND: Duration = Duration::from_secs(30);
#[cfg(not(any(windows, target_os = "linux")))]
const BACKGROUND: Duration = Duration::from_secs(60);
const SAMPLE: Duration = Duration::from_secs(30);
const COOLDOWN: Duration = Duration::from_secs(5 * 60);

fn ceiling(documents: u64) -> u64 {
    BASE_CEILING.saturating_add(documents.saturating_mul(2))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Idle,
    Pressure(MemoryPressure),
    Watchdog {
        before: u64,
        live: u64,
        documents: u64,
    },
}

impl Request {
    pub(crate) fn deliver(self, app: &mut dyn AppHandler) -> Option<MemoryCacheBytes> {
        match self {
            Self::Idle => app.on_background_memory_idle(),
            Self::Pressure(level) => app.on_memory_pressure(level),
            Self::Watchdog { .. } => app.on_memory_pressure(MemoryPressure::Warning),
        }
    }
}

#[derive(Default)]
struct Watchdog {
    pending: Option<MemoryPressure>,
    input: Option<Instant>,
    next_tick: Option<Instant>,
    next_sample: Option<Instant>,
    last_trim: Option<Instant>,
    background: Option<Instant>,
    background_trimmed: bool,
}

impl Watchdog {
    fn pressure(&mut self, level: MemoryPressure) {
        self.pending = self.pending.max(Some(level));
    }

    fn foreground(&mut self) {
        self.background = None;
        self.background_trimmed = false;
    }

    fn due(&self, now: Instant) -> bool {
        self.pending.is_some() || self.next_tick.is_none_or(|next| now >= next)
    }

    fn quiet(&self, now: Instant) -> bool {
        self.input.is_none_or(|at| now - at >= QUIET)
    }

    /// When this watchdog next has work, for the event loop's wake deadline.
    /// An idle editor produces no messages, so without this instant the loop
    /// blocks indefinitely and neither the periodic sample nor the background
    /// trim ever runs.
    #[cfg(any(windows, target_os = "linux"))]
    fn wake(&self, now: Instant) -> Option<Instant> {
        if self.pending.is_some() || self.next_tick.is_none() {
            // Queued pressure or a watchdog that never ticked is already due.
            return Some(self.next_tick.unwrap_or(now));
        }
        // The sample is the real cadence; the cooldown can push it out.
        let sample = self.next_sample.map(|at| match self.last_trim {
            Some(trimmed) => at.max(trimmed + COOLDOWN),
            None => at,
        });
        let background = (!self.background_trimmed)
            .then_some(self.background)
            .flatten()
            .map(|at| at + BACKGROUND);
        sample.into_iter().chain(background).min()
    }

    fn tick(
        &mut self,
        now: Instant,
        foreground: bool,
        footprint: impl FnOnce() -> Option<u64>,
        loaded_bytes: impl FnOnce() -> Option<u64>,
        confirm_usage: impl FnOnce(u64) -> Option<u64>,
    ) -> Option<Request> {
        // A busy editor may already poll every 8 ms. No extra wakes, and cheap
        // housekeeping only once a second unless a system event is queued.
        self.next_tick = Some(now + Duration::from_secs(1));
        if foreground {
            self.foreground();
        } else {
            self.background.get_or_insert(now);
        }
        let idle_trim =
            !self.background_trimmed && self.background.is_some_and(|at| now - at >= BACKGROUND);
        // System events are queued until this tick, but do not require a quiet key window.
        if let Some(level) = self.pending.take() {
            self.background_trimmed |= idle_trim;
            self.next_sample = Some(now + SAMPLE);
            return Some(Request::Pressure(level));
        }
        if !self.quiet(now) {
            return None;
        }
        if self.next_sample.is_none_or(|next| now >= next)
            && self.last_trim.is_none_or(|at| now - at >= COOLDOWN)
        {
            self.next_sample = Some(now + SAMPLE);
            if let Some(before) = footprint().filter(|&bytes| bytes > BASE_CEILING)
                && let Some(documents) = loaded_bytes()
                && before > ceiling(documents)
                && let Some(live) = confirm_usage(before)
                && live > ceiling(documents)
            {
                self.last_trim = Some(now);
                self.background_trimmed |= idle_trim;
                return Some(Request::Watchdog {
                    before,
                    live,
                    documents,
                });
            }
        }
        if idle_trim {
            self.background_trimmed = true;
            return Some(Request::Idle);
        }
        None
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
thread_local! {
    static WATCHDOG: std::cell::RefCell<Watchdog> = std::cell::RefCell::default();
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn reset() {
    WATCHDOG.with_borrow_mut(|guard| *guard = Watchdog::default());
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn became_foreground() {
    WATCHDOG.with_borrow_mut(Watchdog::foreground);
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn note_input() {
    WATCHDOG.with_borrow_mut(|wd| wd.input = Some(Instant::now()));
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn queue_pressure(level: MemoryPressure) {
    WATCHDOG.with_borrow_mut(|wd| wd.pressure(level));
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn sum_documents(bytes: impl Iterator<Item = u64>) -> Option<u64> {
    bytes.reduce(u64::saturating_add)
}

/// When the watchdog next needs the event loop, so an idle editor still
/// samples and trims. Windows and Linux drive the loop from their own message wait;
/// macOS keeps a separate worker and does not need this.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn next_wake(now: Instant) -> Option<Instant> {
    WATCHDOG.with_borrow(|wd| wd.wake(now))
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn service(
    now: Instant,
    can_dispatch: impl FnOnce() -> bool,
    foreground_and_dragging: impl FnOnce() -> (bool, bool),
    os_pressure: impl FnOnce() -> Option<MemoryPressure>,
    loaded_bytes: impl FnOnce() -> Option<u64>,
    deliver: impl FnOnce(Request) -> Option<MemoryCacheBytes>,
) {
    use crate::Platform;

    if !WATCHDOG.with_borrow(|wd| wd.due(now)) || !can_dispatch() {
        return;
    }
    if let Some(pressure) = os_pressure() {
        // Windows observes the signal here; leave the cache pass to the next
        // event-loop tick, just like the macOS dispatch source does.
        queue_pressure(pressure);
        return;
    }
    let (foreground, dragging) = foreground_and_dragging();
    #[cfg(target_os = "macos")]
    if !dragging && WATCHDOG.with_borrow(|wd| wd.quiet(now)) {
        crate::memory_pressure::request_idle();
    }
    // Zone statistics can be more expensive than a footprint read. Only ask
    // when the footprint itself already crossed the document-adjusted ceiling.
    #[cfg(target_os = "macos")]
    let confirm_usage = |_| Some(macos::live_memory_bytes());
    #[cfg(any(windows, target_os = "linux"))]
    let confirm_usage = Some;
    let request = WATCHDOG.with_borrow_mut(|wd| {
        if dragging {
            wd.input = Some(now);
        }
        wd.tick(
            now,
            foreground,
            Platform::memory_footprint,
            loaded_bytes,
            confirm_usage,
        )
    });
    if let Some(request) = request {
        let log = LOG_PATH.get();
        let before = match request {
            Request::Watchdog { before, .. } => Some(before),
            _ if log.is_some() => Platform::memory_footprint(),
            _ => None,
        };
        let sizes = deliver(request);
        if sizes.is_some() {
            Platform::release_free_heap_pages();
        }
        if let Some(path) = log {
            let timestamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let footprint = before.map_or_else(|| "unavailable".into(), |n| n.to_string());
            let reason = match request {
                Request::Idle => "background-idle",
                Request::Pressure(MemoryPressure::Warning) => "pressure-warning",
                Request::Pressure(MemoryPressure::Critical) => "pressure-critical",
                Request::Watchdog { .. } => "watchdog-ceiling",
            };
            let _ = append_log(
                path,
                &format!(
                    "unix_ms={timestamp} footprint_bytes={footprint} reason={reason} trimmed={}\n",
                    sizes.is_some(),
                ),
            );
        }
        if let (
            Request::Watchdog {
                before,
                live,
                documents,
            },
            Some(sizes),
        ) = (request, sizes)
        {
            // This diagnostic read is paired with the triggering sample; it
            // doesn't wait for asynchronous allocator relief or trigger another trim.
            let after = Platform::memory_footprint()
                .map_or_else(|| "unavailable".into(), |n| n.to_string());
            let _ = writeln!(
                std::io::stderr().lock(),
                "velocity memory guard: before={before} after={after} live_bytes={live} document_bytes={documents} ceiling={} atlas_bytes={} instance_bytes={} font_bytes={} image_bytes={} find_bytes={}",
                ceiling(documents),
                sizes.atlas,
                sizes.instances,
                sizes.fonts,
                sizes.images,
                sizes.find,
            );
        }
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub(crate) fn sum_caches(
    bytes: impl Iterator<Item = MemoryCacheBytes>,
) -> Option<MemoryCacheBytes> {
    bytes.reduce(|a, b| MemoryCacheBytes {
        atlas: a.atlas.saturating_add(b.atlas),
        instances: a.instances.saturating_add(b.instances),
        fonts: a.fonts.saturating_add(b.fonts),
        images: a.images.saturating_add(b.images),
        find: a.find.saturating_add(b.find),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    fn memory_guard_log_rolls_over_at_its_size_limit() {
        let path = std::env::temp_dir().join(format!(
            "velocity-test-memory-guard-{}.log",
            std::process::id()
        ));
        let entry = "unix_ms=1 footprint_bytes=2 reason=watchdog-ceiling trimmed=true\n";
        std::fs::write(&path, vec![b'x'; LOG_BYTES as usize]).unwrap();
        let result = append_log(&path, entry).and_then(|()| std::fs::read_to_string(&path));
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap(), entry);
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn watchdog_wakes_an_idle_loop_only_when_it_has_work() {
        let start = Instant::now();
        let mut guard = Watchdog::default();
        // A watchdog that never ticked is due now; without this the loop would
        // sleep before the first sample.
        assert_eq!(guard.wake(start), Some(start));
        guard.tick(start, true, || Some(0), || Some(0), Some);
        assert_eq!(guard.wake(start), Some(start + SAMPLE));
        // With no foreground window the background trim also needs a wake, but
        // the earlier of the two wins.
        guard.tick(start + SAMPLE, false, || Some(0), || Some(0), Some);
        assert_eq!(guard.wake(start + SAMPLE), Some(start + SAMPLE + SAMPLE));
    }

    #[test]
    fn watchdog_ceiling_and_rate_limit() {
        assert_eq!(ceiling(0), BASE_CEILING);
        assert_eq!(ceiling(123), BASE_CEILING + 246);
        assert_eq!(ceiling(u64::MAX), u64::MAX);

        let start = Instant::now();
        let mut guard = Watchdog::default();
        let documents = 123;
        let before = ceiling(documents) + 1;
        let check = |guard: &mut Watchdog, secs, bytes: Option<u64>| {
            guard.tick(
                start + Duration::from_secs(secs),
                true,
                || bytes,
                || Some(documents),
                Some,
            )
        };
        assert_eq!(check(&mut guard, 0, Some(before - 1)), None);
        assert_eq!(check(&mut guard, 29, Some(before)), None);
        let trim = Some(Request::Watchdog {
            before,
            live: before,
            documents,
        });
        assert_eq!(check(&mut guard, 30, Some(before)), trim);
        assert_eq!(check(&mut guard, 329, Some(before)), None);
        assert_eq!(check(&mut guard, 330, Some(before)), trim);
    }

    #[test]
    fn watchdog_does_not_trim_for_free_malloc_pages() {
        let start = Instant::now();
        let mut guard = Watchdog::default();
        let before = 2 * GIB;
        assert_eq!(
            guard.tick(start, true, || Some(before), || Some(0), |_| Some(123)),
            None
        );
        // A false alarm doesn't use the trim cooldown. The next due sample
        // still delivers pressure if live usage really is over the ceiling.
        assert_eq!(
            guard.tick(
                start + SAMPLE,
                true,
                || Some(before),
                || Some(0),
                |_| Some(GIB + 1)
            ),
            Some(Request::Watchdog {
                before,
                live: GIB + 1,
                documents: 0
            }),
        );
    }

    #[test]
    fn watchdog_waits_for_quiet_and_trims_once_per_background_period() {
        let start = Instant::now();
        let secs = |n| start + Duration::from_secs(n);
        let mut guard = Watchdog {
            input: Some(start),
            ..Default::default()
        };
        assert_eq!(
            guard.tick(start, true, || panic!("while typing"), || Some(0), Some),
            None
        );
        let bg = BACKGROUND.as_secs();
        assert!(guard.due(secs(1)));
        assert_eq!(guard.tick(secs(1), false, || None, || Some(0), Some), None);
        assert_eq!(guard.tick(secs(bg), false, || None, || Some(0), Some), None);
        assert_eq!(
            guard.tick(secs(bg + 1), false, || None, || Some(0), Some),
            Some(Request::Idle)
        );
        assert_eq!(
            guard.tick(secs(bg * 2 + 1), false, || None, || Some(0), Some),
            None
        );
        guard.foreground(); // including a brief activation between polls
        assert_eq!(
            guard.tick(secs(bg * 2 + 2), false, || None, || Some(0), Some),
            None
        );
        assert_eq!(
            guard.tick(secs(bg * 3 + 2), false, || None, || Some(0), Some),
            Some(Request::Idle)
        );
    }

    #[test]
    fn queued_pressure_reaches_each_handler_on_the_tick_even_during_input() {
        #[derive(Default)]
        struct Handler(Option<MemoryPressure>);
        impl AppHandler for Handler {
            fn on_frame(&mut self, _: &mut crate::FrameContext<'_>) -> Result<(), String> {
                Ok(())
            }
            fn on_memory_pressure(&mut self, level: MemoryPressure) -> Option<MemoryCacheBytes> {
                assert!(self.0.replace(level).is_none());
                Some(MemoryCacheBytes::default())
            }
        }
        let now = Instant::now();
        let mut apps = [Handler::default(), Handler::default()];
        let mut guard = Watchdog {
            input: Some(now),
            ..Default::default()
        };
        guard.pressure(MemoryPressure::Warning);
        guard.pressure(MemoryPressure::Critical);
        assert!(apps.iter().all(|app| app.0.is_none()));
        let request = guard
            .tick(now, true, || panic!("not the watchdog"), || None, Some)
            .unwrap();
        for app in &mut apps {
            request.deliver(app).unwrap();
            assert_eq!(app.0, Some(MemoryPressure::Critical));
        }
        assert!(!guard.due(now));
    }
}
