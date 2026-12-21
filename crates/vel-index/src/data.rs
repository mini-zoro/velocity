use crate::{
    changes::{Changes, FileChanges},
    names::{NONE, Names, mask},
    sequences::Sequences,
    slab::Slab,
    trailing::Trailing,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Public scope-derived symbol category. Unknown custom scopes stay `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SymbolKind {
    /// Function, method or callable reference.
    Function,
    /// Class, struct, enum, trait, interface or alias.
    Type,
    /// Module, package or namespace.
    Namespace,
    /// Variable, property, parameter or constant.
    Variable,
    /// Document heading, tag or other markup.
    Markup,
    /// Unclassified metadata-selected symbol.
    #[default]
    Other,
}

#[cfg(test)]
mod fuzzy_tests {
    use super::*;

    fn index_names(names: impl IntoIterator<Item = String>) -> Index {
        let mut index = Index::new();
        let symbols = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| IndexedSymbol {
                name,
                row: i as u32,
                column: 0,
                range: i as u32..i as u32 + 1,
                kind: SymbolKind::Function,
                definition: true,
                reference: false,
            })
            .collect();
        index.replace_file(
            "fixture.rs",
            FileAnalysis {
                symbols,
                ..Default::default()
            },
        );
        index
    }

    #[test]
    fn project_symbols_refine_multiple_terms_with_matching_highlights() {
        let index = index_names(
            [
                "RenderedWidget",
                "WorkspaceRenderer",
                "WorkspaceBuffer",
                "ÉtatDuWorkspace",
            ]
            .map(str::to_owned),
        );
        let query = "workspace render";
        let hits = index.fuzzy_symbols(query, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].location.name, "WorkspaceRenderer");
        assert_eq!(
            index.fuzzy_symbols("render workspace", 10)[0].score,
            hits[0].score
        );
        let mut positions = Vec::new();
        let score = vel_search::fuzzy::LabelMatcher::new(query)
            .score(&hits[0].location.name, Some(&mut positions));
        assert_eq!(score, Some(hits[0].score));
        assert_eq!(positions, (0..15).collect::<Vec<_>>());
        assert_eq!(
            index.fuzzy_symbols("état workspace", 100)[0].location.name,
            "ÉtatDuWorkspace"
        );
    }

    #[test]
    fn project_symbol_winners_match_full_dp_with_a_one_row_limit() {
        let mut labels: Vec<_> = (0..200).map(|i| format!("xxxx_Dat_{i:03}")).collect();
        labels.extend(
            [
                "xd_Data_000",
                "tab_close_sheets",
                "MatchScore",
                "SettingsGuard",
                "set_font_grid",
                "État",
                "pkg.worker",
                "path/component.rs",
            ]
            .map(str::to_owned),
        );
        labels.extend(
            [
                "write_settings_012",
                "write_settings_023",
                "write_settings_345",
            ]
            .map(str::to_owned),
        );
        let index = index_names(labels.clone());
        for query in [
            "dat", "tcs", "sgd", "état", "pkg.w", "/comp", "dat 00", "ws", "ws03",
        ] {
            let mut scorer = vel_search::fuzzy::LabelMatcher::new(query);
            let mut expected: Vec<_> = labels
                .iter()
                .enumerate()
                .filter_map(|(id, label)| {
                    scorer
                        .score(label, None)
                        .map(|score| (std::cmp::Reverse(score), id))
                })
                .collect();
            expected.sort_unstable();
            let actual = index.fuzzy_symbols(query, 10);
            assert_eq!(
                actual.first().map(|h| (h.score, h.location.name.as_str())),
                index
                    .fuzzy_symbols(query, 1)
                    .first()
                    .map(|h| (h.score, h.location.name.as_str())),
                "{query}"
            );
            let actual: Vec<_> = actual
                .into_iter()
                .map(|hit| (hit.score, hit.location.name))
                .collect();
            let expected: Vec<_> = expected
                .into_iter()
                .take(10)
                .map(|(std::cmp::Reverse(score), id)| (score, labels[id].clone()))
                .collect();
            assert_eq!(actual, expected, "{query}");
        }
    }

    #[test]
    fn project_symbols_prepared_names_match_full_dp_with_and_without_digits() {
        use std::cmp::Reverse;
        let long_core = format!("with{}Selection", "_".repeat(457));
        let long_label = format!("{long_core}{}", "1".repeat(64));
        let names = [
            "withSelection0",
            "withSelection000",
            "withSelection99",
            "ws123",
            "ws",
            "XWriteSettings012",
            "writeSettings9",
            "Component0::writeSelection45",
            "with.Selection000",
            "fichiers/withSelection00",
            "é_withSelection02",
            &long_core,
            &long_label,
        ]
        .map(str::to_owned);
        let index = index_names(names.clone());
        for query in [
            "ws",
            "wS",
            "wSe",
            "withselection",
            "ws0",
            "selection 0",
            "ws ws",
            "0",
            "éws",
        ] {
            let mut baseline = vel_search::fuzzy::LabelMatcher::new(query);
            let mut expected: Vec<_> = names
                .iter()
                .enumerate()
                .filter_map(|(id, name)| Some((Reverse(baseline.score(name, None)?), id)))
                .collect();
            expected.sort_unstable();
            for limit in [1, 5, names.len()] {
                let selected: Vec<_> = index
                    .fuzzy_symbols(query, limit)
                    .into_iter()
                    .map(|hit| (Reverse(hit.score), hit.location.row))
                    .collect();
                assert_eq!(selected, expected[..limit.min(expected.len())], "{query}");
            }
        }
    }

    #[test]
    #[ignore = "400k-name paired timing budget; run in release"]
    fn project_symbols_400k_greedy_baseline_budget() {
        use std::{hint::black_box, time::Instant};
        let stems = [
            "render_view",
            "document_snapshot",
            "workspace",
            "with_selection",
            "buffer",
            "apply_patch",
            "write_settings",
            "pending_result",
            "render_workspace",
            "match_symbols",
            "scroll",
            "lookup",
            "visible_row",
            "command",
        ];
        let index = index_names((0..400_000).map(|i| {
            let verb = stems[i / 128 % stems.len()];
            match i / 128 % 4 {
                0 => format!("{verb}_{i:06}"),
                1 => format!("Component{}::{verb}_{i:06}", i / 1024),
                2 => format!("{verb}Impl{i:06}"),
                _ => format!("{verb}{i:06}"),
            }
        }));
        let mut regressions = Vec::new();
        for query in ["r", "rend", "ws", "buf", "tcs"] {
            let measure = |refine| {
                let start = Instant::now();
                for _ in 0..3 {
                    let hits = if refine {
                        index.fuzzy_symbols(black_box(query), 100)
                    } else {
                        index
                            .fuzzy_symbols_impl::<false>(black_box(query), 100, || false)
                            .unwrap()
                    };
                    black_box(hits);
                }
                start.elapsed().as_secs_f64() * 1000. / 3.
            };
            let (mut old, mut new) = (Vec::new(), Vec::new());
            for i in 0..37 {
                let (a, b) = if i % 2 == 0 {
                    (measure(false), measure(true))
                } else {
                    let b = measure(true);
                    (measure(false), b)
                };
                if i >= 6 {
                    old.push(a);
                    new.push(b);
                }
            }
            old.sort_by(f64::total_cmp);
            new.sort_by(f64::total_cmp);
            println!(
                "{query:4} p50 {:.3} -> {:.3} ms; p95 {:.3} -> {:.3} ms",
                old[15], new[15], old[29], new[29]
            );
            if new[15] > old[15] * 1.1 || new[29] > old[29] * 1.1 {
                regressions.push(query);
            }
        }
        assert!(
            regressions.is_empty(),
            "queries above 1.1x greedy budget: {regressions:?}"
        );
    }
}
impl SymbolKind {
    /// Infers a category from public scope naming conventions, most specific scope first.
    pub fn from_scopes(scopes: &[vel_scope::Scope]) -> Self {
        for scope in scopes.iter().rev() {
            let name = scope.build_string();
            if name.contains("function") || name.contains("method") {
                return Self::Function;
            }
            if [
                "class",
                "struct",
                "enum",
                "union",
                "trait",
                "interface",
                "type",
            ]
            .iter()
            .any(|part| name.split('.').any(|p| p == *part))
            {
                return Self::Type;
            }
            if name.contains("namespace") || name.contains("module") || name.contains("package") {
                return Self::Namespace;
            }
            if name.starts_with("variable") || name.starts_with("constant") {
                return Self::Variable;
            }
            if name.contains("heading") || name.contains("toc-list") || name.contains("tag") {
                return Self::Markup;
            }
        }
        Self::Other
    }
}
/// Metadata-selected name and its original position in one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedSymbol {
    /// Transformed index name.
    pub name: String,
    /// Zero-based row.
    pub row: u32,
    /// Zero-based UTF-8 byte column.
    pub column: u32,
    /// Original absolute UTF-8 byte range.
    pub range: Range<u32>,
    /// Public category inferred from scopes.
    pub kind: SymbolKind,
    /// Definition index membership (can coexist with reference membership).
    pub definition: bool,
    /// Reference index membership.
    pub reference: bool,
}
/// Per-file word, sequence and punctuation counters, replaceable without stale contributions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordStatistics {
    /// Case-sensitive words and occurrence counts.
    pub words: BTreeMap<String, u32>,
    /// Consecutive word sequences of length two or three, reset at newlines.
    pub sequences: BTreeMap<Vec<String>, u32>,
    /// Word and directly trailing punctuation, e.g. ("println", "!(").
    pub trailing: BTreeMap<(String, String), u32>,
}

/// Reusable probe keys so `WordStatistics` can populate its owned maps directly
/// without allocating temporary keys on map hits or holding a second borrowed map.
#[derive(Debug, Default)]
pub(crate) struct WordScratch {
    seq2: Vec<String>,
    seq3: Vec<String>,
    trailing_key: (String, String),
}

impl WordScratch {
    pub(crate) fn has_capacity(&self) -> bool {
        self.seq2.capacity() != 0
            || self.seq3.capacity() != 0
            || self.trailing_key.0.capacity() != 0
            || self.trailing_key.1.capacity() != 0
    }
}

impl WordStatistics {
    /// Tokenizes UTF-8 words, retaining word sequences and trailing punctuation.
    pub fn from_text(text: &str) -> Self {
        Self::from_text_cancellable(text, &|| false).expect("word scan is not cancellable")
    }

    pub(crate) fn from_text_cancellable(text: &str, cancelled: &dyn Fn() -> bool) -> Option<Self> {
        let mut scratch = WordScratch::default();
        Self::from_text_cancellable_with_scratch(text, &mut scratch, cancelled)
    }

    pub(crate) fn from_text_cancellable_with_scratch(
        text: &str,
        scratch: &mut WordScratch,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<Self> {
        let mut out = Self::default();
        for line in text.lines() {
            if !out.scan_line(line, scratch, cancelled) {
                return None;
            }
        }
        if cancelled() {
            return None;
        }
        Some(out)
    }

    pub(crate) fn from_rope(text: &vel_text::Text) -> Self {
        let mut out = Self::default();
        let mut scratch = WordScratch::default();
        let mut line_buf = String::new();
        for line in text.lines() {
            let mut chunks = line.chunks();
            let borrowed = match (chunks.next(), chunks.next()) {
                (None, _) => "",
                (Some(single), None) => single,
                (Some(first), Some(second)) => {
                    line_buf.clear();
                    line_buf.reserve(line.len_bytes());
                    line_buf.push_str(first);
                    line_buf.push_str(second);
                    for rest in chunks {
                        line_buf.push_str(rest);
                    }
                    line_buf.as_str()
                }
            };
            let borrowed = borrowed.strip_suffix('\r').unwrap_or(borrowed);
            let completed = out.scan_line(borrowed, &mut scratch, &|| false);
            debug_assert!(completed);
        }
        out
    }

    fn scan_line(
        &mut self,
        line: &str,
        scratch: &mut WordScratch,
        cancelled: &dyn Fn() -> bool,
    ) -> bool {
        let mut check_at = 0;
        let mut start = None;
        let (mut previous, mut before_previous) = (None::<&str>, None::<&str>);
        for (b, c) in line
            .char_indices()
            .chain(std::iter::once((line.len(), ' ')))
        {
            if b >= check_at {
                if cancelled() {
                    return false;
                }
                check_at = b.saturating_add(4096);
            }
            if c.is_alphanumeric() || c == '_' {
                start.get_or_insert(b);
                continue;
            }
            let Some(a) = start.take() else {
                continue;
            };
            let word = &line[a..b];
            if let Some(count) = self.words.get_mut(word) {
                *count += 1;
            } else {
                self.words.insert(word.to_owned(), 1);
            }
            if let Some(previous) = previous {
                if scratch.seq2.len() != 2 {
                    scratch.seq2.resize_with(2, String::new);
                }
                scratch.seq2[0].clear();
                scratch.seq2[0].push_str(previous);
                scratch.seq2[1].clear();
                scratch.seq2[1].push_str(word);
                if let Some(count) = self.sequences.get_mut(scratch.seq2.as_slice()) {
                    *count += 1;
                } else {
                    self.sequences
                        .insert(vec![previous.to_owned(), word.to_owned()], 1);
                }
                if let Some(before) = before_previous {
                    if scratch.seq3.len() != 3 {
                        scratch.seq3.resize_with(3, String::new);
                    }
                    scratch.seq3[0].clear();
                    scratch.seq3[0].push_str(before);
                    scratch.seq3[1].clear();
                    scratch.seq3[1].push_str(previous);
                    scratch.seq3[2].clear();
                    scratch.seq3[2].push_str(word);
                    if let Some(count) = self.sequences.get_mut(scratch.seq3.as_slice()) {
                        *count += 1;
                    } else {
                        self.sequences.insert(
                            vec![before.to_owned(), previous.to_owned(), word.to_owned()],
                            1,
                        );
                    }
                }
            }
            before_previous = previous;
            previous = Some(word);
            let end = line[b..]
                .char_indices()
                .find(|(_, c)| c.is_whitespace() || c.is_alphanumeric() || *c == '_')
                .map_or(line.len(), |(at, _)| b + at);
            if end > b {
                let punct = &line[b..end];
                scratch.trailing_key.0.clear();
                scratch.trailing_key.0.push_str(word);
                scratch.trailing_key.1.clear();
                scratch.trailing_key.1.push_str(punct);
                if let Some(count) = self.trailing.get_mut(&scratch.trailing_key) {
                    *count += 1;
                } else {
                    self.trailing.insert((word.to_owned(), punct.to_owned()), 1);
                }
            }
        }
        true
    }
}
/// Analysis payload accepted by the in-memory index and stored in the journal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAnalysis {
    /// Definitions and references.
    pub symbols: Vec<IndexedSymbol>,
    /// Completion statistics.
    pub words: WordStatistics,
}
impl FileAnalysis {
    /// Fast O(1) estimate of heap bytes retained by this payload while queued or serialized.
    pub(crate) fn estimated_bytes(&self) -> u64 {
        let symbols = self
            .symbols
            .capacity()
            .saturating_mul(size_of::<IndexedSymbol>() + 24);
        let words = self.words.words.len().saturating_mul(80);
        let sequences = self.words.sequences.len().saturating_mul(176);
        let trailing = self.words.trailing.len().saturating_mul(104);
        symbols
            .saturating_add(words)
            .saturating_add(sequences)
            .saturating_add(trailing) as u64
    }
}
/// Owned query result. Coordinates are zero-based UTF-8; paths are absolute for project files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolLocation {
    /// Source file.
    pub file: PathBuf,
    /// Transformed index name.
    pub name: String,
    /// Zero-based row.
    pub row: usize,
    /// Zero-based UTF-8 byte column.
    pub column: usize,
    /// Original UTF-8 byte range.
    pub range: Range<usize>,
    /// Scope-derived category.
    pub kind: SymbolKind,
}
/// Ranked project symbol.
#[derive(Debug, Clone)]
pub struct SymbolMatch {
    /// Source location.
    pub location: SymbolLocation,
    /// Higher is a better fuzzy match.
    pub score: i64,
}
/// A word candidate enriched by project context.
#[derive(Debug, Clone)]
pub struct WordSuggestion {
    /// Word spelling.
    pub word: String,
    /// Project occurrence count.
    pub frequency: u32,
    /// Matching preceding bigram/trigram count.
    pub context_count: u32,
    /// Most frequent directly trailing punctuation for this word.
    pub trailing: String,
    /// Fuzzy quality plus bounded frequency/context bonuses.
    pub score: i64,
    /// Scope-derived category when this word is also a definition.
    pub kind: SymbolKind,
}
#[derive(Debug, Clone, Copy)]
struct Slot {
    name: u32,
    file: u32,
    row: u32,
    column: u32,
    start: u32,
    end: u32,
    next: u32,
    flags: u8,
    kind: SymbolKind,
}
#[derive(Debug)]
struct File {
    path: Arc<Path>,
    changes: FileChanges,
}
/// Compact, mutable in-memory index. The background service serializes writes; queries need only
/// a shared lock. Deleted slots are reused and exact lookup follows name-local posting chains.
#[derive(Debug, Default)]
pub struct Index {
    names: Names,
    slots: Slab<Slot>,
    free: Vec<u32>,
    files: Vec<Option<File>>,
    free_files: Vec<u32>,
    paths: HashMap<Arc<Path>, u32>,
    changes: Changes,
    sequences: Sequences,
    trailing: Trailing,
    symbols: usize,
}
impl Index {
    /// New empty index (also useful for embedded callers/tests).
    pub fn new() -> Self {
        Self::default()
    }
    /// Replaces one file's complete contributions, removing old definitions, references and stats.
    pub fn replace_file(&mut self, path: impl Into<PathBuf>, analysis: FileAnalysis) {
        let path = path.into();
        let file = if let Some(&id) = self.paths.get(path.as_path()) {
            self.remove_contributions(id);
            id
        } else {
            let id = self.free_files.pop().unwrap_or_else(|| {
                let id = u32::try_from(self.files.len()).expect("index file ID overflow");
                assert_ne!(id, NONE);
                id
            });
            let path = Arc::<Path>::from(path);
            let file = Some(File {
                path: Arc::clone(&path),
                changes: FileChanges::default(),
            });
            if id as usize == self.files.len() {
                self.files.push(file);
            } else {
                self.files[id as usize] = file;
            }
            self.paths.insert(path, id);
            id
        };
        let start = self.changes.offset();
        for symbol in analysis.symbols {
            if !symbol.definition && !symbol.reference || symbol.name.trim().is_empty() {
                continue;
            }
            let name = self.names.intern(&symbol.name);
            let entry = &mut self.names.records[name as usize];
            let id = self.free.pop().unwrap_or_else(|| {
                let id = u32::try_from(self.slots.len()).expect("index symbol ID overflow");
                assert_ne!(id, NONE);
                id
            });
            let slot = Slot {
                name,
                file,
                row: symbol.row,
                column: symbol.column,
                start: symbol.range.start,
                end: symbol.range.end,
                next: entry.head,
                flags: u8::from(symbol.definition) | (u8::from(symbol.reference) * 2),
                kind: symbol.kind,
            };
            if id as usize == self.slots.len() {
                self.slots.push(slot);
            } else {
                self.slots[id as usize] = slot;
            }
            entry.head = id;
            entry.definitions += u32::from(symbol.definition);
            self.changes.push_symbol(id);
            self.symbols += 1;
        }
        let symbols = self.changes.offset();
        for (word, count) in analysis.words.words {
            if count == 0 {
                continue;
            }
            let id = self.names.intern(&word);
            self.names.records[id as usize].frequency = self.names.records[id as usize]
                .frequency
                .saturating_add(count);
            self.changes.push_count(id, count);
        }
        let words = self.changes.offset();
        for (sequence, count) in analysis.words.sequences {
            if count == 0 || !(2..=3).contains(&sequence.len()) {
                continue;
            }
            let mut ids = [NONE; 3];
            for (i, word) in sequence.iter().enumerate() {
                ids[i] = self.names.intern(word);
            }
            let id = self.sequences.add(ids, count, &mut self.names);
            self.changes.push_count(id, count);
        }
        let sequences = self.changes.offset();
        for ((word, punct), count) in analysis.words.trailing {
            if count == 0 {
                continue;
            }
            let word = self.names.intern(&word);
            let head = &mut self.names.details[word as usize].trailing;
            let id = self.trailing.add(word, &punct, count, head);
            self.changes.push_count(id, count);
        }
        self.files[file as usize].as_mut().unwrap().changes =
            FileChanges([start, symbols, words, sequences, self.changes.offset()]);
        self.compact_if_needed();
    }
    /// Removes file contributions; other files containing the same name remain indexed.
    pub fn remove_file(&mut self, path: &Path) {
        let Some(file) = self.paths.remove(path) else {
            return;
        };
        if self.paths.is_empty() {
            *self = Self::default();
            return;
        }
        self.remove_contributions(file);
        self.files[file as usize] = None;
        self.free_files.push(file);
        self.compact_if_needed();
    }
    fn remove_contributions(&mut self, file: u32) {
        let data = std::mem::take(&mut self.files[file as usize].as_mut().unwrap().changes);
        self.changes.dead += data.len();
        let names: std::collections::HashSet<_> = self
            .changes
            .symbols(data)
            .map(|id| self.slots[id as usize].name)
            .collect();
        for name in names {
            let record = &mut self.names.records[name as usize];
            let mut cursor = record.head;
            let mut previous = NONE;
            while cursor != NONE {
                let old = self.slots[cursor as usize];
                if old.file == file {
                    if previous == NONE {
                        record.head = old.next;
                    } else {
                        self.slots[previous as usize].next = old.next;
                    }
                    record.definitions -= u32::from(old.flags & 1 != 0);
                    self.slots[cursor as usize].flags = 0;
                    self.free.push(cursor);
                    self.symbols -= 1;
                } else {
                    previous = cursor;
                }
                cursor = old.next;
            }
        }
        for id in self.changes.symbols(data) {
            self.names.release(self.slots[id as usize].name);
        }
        let [_, symbols, words, sequences, end] = data.0;
        for (id, count) in self.changes.counts(symbols, words) {
            let frequency = &mut self.names.records[id as usize].frequency;
            *frequency = frequency.saturating_sub(count);
            self.names.release(id);
        }
        for (id, count) in self.changes.counts(words, sequences) {
            for id in self
                .sequences
                .subtract(id, count)
                .into_iter()
                .filter(|&id| id != NONE)
            {
                self.names.release(id);
            }
        }
        for (id, count) in self.changes.counts(sequences, end) {
            self.trailing.subtract(id, count, &mut self.names);
        }
    }
    fn compact_if_needed(&mut self) {
        let dead = self.names.dead
            + self.sequences.dead
            + self.trailing.dead
            + self.free.len()
            + self.free_files.len();
        let total = self.names.records.len()
            + self.sequences.len()
            + self.trailing.len()
            + self.slots.len()
            + self.files.len();
        let bytes = self.names.dead_bytes
            + self.sequences.dead_bytes()
            + self.trailing.dead_bytes
            + self.changes.dead
            + self.free.len() * (size_of::<Slot>() + size_of::<u32>())
            + self.free_files.len() * (size_of::<Option<File>>() + size_of::<u32>());
        if dead <= total / 4 && bytes < 32 * 1024 * 1024 {
            // Repeated saves can leave an almost unchanged vocabulary but still
            // append a new undo span. Reclaim that independently of the tables.
            if self.changes.dead > (self.changes.len() / 4).max(1024) {
                self.compact_changes();
            }
            return;
        }

        // Runs on the index writer. Remap in original order (including posting links
        // and name-ID tie breaks); nothing partially remapped is visible to readers.
        let names = self.names.compact();
        let sequences = self.sequences.compact(&names, &mut self.names);
        let trailing = self.trailing.compact(&names, &mut self.names);

        let mut files = Vec::with_capacity(self.paths.len());
        let mut file_ids = Vec::with_capacity(self.files.len());
        for file in std::mem::take(&mut self.files) {
            if let Some(file) = file {
                file_ids.push(files.len() as u32);
                files.push(Some(file));
            } else {
                file_ids.push(NONE);
            }
        }
        self.files = files;
        self.free_files = Vec::new();
        for id in self.paths.values_mut() {
            *id = file_ids[*id as usize];
        }
        self.paths.shrink_to_fit();

        let mut slots = Slab::default();
        let slot_ids: Vec<_> = self
            .slots
            .iter()
            .map(|old| {
                if old.flags == 0 {
                    return NONE;
                }
                let id = slots.len() as u32;
                slots.push(Slot {
                    file: file_ids[old.file as usize],
                    name: names[old.name as usize],
                    ..*old
                });
                id
            })
            .collect();
        self.slots = slots;
        self.free = Vec::new();
        for id in 0..self.slots.len() {
            let next = &mut self.slots[id].next;
            if *next != NONE {
                *next = slot_ids[*next as usize];
            }
        }
        for id in 0..self.names.records.len() {
            let head = &mut self.names.records[id].head;
            if *head != NONE {
                *head = slot_ids[*head as usize];
            }
        }
        let old = std::mem::take(&mut self.changes);
        for file in self.files.iter_mut().flatten() {
            file.changes = old.rewrite(
                file.changes,
                &mut self.changes,
                &slot_ids,
                [&|id| names[id as usize], &|id| sequences.get(id), &|id| {
                    trailing[id as usize]
                }],
            );
        }
    }

    fn compact_changes(&mut self) {
        let old = std::mem::take(&mut self.changes);
        for file in self.files.iter_mut().flatten() {
            file.changes = old.copy(file.changes, &mut self.changes);
        }
    }
    /// Number of active definition/reference locations.
    pub fn symbol_count(&self) -> usize {
        self.symbols
    }
    /// Estimated retained allocation bytes, excluding allocator overhead and temporary queries.
    pub fn storage_bytes(&self) -> usize {
        self.names.storage_bytes()
            + self.slots.capacity() * std::mem::size_of::<Slot>()
            + self.free.capacity() * 4
            + self.free_files.capacity() * 4
            + self.files.capacity() * size_of::<Option<File>>()
            + self.paths.capacity() * (size_of::<(Arc<Path>, u32)>() + 1)
            + self
                .paths
                .keys()
                .map(|p| p.as_os_str().len() + 2 * size_of::<usize>())
                .sum::<usize>()
            + self.changes.storage_bytes()
            + self.sequences.storage_bytes()
            + self.trailing.storage_bytes()
    }
    fn location(&self, slot: Slot) -> SymbolLocation {
        SymbolLocation {
            file: self.files[slot.file as usize]
                .as_ref()
                .unwrap()
                .path
                .to_path_buf(),
            name: self.names.text(slot.name).into(),
            row: slot.row as usize,
            column: slot.column as usize,
            range: slot.start as usize..slot.end as usize,
            kind: slot.kind,
        }
    }
    fn lookup(&self, name: &str, flag: u8) -> Vec<SymbolLocation> {
        let Some(id) = self.names.find(name) else {
            return Vec::new();
        };
        let mut slot = self.names.records[id as usize].head;
        let mut out = Vec::new();
        while slot != NONE {
            let record = self.slots[slot as usize];
            if record.flags & flag != 0 {
                out.push(self.location(record));
            }
            slot = record.next;
        }
        out.sort_by(|a, b| a.file.cmp(&b.file).then(a.range.start.cmp(&b.range.start)));
        out
    }
    /// Exact, case-sensitive definition lookup.
    pub fn lookup_definition(&self, name: &str) -> Vec<SymbolLocation> {
        self.lookup(name, 1)
    }
    /// Exact, case-sensitive reference lookup.
    pub fn lookup_references(&self, name: &str) -> Vec<SymbolLocation> {
        self.lookup(name, 2)
    }
    /// Top-K fuzzy definitions, ordered by score and stable source location.
    pub fn fuzzy_symbols(&self, query: &str, k: usize) -> Vec<SymbolMatch> {
        self.fuzzy_symbols_cancel(query, k, || false)
            .unwrap_or_default()
    }
    /// Cancellable top-K lookup, checking cancellation at least every 256 interned names.
    pub fn fuzzy_symbols_cancel(
        &self,
        query: &str,
        k: usize,
        cancel: impl Fn() -> bool + Sync,
    ) -> Option<Vec<SymbolMatch>> {
        self.fuzzy_symbols_impl::<true>(query, k, cancel)
    }

    fn fuzzy_symbols_impl<const REFINE: bool>(
        &self,
        query: &str,
        k: usize,
        cancel: impl Fn() -> bool + Sync,
    ) -> Option<Vec<SymbolMatch>> {
        if cancel() {
            return None;
        }
        if k == 0 {
            return Some(Vec::new());
        }
        let terms: Vec<_> = query.split_whitespace().collect();
        let required = terms.iter().fold(0, |bits, term| bits | mask(term));
        let scan = |range: Range<usize>| -> Option<Vec<(i64, u32)>> {
            use crate::names::FuzzyScorer;
            use std::{cmp::Reverse, collections::BinaryHeap};
            let mut legacy = (!REFINE).then(|| FuzzyScorer::new(query));
            let mut exact = REFINE.then(|| vel_search::fuzzy::LabelMatcher::new(query));
            let mut best: BinaryHeap<std::cmp::Reverse<(i64, Reverse<u32>)>> =
                BinaryHeap::with_capacity(k.min(1024));
            let mut cutoff = i64::MIN;
            for id in range {
                if id % 256 == 0 && cancel() {
                    return None;
                }
                let name = &self.names.records[id];
                if name.definitions == 0 || name.mask & required != required {
                    continue;
                }
                let score = if terms.is_empty() {
                    Some(0)
                } else if let Some(scorer) = &mut exact {
                    // IDs increase within this range, so any equal score
                    // already in the heap wins the tie.
                    let (label, core_end) = self.names.label(id as u32);
                    scorer.score_above(label, core_end, cutoff)
                } else {
                    legacy.as_mut().unwrap().score(self.names.text(id as u32))
                };
                if let Some(score) = score {
                    let key = (score, Reverse(id as u32));
                    if best.len() < k {
                        best.push(Reverse(key));
                        if best.len() == k {
                            cutoff = best.peek().unwrap().0.0;
                        }
                    } else if score > cutoff {
                        *best.peek_mut().unwrap() = Reverse(key);
                        cutoff = best.peek().unwrap().0.0;
                    }
                }
                if terms.is_empty() && best.len() == k {
                    break;
                }
            }
            Some(
                best.into_iter()
                    .map(|Reverse((score, Reverse(id)))| (score, id))
                    .collect(),
            )
        };
        let count = self.names.records.len();
        let mut hits = if count >= 200_000 && !terms.is_empty() {
            std::thread::scope(|scope| {
                let scan = &scan;
                let step = count.div_ceil(8);
                let first_worker = if REFINE { step } else { 0 };
                let handles: Vec<_> = (first_worker..count)
                    .step_by(step)
                    .map(|start| scope.spawn(move || scan(start..(start + step).min(count))))
                    .collect();
                let mut hits = if REFINE { scan(0..step)? } else { Vec::new() };
                for handle in handles {
                    hits.extend(handle.join().ok()??);
                }
                Some(hits)
            })?
        } else {
            scan(0..count)?
        };
        let cmp = |a: &(i64, u32), b: &(i64, u32)| b.0.cmp(&a.0).then(a.1.cmp(&b.1));
        hits.sort_unstable_by(cmp);
        hits.truncate(k);
        let mut out = Vec::new();
        for (score, id) in hits {
            let mut slot = self.names.records[id as usize].head;
            let remaining = k - out.len();
            let mut locations = std::collections::BinaryHeap::new();
            while slot != NONE {
                if slot.is_multiple_of(256) && cancel() {
                    return None;
                }
                let record = self.slots[slot as usize];
                if record.flags & 1 != 0 {
                    let key = (
                        self.files[record.file as usize]
                            .as_ref()
                            .unwrap()
                            .path
                            .as_ref(),
                        record.start,
                        slot,
                    );
                    if locations.len() < remaining {
                        locations.push(key);
                    } else if locations.peek().is_some_and(|worst| key < *worst) {
                        *locations.peek_mut().unwrap() = key;
                    }
                }
                slot = record.next;
            }
            for (_, _, slot) in locations.into_sorted_vec() {
                out.push(SymbolMatch {
                    location: self.location(self.slots[slot as usize]),
                    score,
                });
                if out.len() == k {
                    return Some(out);
                }
            }
        }
        Some(out)
    }
    /// Word-sequence count; accepts two or three case-sensitive words.
    pub fn sequence_count(&self, sequence: &[&str]) -> u32 {
        if !(2..=3).contains(&sequence.len()) {
            return 0;
        }
        let mut ids = [NONE; 3];
        for (i, word) in sequence.iter().enumerate() {
            let Some(id) = self.names.find(word) else {
                return 0;
            };
            ids[i] = id;
        }
        self.sequences.count(ids)
    }
    /// Exact project word frequency.
    pub fn word_count(&self, word: &str) -> u32 {
        self.names
            .find(word)
            .map_or(0, |id| self.names.records[id as usize].frequency)
    }
    /// Top-K word candidates using up to two preceding words and directly trailing punctuation.
    pub fn suggest_words(
        &self,
        query: &str,
        preceding: &[&str],
        k: usize,
        cancel: impl Fn() -> bool,
    ) -> Option<Vec<WordSuggestion>> {
        self.suggest_words_for(std::slice::from_ref(&query), preceding, k, cancel)
    }
    /// Like `suggest_words`, requiring compatibility with every caret prefix before top-K
    /// selection. Duplicate prefixes can be removed by the caller.
    pub fn suggest_words_for(
        &self,
        queries: &[&str],
        preceding: &[&str],
        k: usize,
        cancel: impl Fn() -> bool,
    ) -> Option<Vec<WordSuggestion>> {
        let required = queries.iter().fold(0, |bits, query| bits | mask(query));
        let context: Vec<_> = preceding
            .iter()
            .rev()
            .take(2)
            .rev()
            .map(|word| self.names.find(word))
            .collect();
        let context_counts = self.sequences.context_counts(&context, &self.names);
        use std::{cmp::Reverse, collections::BinaryHeap};
        if k == 0 {
            return Some(Vec::new());
        }
        let mut scorers: Vec<_> = queries
            .iter()
            .map(|query| crate::names::FuzzyScorer::new(query))
            .collect();
        let mut best: BinaryHeap<Reverse<(i64, Reverse<u32>, u32)>> =
            BinaryHeap::with_capacity(k.min(1024));
        for (id, name) in self.names.records.iter().enumerate() {
            if id % 256 == 0 && cancel() {
                return None;
            }
            if name.frequency == 0 && name.definitions == 0 || name.mask & required != required {
                continue;
            }
            let word = self.names.text(id as u32);
            let score = if scorers.len() == 1 {
                scorers[0].score(word)
            } else {
                let count = scorers.len().max(1);
                scorers
                    .iter_mut()
                    .try_fold(0i64, |total, scorer| {
                        scorer.score(word).map(|score| total + score)
                    })
                    .map(|score| score / count as i64)
            };
            if let Some(mut score) = score {
                let context_count = context_counts[id];
                score +=
                    name.frequency.max(1).ilog2() as i64 * 3 + context_count.min(50) as i64 * 8;
                let key = (score, Reverse(id as u32), context_count);
                if best.len() < k {
                    best.push(Reverse(key));
                } else if best.peek().is_some_and(|worst| key > worst.0) {
                    *best.peek_mut().unwrap() = Reverse(key);
                }
            }
        }
        let mut hits: Vec<_> = best
            .into_iter()
            .map(|Reverse((score, Reverse(id), context_count))| (score, id, context_count))
            .collect();
        hits.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        Some(
            hits.into_iter()
                .map(|(score, id, context_count)| {
                    let trailing = self.trailing.best(self.names.details[id as usize].trailing);
                    let mut slot = self.names.records[id as usize].head;
                    let mut kind = SymbolKind::Other;
                    while slot != NONE {
                        let record = self.slots[slot as usize];
                        if record.flags & 1 != 0 {
                            kind = record.kind;
                            break;
                        }
                        slot = record.next;
                    }
                    WordSuggestion {
                        word: self.names.text(id).into(),
                        frequency: self.names.records[id as usize].frequency,
                        context_count,
                        kind,
                        trailing: trailing.into(),
                        score,
                    }
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod reclamation_tests {
    use super::*;

    fn analysis(text: &str) -> FileAnalysis {
        FileAnalysis {
            words: WordStatistics::from_text(text),
            ..Default::default()
        }
    }

    #[test]
    fn removed_files_and_names_do_not_accumulate_across_index_churn() {
        let mut index = Index::new();
        index.replace_file("live", analysis("common word word"));
        let baseline = index.storage_bytes();
        for i in 0..2048 {
            let word = format!("zombie{i}");
            let path = PathBuf::from(format!("old-{i}.txt"));
            index.replace_file(&path, analysis(&format!("common {word}")));
            assert_eq!(index.sequence_count(&["common", &word]), 1);
            index.remove_file(&path);
            assert_eq!(index.sequence_count(&["common", &word]), 0);
            assert!(index.names.find(&word).is_none());
            assert!(!index.paths.contains_key(path.as_path()));
        }
        assert!(index.storage_bytes() <= baseline + 4096);
        assert_eq!(index.word_count("word"), 2);
        assert_eq!(index.sequence_count(&["common", "word"]), 1);
        index.remove_file(Path::new("live"));
        assert_eq!(index.storage_bytes(), 0);
    }

    #[test]
    fn replacement_and_removal_remap_records_across_slabs() {
        const COUNT: u32 = (1 << 16) + 2;
        let mut index = Index::new();
        index.replace_file("other.rs", analysis("keep shared!(right)"));
        let mut large = FileAnalysis::default();
        for i in 0..COUNT {
            let word = format!("name_{i:05}");
            large.symbols.push(IndexedSymbol {
                name: word.clone(),
                row: i,
                column: 2,
                range: i * 12..i * 12 + 10,
                kind: SymbolKind::Function,
                definition: true,
                reference: i % 2 != 0,
            });
            large.words.words.insert(word.clone(), i + 1);
            large
                .words
                .sequences
                .insert(vec![word.clone(), "shared".into()], 2);
            large.words.trailing.insert((word, "!(".into()), 2);
        }
        index.replace_file("large.rs", large);
        let last = "name_65537";
        assert!(index.changes.len() > 1 << 19);
        assert_eq!(index.lookup_references(last)[0].row, (COUNT - 1) as usize);
        assert_eq!(index.lookup_definition(last)[0].file, Path::new("large.rs"));
        assert_eq!(index.word_count(last), COUNT);
        assert_eq!(index.sequence_count(&[last, "shared"]), 2);
        let hits = index.suggest_words(last, &[], 1, || false).unwrap();
        assert_eq!((&*hits[0].word, &*hits[0].trailing), (last, "!("));
        index.replace_file("large.rs", analysis("keep shared tail"));
        assert!(index.lookup_definition(last).is_empty());
        assert_eq!(index.sequence_count(&[last, "shared"]), 0);
        assert_eq!(index.sequence_count(&["keep", "shared"]), 2);
        index.remove_file(Path::new("other.rs"));
        assert_eq!(index.word_count("shared"), 1);
        assert_eq!(index.sequence_count(&["keep", "shared", "tail"]), 1);
        index.remove_file(Path::new("large.rs"));
        assert_eq!(index.storage_bytes(), 0);
    }

    #[test]
    fn trigram_only_contexts_and_saturated_contributions_survive_compaction() {
        let sequence = ["lhs", "rhs", "result"];
        let mut trigram = FileAnalysis::default();
        trigram
            .words
            .sequences
            .insert(sequence.map(str::to_owned).to_vec(), u32::MAX);
        let mut index = Index::new();
        index.replace_file("a", trigram.clone());
        index.replace_file("b", trigram);
        index.replace_file(
            "trigger",
            analysis("a b c d e f g h i j k l m n o p q r s t"),
        );
        assert_eq!(index.sequence_count(&sequence[..2]), 0);
        assert_eq!(index.sequence_count(&sequence), u32::MAX);
        index.remove_file(Path::new("a"));
        index.remove_file(Path::new("trigger"));
        assert_eq!(index.sequence_count(&sequence), 0);
        index.replace_file("word", analysis("lhs rhs result"));
        assert_eq!(index.sequence_count(&sequence), 1);
        index.remove_file(Path::new("b"));
        assert_eq!(index.sequence_count(&sequence), 0);
        assert_eq!(index.sequence_count(&sequence[..2]), 1);
    }

    #[test]
    fn owned_word_statistics_scratch_reuse_and_rope_scan_match_reference() {
        let mut scratch = WordScratch::default();
        assert!(!scratch.has_capacity());

        let samples = [
            "",
            "single",
            "fn café(arg_1) -> Result<u32, Error> {\r\n    println!(café);\r\n    println!(café);\r\n}\r\n",
            "alpha beta gamma delta\nalpha beta gamma\rstandalone_cr!(ok) ::trail",
        ];
        for sample in samples {
            let direct = WordStatistics::from_text(sample);
            let reused =
                WordStatistics::from_text_cancellable_with_scratch(sample, &mut scratch, &|| false)
                    .unwrap();
            assert_eq!(direct, reused);
            assert_eq!(
                direct,
                WordStatistics::from_rope(&vel_text::Text::from(sample))
            );
        }

        // Also exercise a multi-chunk rope so chunk-boundary line reassembly is covered.
        let long = "let value_one = call!(value_two, value_three);\r\n".repeat(400);
        let rope = vel_text::Text::from(long.as_str());
        assert!(rope.chunks().count() > 1);
        let from_str =
            WordStatistics::from_text_cancellable_with_scratch(&long, &mut scratch, &|| false)
                .unwrap();
        assert_eq!(from_str, WordStatistics::from_rope(&rope));
        assert!(scratch.has_capacity());
        assert!(
            WordStatistics::from_text_cancellable_with_scratch(&long, &mut scratch, &|| true)
                .is_none()
        );
        let fa = FileAnalysis {
            symbols: Vec::new(),
            words: from_str,
        };
        assert!(fa.estimated_bytes() > 0);
    }
}
