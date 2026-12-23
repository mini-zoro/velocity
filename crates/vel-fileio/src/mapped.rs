//! Disk-backed large-file loading via private read-only memory mappings.
//!
//! Large files (>= `MAPPED_MIN_BYTES`) are backed by zero-copy `vel_text::Backing`
//! slices over an immutable private snapshot rather than copying the entire file
//! into the Rust heap:
//! - On macOS APFS and Linux Btrfs/XFS, LF-only UTF-8 files use an O(1) CoW
//!   clone (`fclonefileat` / `ioctl_ficlone`) immediately unlinked from disk.
//! - On Windows, non-CoW Unix filesystems, CRLF/CR files, or non-UTF-8 codecs,
//!   decoded LF-normalized UTF-8 is streamed into a private anonymous disk-backed
//!   scratch file (128 KiB buffer) and mapped read-only.
//!
//! External modification or truncation of the user's original path can never
//! affect the private snapshot (no `SIGBUS`), and atomic saves on Windows never
//! conflict with an open mapping on the target path.
use super::{
    DecodeAttempt, DecodeReader, DecodedContent, LineEnding, Progress, choose_line_ending,
    decoding::PREFIX_BYTES,
    identity::{Digest, DigestReader},
    progressive::CheckedReader,
};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use vel_largefile::{
    Cancellation, DocumentMetrics, LoadError, LoadOptions, LoadSnapshot, MappedFile,
};
use vel_text::Text;

/// Default size threshold for disk-backed mapped loading (16 MiB).
pub(crate) const MAPPED_MIN_BYTES: u64 = 16 * 1024 * 1024;
const BLOCK_BYTES: usize = 2 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static TEST_MIN_BYTES: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static INJECT_SCRATCH_WRITE_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn min_bytes() -> u64 {
    #[cfg(test)]
    if let Some(override_bytes) = TEST_MIN_BYTES.with(std::cell::Cell::get) {
        return override_bytes;
    }
    MAPPED_MIN_BYTES
}

#[cfg(test)]
pub(crate) fn with_min_bytes<T>(bytes: u64, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_MIN_BYTES.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_MIN_BYTES.with(|c| c.replace(Some(bytes)));
    let _reset = Reset(prev);
    f()
}

#[cfg(test)]
fn with_injected_scratch_write_fail<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            INJECT_SCRATCH_WRITE_FAIL.with(|c| c.set(self.0));
        }
    }
    let prev = INJECT_SCRATCH_WRITE_FAIL.with(|c| c.replace(true));
    let _reset = Reset(prev);
    f()
}

fn scratch_write(writer: &mut BufWriter<File>, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if INJECT_SCRATCH_WRITE_FAIL.with(std::cell::Cell::get) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "injected scratch write failure",
        ));
    }
    writer.write_all(bytes)
}

pub(crate) enum SyncError {
    InvalidData(String),
    Other(String),
}

/// Returns candidate disk-backed directories for private snapshot files.
///
/// On Linux, `/tmp` (and sometimes custom `XDG_CACHE_HOME` / `HOME`) may be
/// mounted on `tmpfs` (RAM-backed). Skip `TMPFS_MAGIC` (`0x01021994`) mounts
/// when disk-backed candidates exist, and try each candidate in order so an
/// unwritable directory automatically falls through to the next candidate.
fn snapshot_roots() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "linux")]
    {
        const TMPFS_MAGIC: u64 = 0x0102_1994;
        let is_tmpfs = |dir: &std::path::Path| {
            rustix::fs::statfs(dir)
                .map(|stat| u64::try_from(stat.f_type).is_ok_and(|ty| ty == TMPFS_MAGIC))
                .unwrap_or(false)
        };
        let mut candidates = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                candidates.push(p.join("velocity").join("mapped"));
            }
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            let p = PathBuf::from(home);
            if p.is_absolute() {
                candidates.push(p.join(".cache").join("velocity").join("mapped"));
            }
        }
        candidates.push(PathBuf::from("/var/tmp"));
        candidates.push(std::env::temp_dir());
        for dir in candidates {
            if (dir.is_dir() || std::fs::create_dir_all(&dir).is_ok()) && !is_tmpfs(&dir) {
                dirs.push(dir);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        dirs.push(std::env::temp_dir());
    }
    dirs
}

