//! UTF-8 spellings addressed by a 32-bit slab/byte offset.
const SHIFT: u32 = 19;
const BLOCK: usize = 1 << SHIFT;

#[derive(Debug, Default)]
pub(crate) struct TextPool(Vec<String>);

impl TextPool {
    pub(crate) fn push(&mut self, text: &str) -> u32 {
        if self.0.last().is_none_or(|block| {
            block.len() >= BLOCK || block.len().saturating_add(text.len()) > BLOCK
        }) {
            assert!(
                self.0.len() <= (u32::MAX >> SHIFT) as usize,
                "index text pool exceeds 4 GiB"
            );
            self.0.push(String::with_capacity(if self.0.is_empty() {
                text.len()
            } else {
                BLOCK.max(text.len())
            }));
        }
        let id = self.0.len() as u32 - 1;
        let block = self.0.last_mut().unwrap();
        let start = (id << SHIFT) | block.len() as u32;
        block.push_str(text);
        start
    }

    pub(crate) fn get(&self, start: u32, len: usize) -> &str {
        let offset = start as usize & (BLOCK - 1);
        &self.0[(start >> SHIFT) as usize][offset..offset + len]
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        self.0.capacity() * size_of::<String>() + self.0.iter().map(String::capacity).sum::<usize>()
    }
}
