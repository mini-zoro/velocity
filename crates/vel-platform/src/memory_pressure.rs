//! Opt-in, process-wide allocator relief for completed large document work.

#[cfg(any(target_os = "macos", windows, target_os = "linux", test))]
use std::time::{Duration, Instant};

/// Minimum logical size of a document or composite edit worth scheduling.
pub const LARGE_WORK_BYTES: usize = 1024 * 1024;

/// A closed document below this size leaves too little to justify paging the
/// process out; the next frame would fault the same pages back in.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_BYTES: u64 = LARGE_WORK_BYTES as u64;
/// Rate limit for close-driven releases, so closing tabs in a burst does not
/// repeatedly evict a working set that is still being used.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_COOLDOWN: Duration = Duration::from_secs(2);
/// A close that released at least this much is worth an immediate release,
/// even during the cooldown after an earlier close.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_FORCE_BYTES: u64 = 8 * 1024 * 1024;
/// How long a close waits before the OS-level release. Closing a tab drops the
/// buffer synchronously, but the highlight, analysis and layout workers each
/// hold their own snapshot until their next cancellation check; trimming before
/// that point returns pages the process still holds, which is why Task Manager
/// stayed at the peak after a close.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_SETTLE: Duration = Duration::from_millis(500);
/// A forced release still waits for a worker that was mid-line.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_FORCE_SETTLE: Duration = Duration::from_millis(150);
/// A continuous burst must still release regularly; the settle window waits for
/// the newest close but never pushes one batch past this age.
#[cfg(any(windows, target_os = "linux", test))]
const CLOSE_RELEASE_MAX_DEFER: Duration = Duration::from_secs(2);

/// Coalesces bytes released by closed tabs and decides when the OS should be
/// asked for them back.
#[cfg(any(windows, target_os = "linux", test))]
#[derive(Default)]
pub(crate) struct CloseRelease {
    pending: u64,
    /// When the oldest byte still pending was released.
    first: Option<Instant>,
    due: Option<Instant>,
    last: Option<Instant>,
}

#[cfg(any(windows, target_os = "linux", test))]
impl CloseRelease {
    /// Records released bytes and schedules the deferred release. Bytes that
    /// stay pending during the cooldown go out with the next scheduled release.
    pub(crate) fn note(&mut self, bytes: usize, now: Instant) {
        self.pending = self.pending.saturating_add(bytes as u64);
        self.schedule(now);
    }

    fn schedule(&mut self, now: Instant) {
        if self.pending < CLOSE_RELEASE_BYTES {
            return;
        }
        let first = *self.first.get_or_insert(now);
        let forced = self.pending >= CLOSE_RELEASE_FORCE_BYTES;
        let settle = if forced {
            CLOSE_RELEASE_FORCE_SETTLE
        } else {
            CLOSE_RELEASE_SETTLE
        };
        // Wait for the newest close, but do not defer one batch past the cap.
        let mut at = (now + settle).min(first + CLOSE_RELEASE_MAX_DEFER);
        // A small batch still waits out the cooldown after an earlier release.
        // The cooldown is a floor, never a substitute for the settle window: a
        // close that lands just before it ends must still wait its own settle.
        if !forced && let Some(last) = self.last {
            at = at.max(last + CLOSE_RELEASE_COOLDOWN);
        }
        // A later close pushes the deadline out to its own settle, bounded by
        // the cap; it never pulls an already scheduled release earlier.
        self.due = Some(self.due.map_or(at, |due| due.max(at)));
    }

    /// When the pending release becomes due, for the event loop's wake
    /// deadline. `None` when nothing is scheduled; the loop must not sleep
    /// through this instant, or an idle editor never performs the release.
    pub(crate) fn wake(&self) -> Option<Instant> {
        self.due
    }