fn open_scratch_file() -> Option<File> {
    for root in snapshot_roots() {
        if let Ok(file) = tempfile::tempfile_in(&root) {
            return Some(file);
        }
    }
    None
}

/// Attempts an O(1) copy-on-write private snapshot of `source`, unlinked before
/// returning so even `SIGKILL` leaves zero orphan files.
fn try_cow_snapshot(source: &File) -> Option<Arc<MappedFile>> {
    #[cfg(target_os = "macos")]
    {
        for root in snapshot_roots() {
            let Ok(dir) = File::open(&root) else {
                continue;
            };
            let mut builder = tempfile::Builder::new();
            builder.prefix(".vel-map-");
            let Ok(clone) = builder.make_in(&root, |path| {
                rustix::fs::fclonefileat(source, &dir, path, rustix::fs::CloneFlags::NOOWNERCOPY)
                    .map_err(io::Error::from)
            }) else {
                continue;
            };
            let Ok(cloned_file) = File::open(clone.path()) else {
                continue;
            };
            // Unlink the directory entry immediately; `from_immutable_owned` maps
            // and closes the descriptor, leaving the unlinked CoW inode alive
            // purely via the kernel VM mapping until `munmap`.
            drop(clone);
            if cloned_file.metadata().ok().is_none_or(|m| m.len() == 0) {
                return None;
            }
            // SAFETY: `cloned_file` is an unlinked, read-only private CoW clone of
            // `source`. No writer can open, modify, or truncate it.
            if let Ok(mapped) = unsafe { MappedFile::from_immutable_owned(cloned_file) } {
                return Some(Arc::new(mapped));
            }
        }
        None
    }
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "sparc", target_arch = "sparc64"))
    ))]
    {
        for root in snapshot_roots() {
            let Ok(dst) = tempfile::tempfile_in(&root) else {
                continue;
            };
            if rustix::fs::ioctl_ficlone(&dst, source).is_err() {
                continue;
            }
            if dst.metadata().ok().is_none_or(|m| m.len() == 0) {
                return None;
            }
            // SAFETY: `dst` is an unlinked anonymous file whose extents were cloned
            // from `source`; `from_immutable_owned` maps it read-only and closes
            // the writable descriptor immediately after `mmap`.
            if let Ok(mapped) = unsafe { MappedFile::from_immutable_owned(dst) } {
                return Some(Arc::new(mapped));
            }
        }
        None
    }
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        )
    )))]
    {
        let _ = source;
        None
    }
}

fn utf8_stream_valid_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    let mut lead = len - 1;
    while lead > 0 && bytes[lead] & 0xc0 == 0x80 && len - lead <= 3 {
        lead -= 1;
    }
    let width = match bytes[lead] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if width > len - lead { lead } else { len }
}

fn utf8_block_end(bytes: &[u8], end: usize) -> usize {
    if end == 0 || end == bytes.len() {
        return end;
    }
    utf8_stream_valid_len(&bytes[..end])
}

enum CowOutcome {
    Loaded(DecodedContent, Vec<u8>),
    NeedsNormalization { published_any: bool },
}

