//! Test-only global allocator that counts live heap bytes, for memory soak tests.
//!
//! Rust allocations in the test binary go through here before reaching the same
//! allocator as the release build. The counters are process-wide, so soak tests run alone:
//! `cargo test -p velocity --bin velocity -- --ignored --test-threads=1 memory_soak`.
use std::{
    alloc::{GlobalAlloc, Layout},
    sync::atomic::{AtomicIsize, AtomicUsize, Ordering},
};

pub(crate) struct Counting;

#[cfg(target_os = "macos")]
const INNER: vel_platform::allocator::EditorAllocator = vel_platform::allocator::EditorAllocator;
#[cfg(not(target_os = "macos"))]
const INNER: std::alloc::System = std::alloc::System;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn grew(by: isize) {
    let now = LIVE.fetch_add(by, Ordering::Relaxed) + by;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: all methods forward to the release allocator with the caller's layout
// unchanged; tracking does not access or change the allocated memory.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; see the impl comment.
        let pointer = unsafe { INNER.alloc(layout) };
        CALLS.fetch_add(1, Ordering::Relaxed);
        if !pointer.is_null() {
            grew(layout.size() as isize);
            sites::on_alloc(pointer as usize, layout.size());
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; see the impl comment.
        let pointer = unsafe { INNER.alloc_zeroed(layout) };
        CALLS.fetch_add(1, Ordering::Relaxed);
        if !pointer.is_null() {
            grew(layout.size() as isize);
            sites::on_alloc(pointer as usize, layout.size());
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // Before the block can be reused by another thread's allocation.
        sites::on_free(pointer as usize);
        // SAFETY: forwarded unchanged; see the impl comment.
        unsafe { INNER.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged; see the impl comment.
        let moved = unsafe { INNER.realloc(pointer, layout, size) };
        CALLS.fetch_add(1, Ordering::Relaxed);
        if !moved.is_null() {
            grew(size as isize - layout.size() as isize);
            sites::on_free(pointer as usize);
            sites::on_alloc(moved as usize, size);
        }
        moved
    }
}

/// Heap bytes currently allocated by the whole test process.
pub(crate) fn live_bytes() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// Highest live heap since the last `reset_peak`.
pub(crate) fn peak_bytes() -> isize {
    PEAK.load(Ordering::Relaxed)
}

pub(crate) fn reset_peak() {
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Allocation and reallocation calls made by the whole test process so far.
pub(crate) fn allocation_calls() -> usize {
    CALLS.load(Ordering::Relaxed)
}

/// Probe-only allocation-site tracking for the `memory_probe_*` tests: while `TRACK` is
/// set, every allocation records its call stack (frame-pointer walk, no allocation) and
/// `report` groups the ones still live by call site. In-process only; no debugger.
#[cfg(not(target_os = "macos"))]
pub(crate) mod sites {
    pub(crate) fn on_alloc(_pointer: usize, _size: usize) {}
    pub(crate) fn on_free(_pointer: usize) {}
}
#[cfg(target_os = "macos")]
pub(crate) mod sites {
    use std::{
        cell::Cell,
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    const FRAMES: usize = 24;
    pub(crate) static TRACK: AtomicBool = AtomicBool::new(false);
    /// Live tracked blocks: address -> (size, return addresses).
    type Blocks = HashMap<usize, (usize, [usize; FRAMES])>;
    static TABLE: Mutex<Option<Blocks>> = Mutex::new(None);
    thread_local! { static INSIDE: Cell<bool> = const { Cell::new(false) }; }
    unsafe extern "C" {
        fn backtrace(buffer: *mut *mut std::ffi::c_void, size: i32) -> i32;
    }
    fn guarded(f: impl FnOnce()) {
        if INSIDE
            .try_with(|inside| inside.replace(true))
            .unwrap_or(true)
        {
            return;
        }
        f();
        let _ = INSIDE.try_with(|inside| inside.set(false));
    }
    pub(crate) fn on_alloc(pointer: usize, size: usize) {
        if !TRACK.load(Ordering::Relaxed) {
            return;
        }
        guarded(|| {
            let mut frames = [std::ptr::null_mut(); FRAMES];
            // SAFETY: the buffer holds FRAMES entries.
            let n = unsafe { backtrace(frames.as_mut_ptr(), FRAMES as i32) } as usize;
            let mut pcs = [0usize; FRAMES];
            for i in 0..n.min(FRAMES) {
                pcs[i] = frames[i] as usize;
            }
            if let Ok(mut table) = TABLE.lock() {
                table
                    .get_or_insert_with(HashMap::new)
                    .insert(pointer, (size, pcs));
            }
        });
    }
    pub(crate) fn on_free(pointer: usize) {
        if !TRACK.load(Ordering::Relaxed) {
            return;
        }
        guarded(|| {
            if let Ok(mut table) = TABLE.lock()
                && let Some(table) = table.as_mut()
            {
                table.remove(&pointer);
            }
        });
    }
    fn name(pc: usize) -> String {
        #[repr(C)]
        struct Info {
            fname: *const i8,
            fbase: *mut std::ffi::c_void,
            sname: *const i8,
            saddr: *mut std::ffi::c_void,
        }
        unsafe extern "C" {
            fn dladdr(addr: *const std::ffi::c_void, info: *mut Info) -> i32;
        }
        let mut info = Info {
            fname: std::ptr::null(),
            fbase: std::ptr::null_mut(),
            sname: std::ptr::null(),
            saddr: std::ptr::null_mut(),
        };
        // SAFETY: dladdr only reads the address and fills info.
        if unsafe { dladdr(pc as *const _, &mut info) } == 0 || info.sname.is_null() {
            return format!("{pc:#x}");
        }
        // SAFETY: dladdr returns a NUL-terminated symbol name.
        unsafe { std::ffi::CStr::from_ptr(info.sname) }
            .to_string_lossy()
            .into_owned()
    }
    /// Prints the surviving tracked allocations grouped by `depth` frames of call site.
    pub(crate) fn report(depth: usize, top: usize) {
        TRACK.store(false, Ordering::Relaxed);
        let table = TABLE.lock().unwrap().take().unwrap_or_default();
        let mut groups: HashMap<Vec<usize>, (usize, usize)> = HashMap::new();
        let minimum: usize = std::env::var("PROBE_SITE_MIN_BYTES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        for (size, pcs) in table.values().filter(|(size, _)| *size >= minimum) {
            // Skip the tracker, the allocator and alloc's own frames.
            let key: Vec<usize> = pcs
                .iter()
                .copied()
                .filter(|&p| p != 0)
                .skip(3)
                .take(depth)
                .collect();
            let entry = groups.entry(key).or_default();
            entry.0 += size;
            entry.1 += 1;
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|(_, (bytes, _))| std::cmp::Reverse(*bytes));
        let total: usize = groups.iter().map(|(_, (b, _))| b).sum();
        eprintln!("SITES total {total} bytes in {} groups", groups.len());
        for (key, (bytes, count)) in groups.into_iter().take(top) {
            eprintln!("SITE {bytes} bytes, {count} blocks");
            for pc in key {
                eprintln!("SITE   {}", name(pc));
            }
        }
    }
}
