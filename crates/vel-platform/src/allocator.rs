//! Editor allocations that are too large to keep in libmalloc's free caches.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

mod vm_cache;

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

// SAFETY: the layout alone determines the backing allocator. mmap never falls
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
    if layout.align() <= VM_ALIGNMENT {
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
    if layout.align() <= VM_ALIGNMENT {
        // SAFETY: this layout uniquely selects mmap, with no malloc fallback.
        unsafe { deallocate_vm(address, layout.size()) };
    } else {
        // SAFETY: this layout selected System, and the arguments are unchanged.
        unsafe { System.dealloc(address, layout) };
    }
}

impl EditorAllocator {
    #[cold]
    #[inline(never)]
    unsafe fn resize_large(&self, address: *mut u8, old: Layout, size: usize) -> *mut u8 {
        if old.align() > VM_ALIGNMENT {
            // SAFETY: the alignment selects System for both sizes.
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