/// Zero-copy CoW mapped load for strict LF-only UTF-8 files.
#[allow(clippy::too_many_arguments)]
fn try_load_cow_lf_utf8(
    mapped: Arc<MappedFile>,
    total_hint: u64,
    skip: usize,
    default_line_ending: LineEnding,
    options: &LoadOptions,
    progress_read: Option<&AtomicU64>,
    mut on_progress: impl FnMut(Progress),
    cancel: Option<&Cancellation>,
    publish: &mut Option<&mut dyn FnMut(LoadSnapshot)>,
) -> Result<CowOutcome, LoadError> {
    let raw = mapped.as_bytes();
    if raw.len() < skip {
        return Err(LoadError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "failed to fill whole buffer",
        )));
    }
    // Quick check on the prefix: if CRLF/CR is already present, skip straight
    // to normalized scratch-file mapping without scanning further.
    let prefix_len = raw.len().min(PREFIX_BYTES);
    if memchr::memchr(b'\r', &raw[skip..prefix_len]).is_some() {
        return Ok(CowOutcome::NeedsNormalization {
            published_any: false,
        });
    }
    mapped.advise_sequential();
    let prefix = raw[..prefix_len].to_vec();
    let mut digest = Digest::default();
    if skip > 0 {
        digest.update(&raw[..skip]);
        if let Some(counter) = progress_read {
            counter.store(skip as u64, Ordering::Relaxed);
        }
    }
    let body = &raw[skip..];
    let mut text = Text::new();
    let mut lf_count: u64 = 0;
    let mut metrics = DocumentMetrics {
        lines: 1,
        ..Default::default()
    };
    let mut line_bytes: u64 = 0;
    let mut pending_publish_bytes: usize = 0;
    let mut published_any = false;
    let mut last_publish = Instant::now();
    let mut pos = 0;
    while pos < body.len() {
        if cancel.is_some_and(Cancellation::is_cancelled) {
            return Err(LoadError::Cancelled);
        }
        let end = utf8_block_end(body, (pos + BLOCK_BYTES).min(body.len()));
        let block = &body[pos..end];
        if memchr::memchr(b'\r', block).is_some() {
            return Ok(CowOutcome::NeedsNormalization { published_any });
        }
        if simdutf8::basic::from_utf8(block).is_err() {
            return Err(LoadError::DecodeRequired);
        }
        digest.update(block);
        let mut start = 0;
        for lf in memchr::memchr_iter(b'\n', block) {
            line_bytes += (lf - start) as u64;
            metrics.longest_line_bytes = metrics.longest_line_bytes.max(line_bytes);
            line_bytes = 0;
            start = lf + 1;
            lf_count += 1;
        }
        line_bytes += (block.len() - start) as u64;
        metrics.longest_line_bytes = metrics.longest_line_bytes.max(line_bytes);

        let abs_start = skip + pos;
        let abs_end = skip + end;
        // SAFETY: `simdutf8::basic::from_utf8(block)` just verified that
        // `mapped.as_bytes()[abs_start..abs_end]` is valid UTF-8.
        let slice = unsafe { mapped.slice_utf8_unchecked(abs_start..abs_end) };
        let block_text = Text::from_backing(Arc::new(slice));
        text = if text.is_empty() {
            block_text
        } else {
            text.concat(&block_text)
        };
        pos = end;
        let consumed = (skip + pos) as u64;
        if let Some(counter) = progress_read {
            counter.store(consumed, Ordering::Relaxed);
        }
        on_progress(Progress {
            read: consumed,
            total: total_hint,
        });
        pending_publish_bytes += block.len();
        metrics.bytes = pos as u64;
        metrics.lines = lf_count + 1;
        let is_final = pos == body.len();
        if let Some(emit) = publish.as_deref_mut()
            && (is_final
                || !published_any
                || pending_publish_bytes >= options.publish_bytes
                || last_publish.elapsed() >= options.publish_interval)
        {
            emit(LoadSnapshot {
                text: text.clone(),
                progress: vel_largefile::Progress {
                    read: consumed,
                    total: Some(total_hint),
                },
                metrics,
            });
            pending_publish_bytes = 0;
            published_any = true;
            last_publish = Instant::now();
        }
    }
    if body.is_empty()
        && let Some(emit) = publish.as_deref_mut()
    {
        emit(LoadSnapshot {
            text: text.clone(),
            progress: vel_largefile::Progress {
                read: skip as u64,
                total: Some(total_hint),
            },
            metrics,
        });
    }
    mapped.finish_scan();
    let line_counts = [lf_count, 0, 0];
    let ending = choose_line_ending(line_counts, default_line_ending);
    Ok(CowOutcome::Loaded(
        DecodedContent {
            text,
            ending,
            line_counts,
            content: digest.identity(),
        },
        prefix,
    ))
}

