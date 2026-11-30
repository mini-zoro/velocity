//! Editor allocations that are too large to keep in libmalloc's free caches.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    ptr,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
};

mod vm_cache;

// Where large blocks live is decided once per process, by the first large
// allocation, before any large block exists. Every later alloc, realloc and
// dealloc reads the same answer, so each block is always released by the
// allocator that made it.
const ROUTE_UNDECIDED: u8 = 0;
const ROUTE_VM: u8 = 1;
const ROUTE_SYSTEM: u8 = 2;
static ROUTE: AtomicU8 = AtomicU8::new(ROUTE_UNDECIDED);

// Low enough to catch document-sized work buffers, high enough to leave
// ordinary editor allocations on libmalloc's fast path.
const VM_THRESHOLD: usize = 512 * 1024;
// Every supported macOS page size is a multiple of 4 KiB. More unusually
// aligned layouts stay with System, even when their size is above the threshold.
const VM_ALIGNMENT: usize = 4096;
static MAPPED_VM_BYTES: AtomicUsize = AtomicUsize::new(0);
static CACHE: vm_cache::VmCache = vm_cache::VmCache::new();

/// A global allocator: large, normally aligned Rust blocks use anonymous
/// mappings. All other allocations use the process's normal allocator.
/// Rust blocks must be released through this allocator, not a C `free` callback.
#[derive(Debug)]
pub struct EditorAllocator;

/// Whether large blocks get their own mappings in this process. Only xzone
/// malloc (macOS 26 and later) needs them: it keeps freed pages until its own
/// deferred reclaim runs, and its pressure relief does nothing. The magazine
/// allocator of earlier releases returns large freed blocks itself, and taking
/// them away leaves its medium zone's free pages dirty, which costs more than
/// it saves. There every block stays with System, as before.
pub fn maps_large_blocks() -> bool {
    match ROUTE.load(Ordering::Relaxed) {
        ROUTE_VM => true,
        ROUTE_SYSTEM => false,
        _ => decide_route(),
    }
}

#[cold]
#[inline(never)]
fn decide_route() -> bool {
    // Unit tests exercise the mapping path on every release.
    let vm = cfg!(test) || default_zone_is_xzone();
    // Every thread computes the same answer, so a racing store is harmless.
    ROUTE.store(if vm { ROUTE_VM } else { ROUTE_SYSTEM }, Ordering::Relaxed);
    vm
}

/// The leading fields of `malloc_zone_t` in <malloc/malloc.h>.
#[repr(C)]
struct ZoneHead {
    _functions: [*const libc::c_void; 12],
    introspect: *const IntrospectionHead,
    version: libc::c_uint,
}

/// The leading fields of `malloc_introspection_t`: 16 function pointers, then
/// `zone_type`, which zones of version 14 and later provide.
#[repr(C)]
struct IntrospectionHead {
    _functions: [*const libc::c_void; 16],
    zone_type: libc::c_uint,
}

const _: () = {
    assert!(std::mem::offset_of!(ZoneHead, introspect) == 96);
    assert!(std::mem::offset_of!(ZoneHead, version) == 104);
    assert!(std::mem::offset_of!(IntrospectionHead, zone_type) == 128);
};

fn default_zone_is_xzone() -> bool {
    const MALLOC_ZONE_TYPE_XZONE: libc::c_uint = 1;
    const MALLOC_ZONE_TYPE_PGM: libc::c_uint = 2;
    const MALLOC_ZONE_TYPE_SANITIZER: libc::c_uint = 3;
    unsafe extern "C" {
        fn malloc_get_all_zones(
            task: libc::mach_port_t,
            reader: *const libc::c_void,
            addresses: *mut *mut libc::uintptr_t,
            count: *mut libc::c_uint,
        ) -> libc::kern_return_t;
    }
    let mut addresses = ptr::null_mut();
    let mut count = 0;
    // SAFETY: with this task and no reader, libmalloc returns its own registered
    // zone array in place; nothing is allocated or copied.
    #[allow(deprecated)]
    let status = unsafe {
        malloc_get_all_zones(
            libc::mach_task_self(),
            ptr::null(),
            &mut addresses,
            &mut count,
        )
    };
    if status != 0 || addresses.is_null() {
        return false;
    }
    let zone_type = |index: libc::c_uint| {
        if index >= count {
            return None;
        }
        // SAFETY: index is within the registered zone array, whose entries are
        // live zones; their introspection tables carry zone_type from version 14.
        unsafe {
            let zone = *addresses.add(index as usize) as *const ZoneHead;
            if zone.is_null() || (*zone).version < 14 || (*zone).introspect.is_null() {
                return None;
            }
            Some((*(*zone).introspect).zone_type)
        }
    };
    match zone_type(0) {
        Some(MALLOC_ZONE_TYPE_XZONE) => true,
        // Guard and sanitizer zones wrap the default zone, which stays registered next.
        Some(MALLOC_ZONE_TYPE_PGM | MALLOC_ZONE_TYPE_SANITIZER) => {
            zone_type(1) == Some(MALLOC_ZONE_TYPE_XZONE)
        }
        _ => false,
    }
}

