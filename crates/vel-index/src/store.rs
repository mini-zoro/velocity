use crate::{FileAnalysis, Index};
use bincode::Options as _;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
const MAGIC: &[u8] = b"VELIDX06";
const HEADER: u64 = 8;
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;
const IO_BUFFER_BYTES: usize = 64 * 1024;

fn bincode_options(limit: u64) -> impl bincode::Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(limit)
}

#[derive(Default)]
struct HashCounter {
    hasher: blake3::Hasher,
    len: u64,
}

impl Write for HashCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChunkWriter<'a> {
    file: &'a mut File,
    buf: &'a mut Vec<u8>,
}

impl ChunkWriter<'_> {
    fn flush_buf(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.file.write_all(self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

impl Write for ChunkWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() <= IO_BUFFER_BYTES.saturating_sub(self.buf.len()) {
            self.buf.extend_from_slice(data);
            return Ok(data.len());
        }
        self.flush_buf()?;
        if data.len() >= IO_BUFFER_BYTES {
            self.file.write_all(data)?;
        } else {
            self.buf.extend_from_slice(data);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()
    }
}

struct FrameReader<'a, R> {
    inner: &'a mut R,
    remaining: usize,
    hasher: blake3::Hasher,
}

impl<R: Read> Read for FrameReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let limit = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..limit])?;
        self.remaining -= read;
        self.hasher.update(&buf[..read]);
        Ok(read)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    pub(crate) len: u64,
    pub(crate) modified: u128,
}
impl Stamp {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        #[cfg(test)]
        STAT_READS.with(|reads| reads.set(reads.get() + 1));
        let metadata = path.metadata()?;
        Ok(Self {
            len: metadata.len(),
            modified: metadata
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        })
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static STAT_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
#[derive(Debug, Serialize, Deserialize)]
struct Record<P, A> {
    path: P,
    stamp: Option<Stamp>,
    analysis: Option<A>,
}
#[derive(Debug)]
pub(crate) struct Journal {
    file: File,
    path: PathBuf,
    #[cfg(any(unix, windows))]
    lock: Option<File>,
    end: u64,
    live: u64,
    frames: HashMap<PathBuf, (u64, u64)>,
    scratch: Vec<u8>,
    failed: Option<String>,
}
impl Journal {
    pub(crate) fn open(
        path: &Path,
        index: &mut Index,
        cancelled: &AtomicBool,
    ) -> io::Result<(Self, HashMap<PathBuf, Stamp>)> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "index cancelled",
            ));
        }
        #[cfg(any(unix, windows))]
        let lock = journal_lock(path)?;
        #[cfg(any(unix, windows))]
        let writable = lock.is_some();
        #[cfg(not(any(unix, windows)))]
        let writable = true;
        let mut file = OpenOptions::new()
            .create(writable)
            .read(true)
            .write(writable)
            .truncate(false)
            .open(path)
            .or_else(|error| {
                if cfg!(any(unix, windows)) && !writable && error.kind() == io::ErrorKind::NotFound
                {
                    // A peer holds the lock but has not opened the journal yet.
                    File::open(if cfg!(windows) { "NUL" } else { "/dev/null" })
                } else {
                    Err(error)
                }
            })?;
        let mut stamps = HashMap::new();
        let mut frames = HashMap::new();
        let mut valid = HEADER;
        let mut live = HEADER;
        let file_len = file.metadata().map_or(u64::MAX, |m| m.len());
        let mut magic = [0; 8];
        if file.read_exact(&mut magic).is_err() || magic != MAGIC {
            if writable {
                file.set_len(0)?;
                file.rewind()?;
                file.write_all(MAGIC)?;
            }
        } else {
            let mut reader = BufReader::with_capacity(IO_BUFFER_BYTES, &mut file);
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "index cancelled",
                    ));
                }
                let mut len = [0; 4];
                if reader.read_exact(&mut len).is_err() {
                    break;
                }
                let len = u32::from_le_bytes(len) as usize;
                let size = 36 + len as u64;
                if len > MAX_RECORD_BYTES || valid.saturating_add(size) > file_len {
                    break;
                }
                let mut checksum = [0; 32];
                if reader.read_exact(&mut checksum).is_err() {
                    break;
                }
                let mut frame = FrameReader {
                    inner: &mut reader,
                    remaining: len,
                    hasher: blake3::Hasher::new(),
                };
                let record: Record<PathBuf, FileAnalysis> =
                    match bincode_options(len as u64).deserialize_from(&mut frame) {
                        Ok(record) if frame.remaining == 0 => record,
                        _ => break,
                    };
                if frame.hasher.finalize().as_bytes() != &checksum {
                    break;
                }
                if let Some((_, size)) = frames.remove(&record.path) {
                    live -= size;
                }
                if let (Some(stamp), Some(analysis)) = (record.stamp, record.analysis) {
                    index.replace_file(record.path.clone(), analysis);
                    frames.insert(record.path.clone(), (valid, size));
                    live += size;
                    stamps.insert(record.path, stamp);
                } else {
                    index.remove_file(&record.path);
                    stamps.remove(&record.path);
                }
                valid += size;
            }
        }
        // Discard only the incomplete/corrupt tail, so future appends remain replayable.
        if writable {
            file.set_len(valid)?;
            file.seek(io::SeekFrom::End(0))?;
        }
        Ok((
            Self {
                file,
                path: path.to_owned(),
                #[cfg(any(unix, windows))]
                lock,
                end: valid,
                live,
                frames,
                scratch: Vec::new(),
                failed: None,
            },
            stamps,
        ))
    }
    pub(crate) fn append(
        &mut self,
        path: PathBuf,
        stamp: Option<Stamp>,
        analysis: Option<&FileAnalysis>,
    ) -> io::Result<()> {
        #[cfg(any(unix, windows))]
        if self.lock.is_none() {
            return Ok(());
        }
        if let Some(error) = &self.failed {
            return Err(io::Error::other(error.clone()));
        }
        let record = Record {
            path: &path,
            stamp,
            analysis,
        };
        let mut counter = HashCounter::default();
        bincode_options(MAX_RECORD_BYTES as u64)
            .serialize_into(&mut counter, &record)
            .map_err(|error| match *error {
                bincode::ErrorKind::SizeLimit => {
                    io::Error::other("index cache record exceeds 64 MiB")
                }
                other => io::Error::other(other),
            })?;
        let len: u32 = counter.len.try_into().map_err(io::Error::other)?;
        let checksum = counter.hasher.finalize();
        self.scratch.clear();
        if self.scratch.capacity() < IO_BUFFER_BYTES {
            self.scratch.reserve(IO_BUFFER_BYTES - self.scratch.len());
        }
        let written = (|| {
            let mut writer = ChunkWriter {
                file: &mut self.file,
                buf: &mut self.scratch,
            };
            writer.write_all(&len.to_le_bytes())?;
            writer.write_all(checksum.as_bytes())?;
            bincode_options(MAX_RECORD_BYTES as u64)
                .serialize_into(&mut writer, &record)
                .map_err(|error| match *error {
                    bincode::ErrorKind::Io(io_error) => io_error,
                    other => io::Error::other(other),
                })?;
            writer.flush_buf()
        })();
        self.scratch.clear();
        if let Err(error) = &written {
            self.failed = Some(error.to_string());
        } else {
            let size = 36 + u64::from(len);
            if let Some((_, old)) = self.frames.remove(&path) {
                self.live -= old;
            }
            if stamp.is_some() {
                self.frames.insert(path, (self.end, size));
                self.live += size;
            }
            self.end += size;
        }
        written
    }
    pub(crate) fn release_scratch(&mut self) {
        self.scratch = Vec::new();
    }
    pub(crate) fn compact(&mut self, cancelled: &AtomicBool) -> io::Result<()> {
        #[cfg(any(unix, windows))]
        if self.lock.is_none() {
            return Ok(());
        }
        if self.end <= self.live.saturating_mul(2) || self.failed.is_some() {
            return Ok(());
        }
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("tmp-{}-{serial}", std::process::id()));
        let mut fresh = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&tmp)?;
        let compacted = (|| {
            fresh.write_all(MAGIC)?;
            let mut frames = HashMap::with_capacity(self.frames.len());
            let mut end = HEADER;
            let mut ordered: Vec<_> = self.frames.iter().collect();
            ordered.sort_unstable_by_key(|(_, (offset, _))| *offset);
            for (path, &(offset, size)) in ordered {
                if cancelled.load(Ordering::Acquire) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.file.seek(io::SeekFrom::Start(offset))?;
                if io::copy(&mut (&mut self.file).take(size), &mut fresh)? != size {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                frames.insert(path.clone(), (end, size));
                end += size;
            }
            fresh.sync_data()?;
            fs::rename(&tmp, &self.path)?;
            Ok((frames, end))
        })();
        match compacted {
            Ok((frames, end)) => {
                self.frames = frames;
                self.end = end;
                self.file = fresh;
                Ok(())
            }
            Err(error) => {
                let _ = fs::remove_file(tmp);
                self.file.seek(io::SeekFrom::End(0))?;
                Err(error)
            }
        }
    }
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        #[cfg(any(unix, windows))]
        if self.lock.is_none() {
            return Ok(());
        }
        if let Some(error) = &self.failed {
            return Err(io::Error::other(error.clone()));
        }
        self.file.sync_data()
    }
}

