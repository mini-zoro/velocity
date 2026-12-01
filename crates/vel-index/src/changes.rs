//! Project-wide undo arena. A file owns four consecutive spans in this arena,
//! not four separately growing vectors. The spans are never on a query path.
use crate::slab::Slab;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FileChanges(pub(crate) [u32; 5]);

impl FileChanges {
    pub(crate) fn len(self) -> usize {
        (self.0[4] - self.0[0]) as usize
    }
}

#[derive(Debug, Default)]
pub(crate) struct Changes {
    bytes: Slab<u8, 19>,
    pub(crate) dead: usize,
}

impl Changes {
    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn offset(&self) -> u32 {
        self.len()
            .try_into()
            .expect("index change log exceeds 4 GiB")
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        self.bytes.capacity()
    }

    fn from(&self, start: u32, end: u32) -> impl Iterator<Item = u64> + '_ {
        let mut bytes = self.bytes.range(start as usize..end as usize).copied();
        std::iter::from_fn(move || {
            let mut byte = bytes.next()?;
            let mut value = u64::from(byte & 0x7f);
            let mut shift = 7;
            while byte & 0x80 != 0 {
                byte = bytes.next().expect("complete index change record");
                value |= u64::from(byte & 0x7f) << shift;
                shift += 7;
            }
            Some(value)
        })
    }

    fn push(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.bytes.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.bytes.push(value as u8);
    }

    pub(crate) fn symbols(&self, file: FileChanges) -> impl Iterator<Item = u32> + '_ {
        self.from(file.0[0], file.0[1]).map(|id| id as u32)
    }

    pub(crate) fn push_symbol(&mut self, id: u32) {
        self.push(u64::from(id));
    }

    pub(crate) fn counts(&self, start: u32, end: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        let mut values = self.from(start, end);
        std::iter::from_fn(move || {
            let token = values.next()?;
            let count = if token & 1 == 0 {
                1
            } else {
                values.next().expect("index contribution count") as u32
            };
            Some(((token >> 1) as u32, count))
        })
    }

    pub(crate) fn push_count(&mut self, id: u32, count: u32) {
        // Tag the usual singleton on the ID so it costs no extra byte.
        self.push((u64::from(id) << 1) | u64::from(count != 1));
        if count != 1 {
            self.push(u64::from(count));
        }
    }

    pub(crate) fn rewrite(
        &self,
        file: FileChanges,
        into: &mut Self,
        slots: &[u32],
        remap_counts: [&dyn Fn(u32) -> u32; 3],
    ) -> FileChanges {
        let mut bounds = [into.offset(); 5];
        for id in self.symbols(file) {
            into.push_symbol(slots[id as usize]);
        }
        bounds[1] = into.offset();
        for (i, remap) in remap_counts.into_iter().enumerate() {
            for (id, count) in self.counts(file.0[i + 1], file.0[i + 2]) {
                into.push_count(remap(id), count);
            }
            bounds[i + 2] = into.offset();
        }
        FileChanges(bounds)
    }

    pub(crate) fn copy(&self, file: FileChanges, into: &mut Self) -> FileChanges {
        let [start, _, _, _, end] = file.0;
        let new_start = into.offset();
        into.bytes
            .extend(self.bytes.range(start as usize..end as usize).copied());
        FileChanges(file.0.map(|bound| new_start + (bound - start)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_records_cross_chunks_without_truncating_ids_or_counts() {
        let mut changes = Changes::default();
        for _ in 0..(1 << 19) - 1 {
            changes.push_symbol(7);
        }
        let start = changes.offset();
        changes.push_count(u32::MAX, u32::MAX);
        changes.push_count(63, 1);
        changes.push_count(64, 128);
        assert!(changes.counts(start, changes.offset()).eq([
            (u32::MAX, u32::MAX),
            (63, 1),
            (64, 128),
        ]));
        assert!(changes.counts(start + 1, start + 1).next().is_none());
    }
}
