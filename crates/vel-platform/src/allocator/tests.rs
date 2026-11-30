use super::*;

struct Block {
    address: ptr::NonNull<u8>,
    layout: Layout,
}

// SAFETY: Block uniquely owns a block from the thread-safe global allocator.
unsafe impl Send for Block {}

impl Block {
    fn new(size: usize, align: usize, zeroed: bool) -> Self {
        let layout = Layout::from_size_align(size, align).unwrap();
        // SAFETY: requested sizes are all nonzero and the layout was validated.
        let address = unsafe {
            if zeroed {
                EditorAllocator.alloc_zeroed(layout)
            } else {
                EditorAllocator.alloc(layout)
            }
        };
        let address = ptr::NonNull::new(address).expect("allocate");
        assert_eq!(address.as_ptr().align_offset(align), 0);
        Self { address, layout }
    }

    fn fill(&mut self, byte: u8) {
        // SAFETY: the block is live and uniquely owned, and we write only within it.
        unsafe { self.address.as_ptr().write_bytes(byte, self.layout.size()) };
    }

    fn resize(&mut self, size: usize) {
        let layout = Layout::from_size_align(size, self.layout.align()).unwrap();
        // SAFETY: the block is live and both layouts are valid and nonzero.
        let address = unsafe { EditorAllocator.realloc(self.address.as_ptr(), self.layout, size) };
        self.address = ptr::NonNull::new(address).expect("reallocate");
        self.layout = layout;
        assert_eq!(address.align_offset(layout.align()), 0);
    }

    unsafe fn initialized_prefix(&self, len: usize) -> &[u8] {
        assert!(len <= self.layout.size());
        // SAFETY: live block, and the caller verified the prefix was initialized.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr(), len) }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: this unique owner has the current layout for a live block.
        unsafe { EditorAllocator.dealloc(self.address.as_ptr(), self.layout) };
    }
}

#[test]
fn realloc_crosses_threshold_both_ways_and_keeps_alignment() {
    for align in (0..=13).map(|bits| 1 << bits) {
        // Exercise System -> System, System -> VM, VM -> VM (both ways),
        // VM -> System and over-aligned blocks that stay with System.
        let mut block = Block::new(33, align, false);
        for size in [
            VM_THRESHOLD - 1,
            VM_THRESHOLD,
            3 * VM_THRESHOLD + 17,
            VM_THRESHOLD + 7,
            VM_THRESHOLD - 3,
            23,
        ] {
            block.fill(0xa5);
            let preserved = size.min(block.layout.size());
            block.resize(size);
            // SAFETY: this prefix was initialized before realloc.
            let prefix = unsafe { block.initialized_prefix(preserved) };
            assert!(prefix.iter().all(|&b| b == 0xa5));
        }
    }
}

#[test]
fn zeroed_blocks_are_zero_on_both_paths() {
    for size in [VM_THRESHOLD - 1, VM_THRESHOLD, VM_THRESHOLD + 19] {
        for align in [1, 16, 128, 4096, 8192] {
            Block::new(size, align, false).fill(0xff);
            let block = Block::new(size, align, true);
            // SAFETY: alloc_zeroed initialized every byte.
            let prefix = unsafe { block.initialized_prefix(size) };
            assert!(prefix.iter().all(|&b| b == 0));
        }
    }
}

#[test]
fn failed_realloc_leaves_original_block_live() {
    let mut block = Block::new(VM_THRESHOLD, 1, false);
    block.fill(0x87);
    // SAFETY: this is a valid nonzero layout and block, but far too large to map.
    let result = unsafe {
        EditorAllocator.realloc(block.address.as_ptr(), block.layout, isize::MAX as usize)
    };
    assert!(result.is_null());
    // SAFETY: failed realloc leaves the old initialized contents intact.
    let prefix = unsafe { block.initialized_prefix(VM_THRESHOLD) };
    assert!(prefix.iter().all(|&b| b == 0x87));
}