/// Whether a large block with this alignment lives in its own mapping.
#[inline]
fn maps_alignment(align: usize) -> bool {
    align <= VM_ALIGNMENT && maps_large_blocks()
}

pub(crate) fn mapped_vm_bytes() -> u64 {
    // Includes free mappings still held in the reuse cache.
    MAPPED_VM_BYTES.load(Ordering::Relaxed) as u64
}

pub(crate) fn has_cached_vm() -> bool {
    CACHE.has_blocks()
}

pub(crate) fn flush_cached_vm() -> usize {
    CACHE.flush()
}

fn page_size() -> usize {
    unsafe extern "C" {
        fn getpagesize() -> libc::c_int;
    }
    // SAFETY: Darwin returns the process's fixed power-of-two VM page size.
    unsafe { getpagesize() as usize }
}

fn round_to_pages(size: usize, page: usize) -> usize {
    // Layout sizes are at most isize::MAX; rounding fits in usize.
    (size + page - 1) & !(page - 1)
}

#[inline]
fn allocate_vm<const ZEROED: bool>(cache: &vm_cache::VmCache, size: usize) -> *mut u8 {
    let bytes = round_to_pages(size, page_size());
    let reused = cache.take(bytes);
    if !reused.is_null() {
        if ZEROED {
            // SAFETY: the cache transferred an exclusive mapping at least size bytes long.
            unsafe { reused.write_bytes(0, size) };
        }
        return reused;
    }
    map_vm(bytes)
}