fn update_metrics(metrics: &mut DocumentMetrics, line_bytes: &mut u64, normalized: &[u8]) {
    let mut start = 0;
    for lf in memchr::memchr_iter(b'\n', normalized) {
        *line_bytes += (lf - start) as u64;
        metrics.longest_line_bytes = metrics.longest_line_bytes.max(*line_bytes);
        *line_bytes = 0;
        start = lf + 1;
        metrics.lines += 1;
    }
    *line_bytes += (normalized.len() - start) as u64;
    metrics.longest_line_bytes = metrics.longest_line_bytes.max(*line_bytes);
    metrics.bytes += normalized.len() as u64;
}

/// Streams decoded, LF-normalized UTF-8 into an anonymous disk-backed scratch
/// file using bounded buffers (~256 KiB), then maps it read-only as a zero-copy
/// `vel_text::Backing`.
#[allow(clippy::too_many_arguments)]
fn load_via_normalized_scratch(
    mut source: &File,
    total_hint: u64,
    attempt: &DecodeAttempt,
    default_line_ending: LineEnding,
    progress_read: Option<&AtomicU64>,
    mut on_progress: impl FnMut(Progress),
    cancel: Option<&Cancellation>,
    publish: &mut Option<&mut dyn FnMut(LoadSnapshot)>,
    mut published_any: bool,
) -> Result<Option<(DecodedContent, Vec<u8>)>, LoadError> {
    source.seek(SeekFrom::Start(0)).map_err(LoadError::Io)?;
    let Some(scratch) = open_scratch_file() else {
        return Ok(None);
    };
    let mut raw = DigestReader::new(BufReader::with_capacity(128 * 1024, source));
    let mut ignored = vec![0; attempt.skip];
    raw.read_exact(&mut ignored).map_err(LoadError::Io)?;
    if let Some(counter) = progress_read {
        counter.store(attempt.skip as u64, Ordering::Relaxed);
    }

    let mut writer = BufWriter::with_capacity(256 * 1024, scratch);
    let mut written: usize = 0;
    let mut first_prefix = if publish.is_some() && !published_any {
        Some(Vec::<u8>::with_capacity(
            BLOCK_BYTES.min(total_hint as usize),
        ))
    } else {
        None
    };
    let mut metrics = DocumentMetrics {
        lines: 1,
        ..Default::default()
    };
    let mut line_bytes: u64 = 0;
    let mut line_counts = [0u64; 3];

    if attempt.encoding == encoding_rs::UTF_8 && !attempt.replacement {
        let mut buf = vec![0u8; 128 * 1024];
        let mut out = Vec::with_capacity(128 * 1024);
        let mut carry = 0usize;
        let mut pending_cr = false;
        let mut consumed = attempt.skip as u64;
        loop {
            if cancel.is_some_and(Cancellation::is_cancelled) {
                return Err(LoadError::Cancelled);
            }
            let n = match raw.read(&mut buf[carry..]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => other.map_err(LoadError::Io)?,
            };
            if n == 0 {
                if carry != 0 {
                    return Err(LoadError::DecodeRequired);
                }
                if pending_cr {
                    line_counts[2] += 1;
                    if scratch_write(&mut writer, b"\n").is_err() {
                        return Ok(None);
                    }
                    update_metrics(&mut metrics, &mut line_bytes, b"\n");
                    written += 1;
                }
                break;
            }
            consumed += n as u64;
            if let Some(counter) = progress_read {
                counter.store(consumed, Ordering::Relaxed);
            }
            on_progress(Progress {
                read: consumed,
                total: total_hint,
            });
            let len = carry + n;
            let valid = utf8_stream_valid_len(&buf[..len]);
            let chunk = &buf[..valid];
            if simdutf8::basic::from_utf8(chunk).is_err() {
                return Err(LoadError::DecodeRequired);
            }
            out.clear();
            let normalized: &[u8] = if !pending_cr && memchr::memchr(b'\r', chunk).is_none() {
                line_counts[0] += memchr::memchr_iter(b'\n', chunk).count() as u64;
                chunk
            } else {
                for &byte in chunk {
                    if pending_cr {
                        out.push(b'\n');
                        pending_cr = false;
                        if byte == b'\n' {
                            line_counts[1] += 1;
                            continue;
                        }
                        line_counts[2] += 1;
                    }
                    if byte == b'\r' {
                        pending_cr = true;
                    } else {
                        out.push(byte);
                        if byte == b'\n' {
                            line_counts[0] += 1;
                        }
                    }
                }
                &out
            };
            if !normalized.is_empty() {
                if scratch_write(&mut writer, normalized).is_err() {
                    return Ok(None);
                }
                written += normalized.len();
                update_metrics(&mut metrics, &mut line_bytes, normalized);
                if let Some(prefix_buf) = first_prefix.as_mut() {
                    prefix_buf.extend_from_slice(normalized);
                    if prefix_buf.len() >= BLOCK_BYTES
                        && let Some(emit) = publish.as_deref_mut()
                    {
                        let s =
                            std::str::from_utf8(prefix_buf).expect("validated UTF-8 prefix buffer");
                        emit(LoadSnapshot {
                            text: Text::from(s),
                            progress: vel_largefile::Progress {
                                read: consumed,
                                total: Some(total_hint),
                            },
                            metrics,
                        });
                        published_any = true;
                        first_prefix = None;
                    }
                }
            }
            carry = len - valid;
            buf.copy_within(valid..len, 0);
        }
    } else {
        let mut progress_cb = |p: Progress| {
            let read = p.read + attempt.skip as u64;
            if let Some(counter) = progress_read {
                counter.store(read, Ordering::Relaxed);
            }
            on_progress(Progress {
                read,
                total: total_hint,
            });
        };
        let mut decoder = DecodeReader::new(
            CheckedReader {
                input: &mut raw,
                cancel,
            },
            attempt.encoding,
            total_hint,
            &mut progress_cb,
            default_line_ending,
        );
        decoder.allow_replacement = attempt.replacement;
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            if cancel.is_some_and(Cancellation::is_cancelled) {
                return Err(LoadError::Cancelled);
            }
            let n = match decoder.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    return Err(LoadError::DecodeRequired);
                }
                Err(e) => {
                    if cancel.is_some_and(Cancellation::is_cancelled) {
                        return Err(LoadError::Cancelled);
                    }
                    return Err(LoadError::Io(e));
                }
            };
            let normalized = &buf[..n];
            if scratch_write(&mut writer, normalized).is_err() {
                return Ok(None);
            }
            written += n;
            update_metrics(&mut metrics, &mut line_bytes, normalized);
            if let Some(prefix_buf) = first_prefix.as_mut() {
                prefix_buf.extend_from_slice(normalized);
                if prefix_buf.len() >= BLOCK_BYTES
                    && let Some(emit) = publish.as_deref_mut()
                {
                    let valid = utf8_stream_valid_len(prefix_buf);
                    if let Ok(s) = std::str::from_utf8(&prefix_buf[..valid]) {
                        emit(LoadSnapshot {
                            text: Text::from(s),
                            progress: vel_largefile::Progress {
                                read: progress_read.map_or(0, |c| c.load(Ordering::Relaxed)),
                                total: Some(total_hint),
                            },
                            metrics,
                        });
                        published_any = true;
                        first_prefix = None;
                    }
                }
            }
        }
        line_counts = decoder.counts;
    }

    if cancel.is_some_and(Cancellation::is_cancelled) {
        return Err(LoadError::Cancelled);
    }
    if writer.flush().is_err() {
        return Ok(None);
    }
    let scratch = match writer.into_inner() {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let text = if written == 0 {
        Text::new()
    } else {
        // SAFETY: `scratch` is a private anonymous temporary file that we just
        // finished writing valid normalized UTF-8 to and now move into the
        // immutable guard without ever writing to it again.
        let mapped = match unsafe { MappedFile::from_immutable_owned(scratch) } {
            Ok(mapped) => Arc::new(mapped),
            Err(_) => return Ok(None),
        };
        if mapped.len() < written {
            return Ok(None);
        }
        mapped.advise_sequential();
        // SAFETY: Every byte written into `scratch[..written]` was either
        // validated by `simdutf8` or emitted by `DecodeReader` as valid UTF-8.
        let slice = unsafe { mapped.slice_utf8_unchecked(0..written) };
        let text = Text::from_backing(Arc::new(slice));
        mapped.finish_scan();
        text
    };
    if let Some(emit) = publish.as_deref_mut() {
        let consumed = progress_read.map_or(total_hint, |c| c.load(Ordering::Relaxed));
        emit(LoadSnapshot {
            text: text.clone(),
            progress: vel_largefile::Progress {
                read: consumed,
                total: Some(total_hint),
            },
            metrics,
        });
    }
    let _ = published_any;
    let ending = choose_line_ending(line_counts, default_line_ending);
    Ok(Some((
        DecodedContent {
            text,
            ending,
            line_counts,
            content: raw.digest.identity(),
        },
        raw.prefix,
    )))
}

