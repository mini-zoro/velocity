//! Safe zero-copy UTF-8 slices backed by read-only private memory mappings.
use memmap2::Mmap;
use std::{
    fmt,
    fs::File,
    io,
    ops::Range,
    panic::{RefUnwindSafe, UnwindSafe},
    sync::Arc,
};

/// Read-only memory mapping over an immutable private snapshot file.
///
/// Field drop order is load-bearing: `map` is unmapped before `_guard` drops,
/// ensuring any temporary file handle or directory outlives the OS mapping.
pub struct MappedFile {
    map: Mmap,
    _guard: Box<dyn Send + Sync + UnwindSafe + RefUnwindSafe + fmt::Debug>,
}

impl fmt::Debug for MappedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedFile")
            .field("len", &self.map.len())
            .finish_non_exhaustive()
    }
}

impl MappedFile {
    /// Maps an immutable private file read-only and retains `guard` until after unmap.
    ///
    /// # Safety
    /// The caller must guarantee that the underlying file's contents and length
    /// cannot be modified or truncated for the entire lifetime of the returned
    /// `MappedFile` (for example, an unlinked copy or copy-on-write clone whose
    /// descriptor is never written to again).
    pub unsafe fn from_immutable_file(
        file: &File,
        guard: impl Send + Sync + UnwindSafe + RefUnwindSafe + fmt::Debug + 'static,
    ) -> io::Result<Self> {
        // SAFETY: Caller guarantees the backing file is immutable for the
        // lifetime of `Self`, and `map` is declared before `_guard`.
        let map = unsafe { Mmap::map(file)? };
        Ok(Self {
            map,
            _guard: Box::new(guard),
        })
    }

    /// Maps an owned immutable private file read-only.
    ///
    /// On Unix, the descriptor is closed immediately after `mmap` succeeds so
    /// no writable handle to the private inode remains open (the kernel keeps
    /// the unlinked inode alive until `munmap`). On Windows, the handle is
    /// retained in `_guard` until after unmap so `FILE_FLAG_DELETE_ON_CLOSE`
    /// cleans up the scratch file once unmapped.
    ///
    /// # Safety
    /// Same invariants as [`Self::from_immutable_file`].
    pub unsafe fn from_immutable_owned(file: File) -> io::Result<Self> {
        // SAFETY: Caller guarantees the backing file is immutable for the
        // lifetime of `Self`, and `map` is declared before `_guard`.
        let map = unsafe { Mmap::map(&file)? };
        #[cfg(unix)]
        {
            drop(file);
            Ok(Self {
                map,
                _guard: Box::new(()),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                map,
                _guard: Box::new(file),
            })
        }
    }

    /// Raw mapped bytes.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.map
    }

    /// Total mapped length in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the mapping is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Hints to the OS kernel that the mapping will be scanned sequentially.
    pub fn advise_sequential(&self) {
        #[cfg(unix)]
        {
            let _ = self.map.advise(memmap2::Advice::Sequential);
        }
    }

    /// Hints to the OS kernel that scanned pages can be dropped from resident
    /// page tables and future accesses will be viewport-localized / random.
    pub fn finish_scan(&self) {
        #[cfg(unix)]
        {
            // SAFETY: `self.map` is a read-only mapping (`PROT_READ`) over an
            // immutable file, so no dirty private pages exist to discard; any
            // subsequent read transparently re-faults the identical file bytes.
            let _ = unsafe {
                self.map
                    .unchecked_advise(memmap2::UncheckedAdvice::DontNeed)
            };
            let _ = self.map.advise(memmap2::Advice::Random);
        }
    }

    /// Validates UTF-8 over `range` and returns a zero-copy [`vel_text::Backing`].
    pub fn slice_utf8(
        self: &Arc<Self>,
        range: Range<usize>,
    ) -> Result<MappedSlice, std::str::Utf8Error> {
        let _ = std::str::from_utf8(&self.map[range.clone()])?;
        Ok(MappedSlice {
            file: self.clone(),
            range,
        })
    }

    /// Returns a zero-copy [`vel_text::Backing`] over an already-validated UTF-8 `range`.
    ///
    /// # Safety
    /// `self.as_bytes()[range]` must be valid UTF-8 and in bounds.
    pub unsafe fn slice_utf8_unchecked(self: &Arc<Self>, range: Range<usize>) -> MappedSlice {
        debug_assert!(range.start <= range.end && range.end <= self.map.len());
        MappedSlice {
            file: self.clone(),
            range,
        }
    }
}

/// Validated UTF-8 sub-range of a [`MappedFile`], implementing [`vel_text::Backing`].
#[derive(Clone, Debug)]
pub struct MappedSlice {
    file: Arc<MappedFile>,
    range: Range<usize>,
}

impl AsRef<str> for MappedSlice {
    #[inline]
    fn as_ref(&self) -> &str {
        // SAFETY: `MappedSlice` is only constructed over valid UTF-8 bytes of
        // an immutable private `MappedFile`.
        unsafe { std::str::from_utf8_unchecked(&self.file.as_bytes()[self.range.clone()]) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Write,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use vel_text::Text;

    static SERIAL: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn mapped_slice_backs_zero_copy_vel_text_and_unmaps_before_guard() {
        #[derive(Debug)]
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let path = std::env::temp_dir().join(format!(
            "vel-mapped-test-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let content = "hello 世界 🦀\nline two\n".repeat(4000);
        {
            let mut file = File::create(&path).unwrap();
            file.write_all(content.as_bytes()).unwrap();
        }
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let file = File::open(&path).unwrap();
        // SAFETY: Test owns this unique file and removes it only after unmap.
        let mapped = Arc::new(
            unsafe { MappedFile::from_immutable_file(&file, DropFlag(dropped.clone())) }.unwrap(),
        );
        drop(file);
        let slice = mapped.slice_utf8(0..mapped.len()).unwrap();
        let text = Text::from_backing(Arc::new(slice));
        assert_eq!(text.to_string(), content);
        assert_eq!(text.line_index_bytes(), 0);
        assert!(text.estimated_storage_bytes() < content.len() / 10);
        drop(mapped);
        assert!(!dropped.load(Ordering::SeqCst));
        drop(text);
        assert!(dropped.load(Ordering::SeqCst));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn from_immutable_owned_reads_unlinked_file_after_descriptor_closes() {
        let path = std::env::temp_dir().join(format!(
            "vel-mapped-owned-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let content = "owned mapping survives fd close\n".repeat(2000);
        {
            let mut file = File::create(&path).unwrap();
            file.write_all(content.as_bytes()).unwrap();
        }
        let file = File::open(&path).unwrap();
        #[cfg(unix)]
        fs::remove_file(&path).unwrap();
        // SAFETY: Unique private file (unlinked on Unix before mapping).
        let mapped = Arc::new(unsafe { MappedFile::from_immutable_owned(file) }.unwrap());
        let slice = mapped.slice_utf8(0..mapped.len()).unwrap();
        let text = Text::from_backing(Arc::new(slice));
        assert_eq!(text.to_string(), content);
        drop(text);
        drop(mapped);
        #[cfg(not(unix))]
        let _ = fs::remove_file(path);
    }
}
