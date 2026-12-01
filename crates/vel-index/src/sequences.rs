//! N-gram counters. A bigram is also the context for its trigrams; there is no
//! second hash table for contexts. The low ID bit distinguishes the two slabs.
use crate::{
    names::{NONE, Names},
    slab::Slab,
};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default)]
struct WideCount {
    total: u32,
    // Counts saturate, so zero does not necessarily mean all the files are gone.
    files: u32,
}

/// Most n-grams have only a few occurrences. Keep both counters in one word;
/// exceptional tallies use the side table without capping counts or files.
#[derive(Clone, Copy, Debug, Default)]
struct Count(u32);

impl Count {
    const TOTAL_BITS: u32 = 19;
    const TOTAL_MASK: u32 = (1 << Self::TOTAL_BITS) - 1;
    const WIDE: u32 = 1 << 31;

    fn get(self, wide: &HashMap<u32, WideCount>, id: u32) -> WideCount {
        if self.0 == Self::WIDE {
            wide[&id]
        } else {
            WideCount {
                total: self.0 & Self::TOTAL_MASK,
                files: self.0 >> Self::TOTAL_BITS,
            }
        }
    }

    fn set(&mut self, wide: &mut HashMap<u32, WideCount>, id: u32, value: WideCount) {
        if value.total <= Self::TOTAL_MASK && value.files < Self::WIDE >> Self::TOTAL_BITS {
            if self.0 == Self::WIDE {
                wide.remove(&id);
            }
            self.0 = value.files << Self::TOTAL_BITS | value.total;
        } else {
            wide.insert(id, value);
            self.0 = Self::WIDE;
        }
    }

    fn total(self, wide: &HashMap<u32, WideCount>, id: u32) -> u32 {
        if self.0 == Self::WIDE {
            wide[&id].total
        } else {
            self.0 & Self::TOTAL_MASK
        }
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug)]
struct Bigram {
    words: [u32; 2],
    count: Count,
    next: u32,
    trigrams: u32,
}

#[derive(Debug)]
struct Trigram {
    key: [u32; 2], // bigram ID, last word ID
    count: Count,
    next: u32,
}

#[derive(Debug, Default)]
pub(crate) struct Sequences {
    bigrams: Slab<Bigram, 15>,
    trigrams: Slab<Trigram, 15>,
    table: Vec<u32>,
    wide: HashMap<u32, WideCount>,
    pub(crate) dead: usize,
}