    /// Takes the accumulated bytes once the settle window passed and clears the
    /// schedule. Returns `None` while the release is still pending.
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<u64> {
        let due = self.due?;
        if now < due {
            return None;
        }
        self.due = None;
        self.first = None;
        if self.pending < CLOSE_RELEASE_BYTES {
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

thread_local! {
    /// Diagnostic count for tests: close-release requests on the calling thread.
    static CLOSE_RELEASE_REQUESTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Large close-release requests made on the calling thread. Diagnostic only.
#[doc(hidden)]
pub fn close_release_requests() -> u64 {
    CLOSE_RELEASE_REQUESTS.with(std::cell::Cell::get)
}

/// Asks the platform to take back pages after a document tab closed.
///
/// `held` is what the tab itself held, used on macOS for the same large-close
/// allocator pass as before. `released` is what this close made unreachable in
/// the process; a document still open in another tab (or retained for a CLI
/// waiter) passes zero. Windows coalesces released bytes and, once enough has
/// accumulated, compacts the heap and trims the process working set. Other
/// platforms have no allocator relief to run.
pub fn request_close_release(held: usize, released: usize) {
    if released >= LARGE_WORK_BYTES {
        CLOSE_RELEASE_REQUESTS.with(|count| count.set(count.get().saturating_add(1)));
    }
    #[cfg(target_os = "macos")]
    if held >= LARGE_WORK_BYTES {
        request();
    }
    #[cfg(windows)]
    if enabled() {
        crate::memory_guard::windows::request_close_release(released);
    }
    #[cfg(target_os = "linux")]
    if enabled() {
        crate::memory_guard::linux::request_close_release(released);
    }
    // Only the macOS pass is sized by the tab's own bytes; Windows and Linux decide
    // from the bytes the close released, and other platforms do nothing.
    #[cfg(not(target_os = "macos"))]
    let _ = held;
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::{
    sync::{Arc, OnceLock, atomic::AtomicU64},
    thread::{self, Thread},
};

#[cfg(target_os = "macos")]
const QUIET_MS: u64 = 750;
#[cfg(target_os = "macos")]
const COOLDOWN_MS: u64 = 5_000;
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
static ENABLED: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "macos")]
static WORKER: OnceLock<Option<Worker>> = OnceLock::new();

/// Enables interactive relief. macOS starts its allocator worker on demand;
/// Windows and Linux may release after a tab closes. Does not start a worker itself.
pub fn enable() {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    ENABLED.store(true, Ordering::Relaxed);
}

/// True in an interactive process where requests have an effect.
pub fn enabled() -> bool {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    return ENABLED.load(Ordering::Relaxed);
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    false
}

/// Queues best-effort relief after the caller's large temporary work settles.
pub fn request() {
    #[cfg(target_os = "macos")]
    if let Some(worker) = worker() {
        worker
            .schedule
            .due
            .fetch_max(worker.schedule.now() + QUIET_MS, Ordering::AcqRel);
        worker.thread.unpark();
    }
}

/// Asks Windows to take back the pages startup work left resident once the
/// first frame is on screen and input is quiet. Other platforms already
/// release memory through their allocators and do nothing.
pub fn request_startup_release() {
    #[cfg(windows)]
    if enabled() {
        crate::memory_guard::windows::request_startup_release();
    }
    #[cfg(target_os = "linux")]
    if enabled() {
        crate::memory_guard::linux::request_startup_release();
    }
}

#[cfg(target_os = "macos")]
fn worker() -> Option<&'static Worker> {
    enabled()
        .then(|| WORKER.get_or_init(Worker::start).as_ref())
        .flatten()
}

/// Let an idle editor drain spare VM blocks even after work too small to request relief.
#[cfg(target_os = "macos")]
pub(crate) fn request_idle() {
    if crate::allocator::has_cached_vm()
        && let Some(worker) = worker()
        && worker
            .schedule
            .due
            .compare_exchange(
                0,
                worker.schedule.now() + QUIET_MS,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    {
        // Unlike a large-work request, polling idle must not postpone a pending pass.
        worker.thread.unpark();
    }
}

/// Extends the quiet interval without taking a lock or creating a worker.
#[cfg(target_os = "macos")]
pub(crate) fn note_activity() {
    if let Some(Some(worker)) = WORKER.get() {
        let schedule = &worker.schedule;
        if schedule.due.load(Ordering::Relaxed) != 0 {
            let later = schedule.now() + QUIET_MS;
            let _ = schedule
                .due
                .try_update(Ordering::AcqRel, Ordering::Relaxed, |due| {
                    (due != 0 && due < later).then_some(later)
                });
        }
    }
}

/// No allocator relief outside macOS, so input activity has nothing to postpone.
#[cfg(not(target_os = "macos"))]
pub(crate) fn note_activity() {}

#[cfg(target_os = "macos")]
struct Schedule {
    epoch: Instant,
    /// Zero means nothing to do; otherwise a deadline in milliseconds from epoch.
    due: AtomicU64,
}

#[cfg(target_os = "macos")]
impl Schedule {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn run(&self) {
        let mut allowed = 0;
        loop {
            let due = self.due.load(Ordering::Acquire);
            if due == 0 {
                thread::park();
                continue;
            }
            let wait = due.max(allowed).saturating_sub(self.now());
            if wait != 0 {
                thread::park_timeout(Duration::from_millis(wait));
            } else if self
                .due
                .compare_exchange(due, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                release_free_pages();
                allowed = self.now() + COOLDOWN_MS;
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct Worker {
    schedule: Arc<Schedule>,
    thread: Thread,
}

#[cfg(target_os = "macos")]
impl Worker {
    fn start() -> Option<Self> {
        let schedule = Arc::new(Schedule {
            epoch: Instant::now(),
            due: AtomicU64::new(0),
        });
        let shared = schedule.clone();
        let task = thread::Builder::new()
            .name("velocity-malloc-relief".into())
            .spawn(move || {
                // SAFETY: the Darwin selector changes only the current thread's priority.
                unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) };
                shared.run();
            })
            .ok()?;
        Some(Self {
            schedule,
            thread: task.thread().clone(),
        })
    }
}

#[cfg(target_os = "macos")]
fn release_free_pages() -> usize {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
    }
    let vm = crate::allocator::flush_cached_vm();
    // SAFETY: NULL visits all malloc zones under libmalloc's own registry lock;
    // a zero goal asks for all eligible pages. Zones can decline (e.g. xzone).
    vm.saturating_add(unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) })
}

/// Runs one allocator pass on a worker and returns VM plus malloc bytes released.
/// For offline memory measurement only, never for interactive callers.
pub fn measure_relief() -> std::io::Result<usize> {
    #[cfg(target_os = "macos")]
    {
        thread::Builder::new()
            .name("velocity-measure-relief".into())
            .spawn(release_free_pages)?
            .join()
            .map_err(|_| std::io::Error::other("allocator relief worker panicked"))
    }
    #[cfg(not(target_os = "macos"))]
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_release_coalesces_until_enough_was_freed() {
        let now = Instant::now();
        let mut release = CloseRelease::default();
        assert_eq!(release.take_due(now), None);
        release.note(LARGE_WORK_BYTES / 2, now);
        assert_eq!(release.take_due(now), None);
        release.note(LARGE_WORK_BYTES / 2, now);
        // Scheduled, but the settle window has not passed yet.
        assert_eq!(release.take_due(now), None);
        assert_eq!(
            release.take_due(now + CLOSE_RELEASE_SETTLE),
            Some(CLOSE_RELEASE_BYTES)
        );
        // The taken bytes start over, so one more close is too small again.
        release.note(LARGE_WORK_BYTES / 2, now + CLOSE_RELEASE_SETTLE);
        assert_eq!(release.take_due(now + CLOSE_RELEASE_COOLDOWN * 2), None);
    }

    #[test]
    fn close_inside_a_scheduled_window_waits_for_its_own_settle() {
        let start = Instant::now();
        let mut release = CloseRelease::default();
        release.note(CLOSE_RELEASE_BYTES as usize, start);
        // A second close lands just before the first release would fire. The
        // batch must wait for this close's own settle instead of going out early.
        let second = start + CLOSE_RELEASE_SETTLE - Duration::from_millis(100);
        release.note(CLOSE_RELEASE_BYTES as usize, second);
        assert_eq!(
            release.take_due(start + CLOSE_RELEASE_SETTLE),
            None,
            "a batch containing a newer close must not release before it settles"
        );
        assert_eq!(
            release.take_due(second + CLOSE_RELEASE_SETTLE),
            Some(2 * CLOSE_RELEASE_BYTES)
        );
    }

    #[test]
    fn cooldown_never_releases_before_the_newest_settle() {
        let start = Instant::now();
        let mut release = CloseRelease::default();
        release.note(CLOSE_RELEASE_BYTES as usize, start);
        assert_eq!(
            release.take_due(start + CLOSE_RELEASE_SETTLE),
            Some(CLOSE_RELEASE_BYTES)
        );
        // A close just before the cooldown ends would otherwise be released at
        // the cooldown boundary, before its own settle window passed.
        let closed =
            start + CLOSE_RELEASE_SETTLE + CLOSE_RELEASE_COOLDOWN - Duration::from_millis(200);
        release.note(CLOSE_RELEASE_BYTES as usize, closed);
        let cooldown_end = start + CLOSE_RELEASE_SETTLE + CLOSE_RELEASE_COOLDOWN;
        assert_eq!(release.take_due(cooldown_end), None);
        assert_eq!(
            release.take_due(closed + CLOSE_RELEASE_SETTLE),
            Some(CLOSE_RELEASE_BYTES)
        );
    }

    #[test]
    fn a_continuous_burst_still_releases_after_the_defer_cap() {
        let start = Instant::now();
        let mut release = CloseRelease::default();
        for step in 0..10u32 {
            let closed = start + Duration::from_millis(u64::from(step) * 300);
            release.note(CLOSE_RELEASE_BYTES as usize, closed);
        }
        // Every close pushed the deadline out, but not past the cap.
        assert_eq!(
            release.take_due(start + CLOSE_RELEASE_MAX_DEFER),
            Some(10 * CLOSE_RELEASE_BYTES)
        );
    }

    #[test]
    fn close_release_is_rate_limited_but_a_large_close_does_not_wait() {
        let start = Instant::now();
        let mut release = CloseRelease::default();
        release.note(CLOSE_RELEASE_BYTES as usize, start);
        assert_eq!(
            release.take_due(start + CLOSE_RELEASE_SETTLE),
            Some(CLOSE_RELEASE_BYTES)
        );

        // Within the cooldown a small batch waits for the cooldown to end.
        let closed = start + CLOSE_RELEASE_SETTLE;
        release.note(CLOSE_RELEASE_BYTES as usize, closed);
        assert_eq!(release.take_due(closed + CLOSE_RELEASE_COOLDOWN / 2), None);
        assert_eq!(
            release.take_due(closed + CLOSE_RELEASE_COOLDOWN),
            Some(CLOSE_RELEASE_BYTES)
        );

        // A forced batch only waits its shorter settle window.
        let forced = closed + CLOSE_RELEASE_COOLDOWN;
        release.note(CLOSE_RELEASE_FORCE_BYTES as usize, forced);
        release.note(CLOSE_RELEASE_BYTES as usize, forced);
        assert_eq!(
            release.take_due(forced + CLOSE_RELEASE_FORCE_SETTLE / 2),
            None
        );
        assert_eq!(
            release.take_due(forced + CLOSE_RELEASE_FORCE_SETTLE),
            Some(CLOSE_RELEASE_FORCE_BYTES + CLOSE_RELEASE_BYTES)
        );
    }

    #[test]
    fn close_release_wakes_the_loop_only_while_scheduled() {
        let start = Instant::now();
        let mut release = CloseRelease::default();
        // Below the threshold nothing is scheduled, so the loop may sleep.
        release.note(LARGE_WORK_BYTES / 2, start);
        assert_eq!(release.wake(), None);
        release.note(LARGE_WORK_BYTES / 2, start);
        assert_eq!(release.wake(), Some(start + CLOSE_RELEASE_SETTLE));
        assert_eq!(
            release.take_due(start + CLOSE_RELEASE_SETTLE),
            Some(CLOSE_RELEASE_BYTES)
        );
        assert_eq!(release.wake(), None);
    }

    #[test]
    fn close_release_saturates_and_ignores_empty_requests() {
        let now = Instant::now();
        let mut release = CloseRelease::default();
        assert_eq!(release.take_due(now), None);
        release.note(usize::MAX, now);
        release.note(usize::MAX, now);
        assert_eq!(
            release.take_due(now + CLOSE_RELEASE_FORCE_SETTLE),
            Some(u64::MAX)
        );

        let before = close_release_requests();
        request_close_release(LARGE_WORK_BYTES, 0);
        assert_eq!(close_release_requests(), before);
        request_close_release(LARGE_WORK_BYTES, LARGE_WORK_BYTES);
        assert_eq!(close_release_requests(), before + 1);
    }
}
