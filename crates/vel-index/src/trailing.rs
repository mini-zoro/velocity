//! Word-local punctuation variants in a shared string pool and record slab.
use crate::{
    names::{NONE, Names},
    slab::Slab,
    text_pool::TextPool,
};

#[derive(Debug, Clone, Copy)]
struct Variant {
    word: u32,
    start: u32,
    len: u32,
    count: u32,
    next: u32,
}

#[derive(Debug, Default)]
pub(crate) struct Trailing {
    strings: TextPool,
    entries: Slab<Variant>,
    pub(crate) dead: usize,
    pub(crate) dead_bytes: usize,
}

impl Trailing {
    fn text(&self, entry: Variant) -> &str {
        self.strings.get(entry.start, entry.len as usize)
    }

    fn insert(&mut self, word: u32, text: &str, count: u32, head: &mut u32) -> u32 {
        let id = u32::try_from(self.entries.len()).expect("index punctuation ID overflow");
        assert_ne!(id, NONE);
        self.entries.push(Variant {
            word,
            start: self.strings.push(text),
            len: text
                .len()
                .try_into()
                .expect("index punctuation exceeds 4 GiB"),
            count,
            next: *head,
        });
        *head = id;
        id
    }

    pub(crate) fn add(&mut self, word: u32, text: &str, count: u32, head: &mut u32) -> u32 {
        let mut id = *head;
        while id != NONE {
            let entry = self.entries[id as usize];
            if self.text(entry) == text {
                self.entries[id as usize].count += count;
                return id;
            }
            id = entry.next;
        }
        self.insert(word, text, count, head)
    }

    pub(crate) fn subtract(&mut self, id: u32, count: u32, names: &mut Names) {
        let entry = &mut self.entries[id as usize];
        entry.count -= count;
        let entry = *entry;
        if entry.count == 0 {
            let head = &mut names.details[entry.word as usize].trailing;
            if *head == id {
                *head = entry.next;
            } else {
                let mut previous = *head;
                while self.entries[previous as usize].next != id {
                    previous = self.entries[previous as usize].next;
                }
                self.entries[previous as usize].next = entry.next;
            }
            self.dead += 1;
            self.dead_bytes += size_of::<Variant>() + entry.len as usize;
        }
        names.release(entry.word);
    }

    pub(crate) fn best(&self, mut id: u32) -> &str {
        let (mut best, mut count) = ("", 0);
        while id != NONE {
            let entry = self.entries[id as usize];
            let text = self.text(entry);
            if entry.count > count || (entry.count == count && text < best) {
                (best, count) = (text, entry.count);
            }
            id = entry.next;
        }
        best
    }

    pub(crate) fn compact(&mut self, ids: &[u32], names: &mut Names) -> Vec<u32> {
        let mut new = Self::default();
        let map = self
            .entries
            .iter()
            .map(|&entry| {
                if entry.count == 0 {
                    return NONE;
                }
                let word = ids[entry.word as usize];
                new.insert(
                    word,
                    self.text(entry),
                    entry.count,
                    &mut names.details[word as usize].trailing,
                )
            })
            .collect();
        *self = new;
        map
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        self.strings.storage_bytes() + self.entries.capacity() * size_of::<Variant>()
    }
}