/// Synchronous disk-backed load used by `load_cancellable` for large files.
pub(crate) fn load_sync(
    file: &File,
    total: u64,
    attempt: &DecodeAttempt,
    default_line_ending: LineEnding,
    progress: &mut dyn FnMut(Progress),
    cancel: Option<&Cancellation>,
) -> Result<Option<(DecodedContent, Vec<u8>)>, SyncError> {
    let result = load_internal(
        file,
        total,
        attempt,
        &LoadOptions::default(),
        default_line_ending,
        None,
        progress,
        cancel,
        None,
    );
    match result {
        Ok(other) => Ok(other),
        Err(LoadError::DecodeRequired) => {
            Err(SyncError::InvalidData("invalid encoded text".into()))
        }
        Err(LoadError::Io(e)) if e.kind() == io::ErrorKind::InvalidData => {
            Err(SyncError::InvalidData(e.to_string()))
        }
        Err(error) => Err(SyncError::Other(error.to_string())),
    }
}

/// Progressive disk-backed load used by `load_on_workers` for large files.
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_progressive(
    file: &File,
    total_hint: u64,
    attempt: &DecodeAttempt,
    options: &LoadOptions,
    default_line_ending: LineEnding,
    counter: &AtomicU64,
    cancel: &Cancellation,
    publish: &mut dyn FnMut(LoadSnapshot),
) -> Result<Option<(DecodedContent, Vec<u8>)>, LoadError> {
    load_internal(
        file,
        total_hint,
        attempt,
        options,
        default_line_ending,
        Some(counter),
        |_| {},
        Some(cancel),
        Some(publish),
    )
}