#[cfg(unix)]
fn journal_lock(path: &Path) -> io::Result<Option<File>> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let dir = path.parent().expect("journal directory").join(".locks");
    // The coordinator has already created the journal directory. Do not recreate
    // it if a concurrent process-exit cleanup has since removed a temporary cache.
    if let Err(error) = fs::create_dir(&dir)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(path.file_name().expect("journal filename")))?;
    // Keep the lock on a separate file so compaction by rename cannot release it.
    // SAFETY: lock owns a live descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(lock));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(windows)]
fn journal_lock(path: &Path) -> io::Result<Option<File>> {
    use std::fs::TryLockError;
    // Keep the lock separate from the journal so replacing the journal cannot release it.
    let directory = path.parent().expect("journal directory").join(".locks");
    if let Err(error) = fs::create_dir(&directory)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(path.file_name().expect("journal filename")))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_does_not_truncate_a_cache_pending_replay() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache");
        let bytes = b"VELIDX06partial tail";
        std::fs::write(&path, bytes).unwrap();
        let mut index = Index::new();
        let error = Journal::open(&path, &mut index, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    #[test]
    fn journal_remains_within_twice_live_size_after_200_reindexes() {
        let dir = tempfile::tempdir().unwrap();
        let journal_path = dir.path().join("fixture.v6");
        let source = dir.path().join("file.rs");
        let mut index = Index::new();
        let stop = AtomicBool::new(false);
        let (mut journal, _) = Journal::open(&journal_path, &mut index, &stop).unwrap();
        for modified in 0..200 {
            journal
                .append(
                    source.clone(),
                    Some(Stamp { modified, len: 10 }),
                    Some(&FileAnalysis::default()),
                )
                .unwrap();
            journal.compact(&stop).unwrap();
        }
        assert!(journal_path.metadata().unwrap().len() <= journal.live * 2);
        drop(journal);
        let (_, stamps) = Journal::open(&journal_path, &mut index, &stop).unwrap();
        assert_eq!(stamps[&source].modified, 199);
    }

    #[test]
    fn streaming_append_and_replay_round_trip_large_records_and_truncate_corrupt_tails() {
        use crate::{IndexedSymbol, SymbolKind, WordStatistics};
        let dir = tempfile::tempdir().unwrap();
        let journal_path = dir.path().join("streaming.v6");
        let stop = AtomicBool::new(false);
        let mut index = Index::new();
        let (mut journal, _) = Journal::open(&journal_path, &mut index, &stop).unwrap();

        // Build an analysis payload larger than IO_BUFFER_BYTES (64 KiB) so both
        // multi-chunk streaming serialization and streaming replay are exercised.
        let mut text = String::new();
        let mut symbols = Vec::new();
        for i in 0..4_000u32 {
            let name = format!("symbol_entry_{i:04}");
            text.push_str(&format!("fn {name}(arg_{i}) {{ call_{i}!({name}); }}\n"));
            symbols.push(IndexedSymbol {
                name,
                row: i,
                column: 3,
                range: i * 10..i * 10 + 8,
                kind: SymbolKind::Function,
                definition: true,
                reference: i % 2 == 0,
            });
        }
        let large_analysis = FileAnalysis {
            symbols,
            words: WordStatistics::from_text(&text),
        };
        let file_a = dir.path().join("large.rs");
        let file_b = dir.path().join("small.rs");
        let stamp_a = Stamp {
            len: text.len() as u64,
            modified: 42,
        };
        let stamp_b = Stamp {
            len: 16,
            modified: 99,
        };
        let small_analysis = FileAnalysis {
            symbols: Vec::new(),
            words: WordStatistics::from_text("alpha beta gamma!(delta)"),
        };

        // Verify wire compatibility with standard bincode::serialize.
        let expected_wire = bincode::serialize(&Record {
            path: &file_a,
            stamp: Some(stamp_a),
            analysis: Some(&large_analysis),
        })
        .unwrap();
        assert!(expected_wire.len() > IO_BUFFER_BYTES * 2);

        journal
            .append(file_a.clone(), Some(stamp_a), Some(&large_analysis))
            .unwrap();
        assert!(journal.scratch.capacity() <= IO_BUFFER_BYTES);
        journal
            .append(file_b.clone(), Some(stamp_b), Some(&small_analysis))
            .unwrap();
        journal.release_scratch();
        assert_eq!(journal.scratch.capacity(), 0);
        journal.flush().unwrap();
        let valid_bytes = std::fs::read(&journal_path).unwrap();
        assert_eq!(
            &valid_bytes[8 + 36..8 + 36 + expected_wire.len()],
            expected_wire.as_slice()
        );
        drop(journal);

        // 1. Corrupt checksum in a trailing frame is discarded and truncated on open.
        let mut bad_checksum = valid_bytes.clone();
        bad_checksum.extend_from_slice(&(12u32).to_le_bytes());
        bad_checksum.extend_from_slice(&[0xAB; 32]);
        bad_checksum.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        std::fs::write(&journal_path, &bad_checksum).unwrap();
        let mut replayed = Index::new();
        let (journal, stamps) = Journal::open(&journal_path, &mut replayed, &stop).unwrap();
        drop(journal);
        assert_eq!(
            std::fs::metadata(&journal_path).unwrap().len(),
            valid_bytes.len() as u64
        );
        assert_eq!(stamps.get(&file_a), Some(&stamp_a));
        assert_eq!(stamps.get(&file_b), Some(&stamp_b));
        assert_eq!(replayed.lookup_definition("symbol_entry_3999").len(), 1);
        assert_eq!(replayed.word_count("alpha"), 1);
        assert_eq!(replayed.sequence_count(&["alpha", "beta", "gamma"]), 1);

        // 2. Truncated frame claiming a huge length within 64 MiB is rejected immediately.
        let mut truncated_huge = valid_bytes.clone();
        truncated_huge.extend_from_slice(&(32 * 1024 * 1024u32).to_le_bytes());
        truncated_huge.extend_from_slice(&[0; 32]);
        truncated_huge.extend_from_slice(&(50_000_000u64).to_le_bytes());
        std::fs::write(&journal_path, &truncated_huge).unwrap();
        let mut replayed_2 = Index::new();
        let (mut journal, stamps_2) = Journal::open(&journal_path, &mut replayed_2, &stop).unwrap();
        assert_eq!(stamps_2.len(), 2);
        assert_eq!(
            std::fs::metadata(&journal_path).unwrap().len(),
            valid_bytes.len() as u64
        );
        // Appending a deletion after truncation remains replayable.
        journal.append(file_b.clone(), None, None).unwrap();
        drop(journal);
        let mut replayed_3 = Index::new();
        let (_, stamps_3) = Journal::open(&journal_path, &mut replayed_3, &stop).unwrap();
        assert_eq!(stamps_3.len(), 1);
        assert_eq!(replayed_3.word_count("alpha"), 0);
        assert_eq!(replayed_3.lookup_definition("symbol_entry_0000").len(), 1);
    }
}
