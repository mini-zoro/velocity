use super::{VM_ALIGNMENT, unmap_vm};
use std::{
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};

const TAG_MASK: usize = VM_ALIGNMENT - 1;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const SLOTS: usize = 2;
const _: () = assert!(MAX_BYTES / VM_ALIGNMENT <= TAG_MASK);

/// An exact-length spare mapping cache. At most 2 MiB per slot, 4 MiB overall.
pub(super) struct VmCache([AtomicPtr<u8>; SLOTS]);

impl VmCache {
    pub(super) const fn new() -> Self {
        Self([const { AtomicPtr::new(ptr::null_mut()) }; SLOTS])
    }

    pub(super) fn take(&self, bytes: usize) -> *mut u8 {
        if bytes <= MAX_BYTES {
            let tag = bytes / VM_ALIGNMENT;
            for slot in &self.0 {
                let saved = slot.load(Ordering::Relaxed);
                // A tag counts 4-KiB units of the already OS-page-rounded length.
                if saved.addr() & TAG_MASK == tag
                    && let Ok(owned) = slot.compare_exchange(
                        saved,
                        ptr::null_mut(),
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                {
                    return owned.map_addr(|addr| addr & !TAG_MASK);
                }
            }
        }
        ptr::null_mut()
    }

    /// Insert a unique, accounted mapping with an OS-page-rounded length.
    /// On success the slot owns it; on failure the caller still does.
    pub(super) unsafe fn insert(&self, address: *mut u8, bytes: usize) -> bool {
        if bytes > MAX_BYTES {
            return false;
        }
        let tagged = address.map_addr(|addr| addr | (bytes / VM_ALIGNMENT));
        self.0.iter().any(|slot| {
            slot.compare_exchange(
                ptr::null_mut(),
                tagged,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_ok()
        })
    }

    pub(super) fn has_blocks(&self) -> bool {
        self.0
            .iter()
            .any(|slot| !slot.load(Ordering::Relaxed).is_null())
    }

    pub(super) fn flush(&self) -> usize {
        self.0
            .iter()
            .map(|slot| {
                let tagged = slot.swap(ptr::null_mut(), Ordering::Acquire);
                if tagged.is_null() {
                    return 0;
                }
                let bytes = (tagged.addr() & TAG_MASK) * VM_ALIGNMENT;
                let address = tagged.map_addr(|addr| addr & !TAG_MASK);
                // SAFETY: swap transferred exclusive ownership of this cache entry.
                unsafe { unmap_vm(address, bytes) }
            })
            .sum()
    }
}