#[allow(clippy::too_many_arguments)]
fn load_internal(
    file: &File,
    total_hint: u64,
    attempt: &DecodeAttempt,
    options: &LoadOptions,
    default_line_ending: LineEnding,
    progress_read: Option<&AtomicU64>,
    mut on_progress: impl FnMut(Progress),
    cancel: Option<&Cancellation>,
    mut publish: Option<&mut dyn FnMut(LoadSnapshot)>,
) -> Result<Option<(DecodedContent, Vec<u8>)>, LoadError> {
    let mut published_any = false;
    if attempt.encoding == encoding_rs::UTF_8
        && !attempt.replacement
        && let Some(mapped) = try_cow_snapshot(file)
    {
        match try_load_cow_lf_utf8(
            mapped,
            total_hint,
            attempt.skip,
            default_line_ending,
            options,
            progress_read,
            &mut on_progress,
            cancel,
            &mut publish,
        )? {
            CowOutcome::Loaded(decoded, prefix) => return Ok(Some((decoded, prefix))),
            CowOutcome::NeedsNormalization {
                published_any: already_published,
            } => {
                published_any = already_published;
            }
        }
    }
    let outcome = load_via_normalized_scratch(
        file,
        total_hint,
        attempt,
        default_line_ending,
        progress_read,
        on_progress,
        cancel,
        &mut publish,
        published_any,
    )?;
    if outcome.is_none() {
        // Always restore the caller's file offset before falling back to the
        // streaming heap decoder so fallback never reads from a mid-file offset.
        (&*file).seek(SeekFrom::Start(0)).map_err(LoadError::Io)?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DecodeOptions, Format, LineEnding, content_identity, load_background_with_options,
        load_with_options, save,
    };
    use std::fs;

    #[test]
    fn mapped_lf_utf8_survives_external_truncation_and_in_place_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lf.txt");
        let body = "alpha βeta 中🦀\nline two\n".repeat(12_000);
        fs::write(&path, &body).unwrap();
        let expected_id = content_identity(&path).unwrap();

        let loaded = with_min_bytes(1024, || {
            load_with_options(&path, &DecodeOptions::default(), |_| {}).unwrap()
        });
        assert_eq!(loaded.text.to_string(), body);
        assert_eq!(loaded.disk_content, expected_id);
        assert_eq!(loaded.format.line_ending, LineEnding::Lf);
        assert_eq!(loaded.text.line_index_bytes(), 0);
        assert!(
            loaded.text.estimated_storage_bytes() < body.len() / 10,
            "expected low heap storage, got {} for {} bytes",
            loaded.text.estimated_storage_bytes(),
            body.len()
        );

        // External truncation and overwrite of the original path must never
        // affect or SIGBUS the mapped Text.
        fs::write(&path, b"truncated").unwrap();
        assert_eq!(loaded.text.to_string(), body);

        // Edit the mapped Text and save back in-place over the original path.
        let mut edited = loaded.text.clone();
        edited.insert(0, "PREFIX ");
        save(&path, &edited, &loaded.format, true).unwrap();
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.starts_with("PREFIX alpha"));
        assert_eq!(on_disk.len(), body.len() + "PREFIX ".len());
    }

    #[test]
    fn mapped_bom_crlf_and_fallback_encodings_roundtrip_with_low_heap() {
        let dir = tempfile::tempdir().unwrap();

        // 1. UTF-8 with BOM + LF
        let bom_path = dir.path().join("bom.txt");
        let bom_body = "bom line 1\n行2\n".repeat(10_000);
        let mut bom_bytes = vec![0xef, 0xbb, 0xbf];
        bom_bytes.extend_from_slice(bom_body.as_bytes());
        fs::write(&bom_path, &bom_bytes).unwrap();
        let loaded = with_min_bytes(1024, || {
            load_with_options(&bom_path, &DecodeOptions::default(), |_| {}).unwrap()
        });
        assert!(loaded.format.bom);
        assert_eq!(loaded.text.to_string(), bom_body);
        assert_eq!(loaded.text.line_index_bytes(), 0);

        // 2. CRLF UTF-8 -> normalized scratch mapping
        let crlf_path = dir.path().join("crlf.txt");
        let crlf_raw = "hello world\r\nsecond line\r\n".repeat(10_000);
        fs::write(&crlf_path, &crlf_raw).unwrap();
        let loaded = with_min_bytes(1024, || {
            load_with_options(&crlf_path, &DecodeOptions::default(), |_| {}).unwrap()
        });
        assert_eq!(loaded.format.line_ending, LineEnding::CrLf);
        assert_eq!(loaded.text.line_index_bytes(), 0);
        assert_eq!(loaded.text.to_string(), crlf_raw.replace("\r\n", "\n"));
        let out_path = dir.path().join("crlf-out.txt");
        save(&out_path, &loaded.text, &loaded.format, true).unwrap();
        assert_eq!(fs::read(&out_path).unwrap(), crlf_raw.as_bytes());

        // 3. Windows-1252 fallback (invalid UTF-8 byte 0x80 at tail -> '€')
        let cp1252_path = dir.path().join("cp1252.txt");
        let mut cp1252 = b"hello\r\n".repeat(40_000);
        cp1252.push(0x80);
        fs::write(&cp1252_path, &cp1252).unwrap();
        let loaded = with_min_bytes(1024, || {
            load_with_options(&cp1252_path, &DecodeOptions::default(), |_| {}).unwrap()
        });
        assert_eq!(loaded.format.encoding, "windows-1252");
        assert_eq!(loaded.format.line_ending, LineEnding::CrLf);
        assert_eq!(loaded.text.line_index_bytes(), 0);
        assert!(loaded.text.to_string().ends_with('€'));
        let out_cp = dir.path().join("cp1252-out.txt");
        save(
            &out_cp,
            &loaded.text,
            &Format {
                encoding: loaded.format.encoding.clone(),
                display_name: None,
                bom: loaded.format.bom,
                line_ending: loaded.format.line_ending,
            },
            true,
        )
        .unwrap();
        assert_eq!(fs::read(&out_cp).unwrap(), cp1252);
    }

    #[test]
    fn progressive_mapped_loader_publishes_zero_copy_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progressive.log");
        // Write 18 MiB so the real default MAPPED_MIN_BYTES (16 MiB) triggers
        // inside the background worker thread without thread-local overrides.
        let chunk = b"log line 0123456789 abcdef\n".repeat(40_000); // ~1.08 MB
        {
            let mut file = File::create(&path).unwrap();
            for _ in 0..17 {
                file.write_all(&chunk).unwrap();
            }
        }
        let task = load_background_with_options(path.clone(), DecodeOptions::default()).unwrap();
        let loaded = task
            .result
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap()
            .unwrap();
        assert_eq!(loaded.source_bytes, (chunk.len() * 17) as u64);
        assert_eq!(loaded.text.len_bytes(), chunk.len() * 17);
        assert_eq!(loaded.text.line_index_bytes(), 0);
        assert!(
            loaded.text.estimated_storage_bytes() < 512 * 1024,
            "18 MiB mapped rope heap {} should stay < 512 KiB",
            loaded.text.estimated_storage_bytes()
        );
    }

    #[test]
    fn scratch_write_failure_rewinds_source_and_falls_back_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf-fallback.txt");
        // Use CRLF so Fast Path A hands off to Fast Path B (scratch writer),
        // then inject a mid-stream write failure after BufReader has advanced
        // the source descriptor past byte 0.
        let raw = "0123456789abcdef line content\r\n".repeat(12_000);
        fs::write(&path, &raw).unwrap();
        let expected_id = content_identity(&path).unwrap();

        let loaded = with_min_bytes(1024, || {
            with_injected_scratch_write_fail(|| {
                load_with_options(&path, &DecodeOptions::default(), |_| {}).unwrap()
            })
        });
        assert_eq!(loaded.text.to_string(), raw.replace("\r\n", "\n"));
        assert_eq!(loaded.disk_content, expected_id);
        assert_eq!(loaded.format.line_ending, LineEnding::CrLf);
    }
}
