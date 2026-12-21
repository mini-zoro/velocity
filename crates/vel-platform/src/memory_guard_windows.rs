use crate::MemoryPressure;
use std::{
    cell::{Cell, RefCell},
    mem::size_of,
    ptr::NonNull,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        Memory::{
            CreateMemoryResourceNotification, GetProcessHeap, HeapCompact,
            LowMemoryResourceNotification, QueryMemoryResourceNotification,
        },
        ProcessStatus::{EmptyWorkingSet, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        Threading::GetCurrentProcess,
    },
};

pub(crate) struct PressureSource {
    handle: HANDLE,
    next: Cell<Option<Instant>>,
    warned: Cell<bool>,
}

impl PressureSource {
    pub(crate) fn new() -> Option<Self> {
        // SAFETY: the returned non-null handle is owned and closed by Drop.
        let handle = NonNull::new(unsafe {
            CreateMemoryResourceNotification(LowMemoryResourceNotification)
        })?;
        Some(Self {
            handle: handle.as_ptr(),
            next: Cell::new(None),
            warned: Cell::new(false),
        })
    }

    pub(crate) fn poll(&self, now: Instant) -> Option<MemoryPressure> {
        if self.next.get().is_some_and(|next| now < next) {
            return None;
        }
        self.next.set(Some(now + Duration::from_secs(5)));
        let mut low = 0;
        // SAFETY: the handle is live, and low is a writable BOOL.
        if unsafe { QueryMemoryResourceNotification(self.handle, &mut low) } == 0 {
            return None;
        }
        // The Win32 notification is level-triggered and has no critical tier.
        let was_low = self.warned.replace(low != 0);
        (low != 0 && !was_low).then_some(MemoryPressure::Warning)
    }
}

impl Drop for PressureSource {
    fn drop(&mut self) {
        // SAFETY: this owns the successful CreateMemoryResourceNotification result.
        unsafe { CloseHandle(self.handle) };
    }
}

pub(crate) fn footprint() -> Option<u64> {
    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    // SAFETY: PSAPI uses cb to select the extended layout. The process pseudo-handle
    // can be queried here without opening or closing a handle.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), size) };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

pub(crate) fn compact_heap() {
    // SAFETY: the standard process heap remains live for the process lifetime;
    // flags=0 keeps the default serialization.
    unsafe {
        let heap = GetProcessHeap();
        if !heap.is_null() {
            HeapCompact(heap, 0);
        }
    }
}

thread_local! {
    static CLOSE_RELEASE: RefCell<crate::memory_pressure::CloseRelease> = RefCell::default();
}

/// Records bytes freed by a closed tab or window. The compaction itself runs
/// later, from [`flush_close_release`] on the UI thread's poll: by then the
/// highlight, analysis and layout workers have dropped their snapshots of the
/// closed document, so the pages are actually free.
pub(crate) fn request_close_release(bytes: usize) {
    let now = Instant::now();
    CLOSE_RELEASE.with_borrow_mut(|release| release.note(bytes, now));
}

/// Startup allocates configuration, compiled themes and the first-frame scene
/// that are freed before the first present. Windows keeps freed heap pages
/// resident until asked, so schedule the same deferred compaction and working
/// set trim a closed tab gets, once the first frame has settled.
pub(crate) fn request_startup_release() {
    request_close_release(crate::memory_pressure::LARGE_WORK_BYTES);
}

/// A closed window always frees at least its surface, frame buffers and the
/// thread's document caches, even when the platform layer cannot measure them.
/// Non-interactive processes (benchmarks, helpers) do not run the relief.
pub(crate) fn request_window_close_release() {
    if crate::memory_pressure::enabled() {
        request_close_release(crate::memory_pressure::LARGE_WORK_BYTES);
    }
}

/// Matches the watchdog's quiet period: no purge while the user is typing, or
/// the next frame faults the same pages straight back in.
pub(crate) const CLOSE_RELEASE_QUIET: Duration = Duration::from_millis(750);

/// Performs the deferred close-driven release once its settle window passed and
/// the user is not typing. Returns the bytes it accounted for; cheap to call on
/// every poll tick.
pub(crate) fn flush_close_release(now: Instant, quiet: bool) -> Option<u64> {
    if !quiet {
        return None;
    }
    let released = CLOSE_RELEASE.with_borrow_mut(|release| release.take_due(now));
    if released.is_some() {
        compact_heap();
        trim_working_set();
    }
    released
}

/// When the deferred close release becomes due, so the event loop can wake for
/// it. The loop otherwise sleeps until the next message, and an editor left
/// alone after closing a tab would keep the pages until the user moved the
/// mouse.
pub(crate) fn close_release_due() -> Option<Instant> {
    CLOSE_RELEASE.with_borrow(crate::memory_pressure::CloseRelease::wake)
}

pub(crate) fn trim_working_set() {
    // SAFETY: GetCurrentProcess is a pseudo-handle with the access right
    // EmptyWorkingSet needs. The call moves this process's resident pages to
    // standby; it does not touch another process or the pagefile.
    unsafe {
        EmptyWorkingSet(GetCurrentProcess());
    }
}