fn hash(key: [u32; 2], trigram: bool) -> usize {
    let [a, b] = key;
    // Finalize the packed integer before masking off the table index.
    let mut x = (u64::from(a) << 32 | u64::from(b)) ^ (u64::from(trigram) * 0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    (x ^ (x >> 31)) as usize
}

fn id(index: usize, trigram: bool) -> u32 {
    assert!(
        index < (u32::MAX / 2) as usize,
        "index sequence ID overflow"
    );
    (index as u32) << 1 | u32::from(trigram)
}

fn insert(table: &mut [u32], hash: usize, id: u32) {
    let mask = table.len() - 1;
    let mut slot = hash & mask;
    while table[slot] != NONE {
        slot = (slot + 1) & mask;
    }
    table[slot] = id;
}

pub(crate) struct SequenceRemap([Vec<u32>; 2]);

impl SequenceRemap {
    pub(crate) fn get(&self, id: u32) -> u32 {
        self.0[(id & 1) as usize][(id >> 1) as usize]
    }
}

impl Sequences {
    fn bigram(&self, id: u32) -> &Bigram {
        &self.bigrams[(id >> 1) as usize]
    }

    fn bigram_mut(&mut self, id: u32) -> &mut Bigram {
        &mut self.bigrams[(id >> 1) as usize]
    }

    fn trigram(&self, id: u32) -> &Trigram {
        &self.trigrams[(id >> 1) as usize]
    }

    fn find(&self, key: [u32; 2], trigram: bool, hash: usize) -> Option<u32> {
        if self.table.is_empty() {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut slot = hash & mask;
        loop {
            let id = self.table[slot];
            if id == NONE {
                return None;
            }
            if (id & 1 != 0) == trigram
                && key
                    == if trigram {
                        self.trigram(id).key
                    } else {
                        self.bigram(id).words
                    }
            {
                return Some(id);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn reserve(&mut self) {
        if self.len() < self.table.len() / 4 * 3 {
            return;
        }
        self.table = vec![NONE; (self.table.len() * 2).max(32)];
        for (i, entry) in self.bigrams.iter().enumerate() {
            insert(&mut self.table, hash(entry.words, false), id(i, false));
        }
        for (i, entry) in self.trigrams.iter().enumerate() {
            insert(&mut self.table, hash(entry.key, true), id(i, true));
        }
    }

    fn intern_bigram(&mut self, words: [u32; 2], names: &mut Names) -> u32 {
        let h = hash(words, false);
        if let Some(id) = self.find(words, false, h) {
            return id;
        }
        self.reserve();
        let id = id(self.bigrams.len(), false);
        let head = &mut names.details[words[0] as usize].bigrams;
        self.bigrams.push(Bigram {
            words,
            count: Count::default(),
            next: *head,
            trigrams: NONE,
        });
        *head = id;
        insert(&mut self.table, h, id);
        self.dead += 1;
        id
    }

    fn intern_trigram(&mut self, bigram: u32, last: u32) -> u32 {
        let key = [bigram, last];
        let h = hash(key, true);
        if let Some(id) = self.find(key, true, h) {
            return id;
        }
        self.reserve();
        let id = id(self.trigrams.len(), true);
        let prefix = self.bigram_mut(bigram);
        let next = std::mem::replace(&mut prefix.trigrams, id);
        if next == NONE && prefix.count.is_empty() {
            self.dead -= 1;
        }
        self.trigrams.push(Trigram {
            key,
            count: Count::default(),
            next,
        });
        insert(&mut self.table, h, id);
        self.dead += 1;
        id
    }

    pub(crate) fn add(&mut self, [a, b, c]: [u32; 3], count: u32, names: &mut Names) -> u32 {
        let prefix = self.intern_bigram([a, b], names);
        let (id, old, has_children) = if c == NONE {
            let bigram = &mut self.bigrams[(prefix >> 1) as usize];
            (prefix, &mut bigram.count, bigram.trigrams != NONE)
        } else {
            let id = self.intern_trigram(prefix, c);
            (id, &mut self.trigrams[(id >> 1) as usize].count, false)
        };
        let was_dead = old.is_empty() && !has_children;
        let mut value = old.get(&self.wide, id);
        value.files += 1;
        value.total = value.total.saturating_add(count);
        old.set(&mut self.wide, id, value);
        self.dead -= usize::from(was_dead);
        id
    }

    pub(crate) fn subtract(&mut self, id: u32, count: u32) -> [u32; 3] {
        let (words, old, has_children) = if id & 1 == 0 {
            let bigram = &mut self.bigrams[(id >> 1) as usize];
            let [a, b] = bigram.words;
            ([a, b, NONE], &mut bigram.count, bigram.trigrams != NONE)
        } else {
            let [prefix, c] = self.trigram(id).key;
            let [a, b] = self.bigram(prefix).words;
            (
                [a, b, c],
                &mut self.trigrams[(id >> 1) as usize].count,
                false,
            )
        };
        let mut value = old.get(&self.wide, id);
        value.files -= 1;
        value.total = value.total.saturating_sub(count);
        old.set(&mut self.wide, id, value);
        self.dead += usize::from(value.files == 0 && !has_children);
        words
    }

    pub(crate) fn len(&self) -> usize {
        self.bigrams.len() + self.trigrams.len()
    }

    pub(crate) fn dead_bytes(&self) -> usize {
        self.dead * (size_of::<Bigram>() + size_of::<u32>())
    }

    pub(crate) fn compact(&mut self, ids: &[u32], names: &mut Names) -> SequenceRemap {
        let mut new = Self::default();
        // A zero-count bigram can still be required as a trigram's context.
        let mut bigrams: Vec<_> = self
            .bigrams
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                if entry.count.is_empty() {
                    return NONE;
                }
                let new_id = new.intern_bigram(entry.words.map(|id| ids[id as usize]), names);
                let value = entry.count.get(&self.wide, id(i, false));
                new.bigrams[(new_id >> 1) as usize]
                    .count
                    .set(&mut new.wide, new_id, value);
                new.dead -= 1;
                new_id
            })
            .collect();
        let trigrams = self
            .trigrams
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                if entry.count.is_empty() {
                    return NONE;
                }
                let [old, last] = entry.key;
                let prefix = &mut bigrams[(old >> 1) as usize];
                if *prefix == NONE {
                    *prefix =
                        new.intern_bigram(self.bigram(old).words.map(|id| ids[id as usize]), names);
                }
                let new_id = new.intern_trigram(*prefix, ids[last as usize]);
                let value = entry.count.get(&self.wide, id(i, true));
                new.trigrams[(new_id >> 1) as usize]
                    .count
                    .set(&mut new.wide, new_id, value);
                new.dead -= 1;
                new_id
            })
            .collect();
        *self = new;
        SequenceRemap([bigrams, trigrams])
    }

    pub(crate) fn count(&self, [a, b, c]: [u32; 3]) -> u32 {
        let Some(prefix) = self.find([a, b], false, hash([a, b], false)) else {
            return 0;
        };
        if c == NONE {
            self.bigram(prefix).count.total(&self.wide, prefix)
        } else {
            self.find([prefix, c], true, hash([prefix, c], true))
                .map_or(0, |id| self.trigram(id).count.total(&self.wide, id))
        }
    }

    pub(crate) fn context_counts(&self, context: &[Option<u32>], names: &Names) -> Vec<u32> {
        let mut counts = vec![0u32; names.records.len()];
        if let Some(&Some(last)) = context.last() {
            let mut id = names.details[last as usize].bigrams;
            while id != NONE {
                let entry = self.bigram(id);
                counts[entry.words[1] as usize] = entry.count.total(&self.wide, id);
                id = entry.next;
            }
            if let [Some(first), _] = context
                && let Some(prefix) = self.find([*first, last], false, hash([*first, last], false))
            {
                let mut id = self.bigram(prefix).trigrams;
                while id != NONE {
                    let entry = self.trigram(id);
                    let count = &mut counts[entry.key[1] as usize];
                    *count = count.saturating_add(entry.count.total(&self.wide, id));
                    id = entry.next;
                }
            }
        }
        counts
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        self.bigrams.capacity() * size_of::<Bigram>()
            + self.trigrams.capacity() * size_of::<Trigram>()
            + self.table.capacity() * size_of::<u32>()
            + self.wide.capacity() * (size_of::<(u32, WideCount)>() + 1)
    }
}