fn map_vm(bytes: usize) -> *mut u8 {
    // SAFETY: no fixed address, file, or existing allocation is involved.
    let address = unsafe {
        libc::mmap(
            ptr::null_mut(),
            bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    if address == libc::MAP_FAILED {
        return ptr::null_mut();
    }
    if address.is_null() {
        // A successful mapping at address zero cannot be returned by GlobalAlloc.
        // SAFETY: this is the mapping just obtained above.
        unsafe { libc::munmap(address, bytes) };
        return ptr::null_mut();
    }
    MAPPED_VM_BYTES.fetch_add(bytes, Ordering::Relaxed);
    address.cast()
}

#[inline]
unsafe fn deallocate_vm(address: *mut u8, size: usize) {
    let bytes = round_to_pages(size, page_size());
    // SAFETY: the caller transfers a unique mapping of this length.
    if !unsafe { CACHE.insert(address, bytes) } {
        // SAFETY: on rejection, we still own the original mapping.
        unsafe { unmap_vm(address, bytes) };
    }
}

/// Unmaps a whole mapping or a page-aligned suffix and returns bytes released.
/// The caller must own the range and it must be included in MAPPED_VM_BYTES.
unsafe fn unmap_vm(address: *mut u8, bytes: usize) -> usize {
    // SAFETY: the caller guarantees a valid range of our own mmap pages.
    if unsafe { libc::munmap(address.cast(), bytes) } != 0 {
        return 0;
    }
    MAPPED_VM_BYTES.fetch_sub(bytes, Ordering::Relaxed);
    bytes
}

// SAFETY: the layout, together with the process route that is fixed before the
// first large block exists, determines the backing allocator. mmap never falls
// back to malloc and provides the required alignment. Fresh pages are zeroed by
// Darwin; alloc_zeroed clears recycled pages before returning them.
// Each successful realloc transfers ownership, and null leaves the old block live.
unsafe impl GlobalAlloc for EditorAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() < VM_THRESHOLD {
            // SAFETY: forwarded unchanged from the caller.
            unsafe { System.alloc(layout) }
        } else {
            // SAFETY: forwarded unchanged from the caller.
            unsafe { allocate_large::<false>(layout) }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.size() < VM_THRESHOLD {
            // SAFETY: forwarded unchanged from the caller.
            unsafe { System.alloc_zeroed(layout) }
        } else {
            // SAFETY: forwarded unchanged from the caller.
            unsafe { allocate_large::<true>(layout) }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, address: *mut u8, layout: Layout) {
        if layout.size() < VM_THRESHOLD {
            // SAFETY: this layout uniquely selects System.
            unsafe { System.dealloc(address, layout) };
        } else {
            // SAFETY: address and its actual layout are forwarded unchanged.
            unsafe { deallocate_large(address, layout) };
        }
    }

    #[inline]
    unsafe fn realloc(&self, address: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // VM_THRESHOLD is a power of two, so this tests both sizes at once.
        if (layout.size() | size) < VM_THRESHOLD {
            // SAFETY: both layouts select System, and the caller guarantees they're valid.
            unsafe { System.realloc(address, layout, size) }
        } else {
            // SAFETY: the caller supplies a valid block, layout, and nonzero size.
            unsafe { self.resize_large(address, layout, size) }
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn allocate_large<const ZEROED: bool>(layout: Layout) -> *mut u8 {
    if maps_alignment(layout.align()) {
        allocate_vm::<ZEROED>(&CACHE, layout.size())
    } else if ZEROED {
        // SAFETY: forwarded unchanged from the caller.
        unsafe { System.alloc_zeroed(layout) }
    } else {
        // SAFETY: forwarded unchanged from the caller.
        unsafe { System.alloc(layout) }
    }
}

#[cold]
#[inline(never)]
unsafe fn deallocate_large(address: *mut u8, layout: Layout) {
    if maps_alignment(layout.align()) {
        // SAFETY: this layout and the fixed process route select mmap, with no
        // malloc fallback.
        unsafe { deallocate_vm(address, layout.size()) };
    } else {
        // SAFETY: this layout or the process route selected System, and the
        // arguments are unchanged.
        unsafe { System.dealloc(address, layout) };
    }
}

impl EditorAllocator {
    #[cold]
    #[inline(never)]
    unsafe fn resize_large(&self, address: *mut u8, old: Layout, size: usize) -> *mut u8 {
        if !maps_alignment(old.align()) {
            // SAFETY: the alignment or the process route selects System for both sizes.
            return unsafe { System.realloc(address, old, size) };
        }
        if old.size().min(size) >= VM_THRESHOLD {
            let page = page_size();
            let old_bytes = round_to_pages(old.size(), page);
            let new_bytes = round_to_pages(size, page);
            if new_bytes == old_bytes {
                return address;
            }
            if new_bytes < old_bytes {
                // SAFETY: new_bytes is a page boundary within the old mapping.
                // The allocation keeps its prefix; no spare owns these tail pages.
                let released = unsafe { unmap_vm(address.add(new_bytes), old_bytes - new_bytes) };
                return if released != 0 {
                    address
                } else {
                    ptr::null_mut()
                };
            }
        }
        // Growing beyond the mapped pages or changing backing allocators needs
        // a disjoint allocation. Never replace another mapping to extend this one.
        // SAFETY: realloc requires size with the old alignment to form a valid layout.
        let new = unsafe { Layout::from_size_align_unchecked(size, old.align()) };
        // SAFETY: new is a valid nonzero-size layout.
        let replacement = unsafe { self.alloc(new) };
        if !replacement.is_null() {
            // SAFETY: the blocks are disjoint and the copied prefix fits both.
            // Copy through raw pointers, which permits uninitialized bytes in the block.
            unsafe {
                ptr::copy_nonoverlapping(address, replacement, old.size().min(new.size()));
                self.dealloc(address, old);
            }
        }
        replacement
    }
}

#[cfg(test)]
mod tests;