#[test]
fn vm_realloc_shrinks_in_place_and_grows_across_page_boundaries() {
    let page = page_size();
    let small = VM_THRESHOLD + 1;
    let mut block = Block::new(small + 3 * page, VM_ALIGNMENT, false);
    let original = block.address.as_ptr().addr();
    block.fill(0x5a);
    block.resize(small);
    assert_eq!(block.address.as_ptr().addr(), original);
    // SAFETY: the prefix was initialized before trimming the tail.
    let prefix = unsafe { block.initialized_prefix(small) };
    assert!(prefix.iter().all(|&b| b == 0x5a));
    block.resize(small + page - 1);
    assert_eq!(block.address.as_ptr().addr(), original);
    block.fill(0x38);
    block.resize(small + page);
    assert_ne!(block.address.as_ptr().addr(), original);
    // SAFETY: the initialized old allocation fits in the new one.
    let prefix = unsafe { block.initialized_prefix(small + page - 1) };
    assert!(prefix.iter().all(|&b| b == 0x38));
    block.resize(VM_THRESHOLD - 1);
    // SAFETY: this prefix was initialized before shrinking to the System path.
    let prefix = unsafe { block.initialized_prefix(VM_THRESHOLD - 1) };
    assert!(prefix.iter().all(|&b| b == 0x38));
}

#[test]
fn cache_requires_exact_rounded_length_and_zeroes_dirty_reuse() {
    let cache = vm_cache::VmCache::new();
    let bytes = VM_THRESHOLD + page_size();
    let dirty = map_vm(bytes);
    assert!(!dirty.is_null());
    // SAFETY: dirty is our accounted, page-rounded mapping.
    unsafe {
        dirty.write_bytes(0xdd, bytes);
        assert!(cache.insert(dirty, bytes));
    }
    assert!(cache.take(VM_THRESHOLD).is_null());
    let size = VM_THRESHOLD + 1;
    let clean = allocate_vm::<true>(&cache, size);
    assert_eq!(clean, dirty);
    // SAFETY: allocation transferred ownership and wrote exactly size zero bytes.
    unsafe {
        assert!(
            std::slice::from_raw_parts(clean, size)
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(unmap_vm(clean, bytes), bytes);
    }
    assert!(!cache.has_blocks());
}

#[test]
fn cache_caps_mappings_and_releases_each_slot_once() {
    const LIMIT: usize = 2 * 1024 * 1024;
    let cache = vm_cache::VmCache::new();
    // SAFETY: each map_vm call returns a distinct, accounted mapping of the stated length.
    unsafe {
        let large = LIMIT + page_size();
        for (bytes, expect_cached) in [(large, false), (LIMIT, true), (LIMIT, true), (LIMIT, false)]
        {
            let block = map_vm(bytes);
            assert!(!block.is_null());
            assert_eq!(cache.insert(block, bytes), expect_cached);
            if !expect_cached {
                assert_eq!(unmap_vm(block, bytes), bytes);
            }
        }
    }
    assert!(cache.has_blocks());
    assert_eq!(cache.flush(), 4 * 1024 * 1024);
    assert_eq!(cache.flush(), 0);
    assert!(!cache.has_blocks());
}

#[test]
fn allocator_concurrent_growth_and_cross_thread_free_stress() {
    const THREADS: usize = 8;
    let start = std::sync::Barrier::new(THREADS + 1);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            for _ in 0..256 {
                flush_cached_vm();
                std::thread::yield_now();
            }
        });
        for t in 0..THREADS {
            let mut block = Block::new(VM_THRESHOLD + t, 1 << (t + 5), false);
            block.fill(t as u8);
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for i in 0..96 {
                    let size = match i % 3 {
                        0 => VM_THRESHOLD / 2 + i * 93,
                        1 => VM_THRESHOLD + 17 * i,
                        _ => 2 * VM_THRESHOLD + 73 * i,
                    };
                    let kept = size.min(block.layout.size());
                    block.resize(size);
                    // SAFETY: fill initialized the old block; realloc preserves kept bytes.
                    let prefix = unsafe { block.initialized_prefix(kept) };
                    assert_eq!(prefix[0], t as u8);
                    assert_eq!(prefix[kept - 1], t as u8);
                    block.fill(t as u8);
                }
            });
        }
    });
}

#[test]
fn large_blocks_are_mapped_only_under_xzone_malloc() {
    // xzone malloc is the default from macOS 26 on Apple silicon; earlier
    // releases run the magazine allocator.
    let version = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .unwrap();
    let major: u32 = String::from_utf8_lossy(&version.stdout)
        .trim()
        .split('.')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let xzone = default_zone_is_xzone();
    eprintln!("macOS {major}: default zone is xzone = {xzone}");
    if major <= 15 {
        assert!(!xzone);
    } else if major >= 26 && cfg!(target_arch = "aarch64") {
        assert!(xzone);
    }
    // Repeated reads agree, so the process route never changes.
    assert_eq!(default_zone_is_xzone(), xzone);
    // Unit tests always exercise the mapping path.
    assert!(maps_large_blocks());
}
