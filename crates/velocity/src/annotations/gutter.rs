//! Paint-only line projection while the annotation worker catches up.
use vel_buffer::ChangeSet;
use vel_diff::{Hunk, HunkKind};
use vel_text::Text;

#[derive(Clone, Copy, Debug)]
pub(super) enum GutterRows {
    Hidden,
    Same,
    Ends {
        published_lines: usize,
        prefix: usize,
        suffix: usize,
    },
}

impl GutterRows {
    pub(super) fn observe(&mut self, before: &Text, after: &Text, changes: &ChangeSet) {
        let edits = changes.changes();
        if matches!(self, Self::Hidden)
            || super::preserves_line_positions(before, after, edits.iter().map(|c| &c.old_range))
        {
            return;
        }
        let [edit] = edits else {
            *self = Self::Hidden;
            return;
        };
        let old = &edit.old_range;
        let old_lines = before.len_lines();
        let new_lines = after.len_lines();
        let first = before.byte_to_line(old.start);
        // Keep only the rows outside a split or join, plus any whole row that
        // survives an insertion/deletion exactly at its boundary.
        let (prefix, suffix_start) = if old.is_empty() && new_lines == old_lines + 1 {
            if old.start == before.line_to_byte(first)
                && after.byte_at(old.start + edit.new_len - 1) == b'\n'
            {
                (first, first)
            } else if old.start < before.len_bytes()
                && before.byte_at(old.start) == b'\n'
                && after.byte_at(old.start) == b'\n'
            {
                (first + 1, first + 1)
            } else {
                (first, first + 1)
            }
        } else if edit.new_len == 0 && new_lines + 1 == old_lines {
            let last = before.byte_to_line(old.end);
            if old.start == before.line_to_byte(first) && old.end == before.line_to_byte(last) {
                (first, last)
            } else if before.byte_at(old.start) == b'\n'
                && old.start < after.len_bytes()
                && after.byte_at(old.start) == b'\n'
            {
                (first + 1, last + 1)
            } else {
                (first, last + 1)
            }
        } else {
            *self = Self::Hidden;
            return;
        };
        let suffix = old_lines - suffix_start;
        // Further edits can shorten the proven runs but cannot recover any
        // rows the previous edit invalidated before we get a new publication.
        *self = match *self {
            Self::Ends {
                published_lines,
                prefix: old_prefix,
                suffix: old_suffix,
            } => Self::Ends {
                published_lines,
                prefix: old_prefix.min(prefix),
                suffix: old_suffix.min(suffix),
            },
            _ => Self::Ends {
                published_lines: old_lines,
                prefix,
                suffix,
            },
        };
    }

    fn published_row(self, row: usize, line_count: usize) -> Option<usize> {
        match self {
            Self::Hidden => None,
            Self::Same => Some(row),
            Self::Ends {
                published_lines,
                prefix,
                suffix,
            } => {
                if row < prefix {
                    Some(row)
                } else {
                    let from_end = line_count - row;
                    (from_end <= suffix).then(|| published_lines - from_end)
                }
            }
        }
    }
}

pub(crate) struct Gutter<'a> {
    hunks: &'a [Hunk],
    rows: GutterRows,
}

impl Default for Gutter<'_> {
    fn default() -> Self {
        Self::new(&[], GutterRows::Hidden)
    }
}

impl<'a> Gutter<'a> {
    pub(super) fn new(hunks: &'a [Hunk], rows: GutterRows) -> Self {
        Self { hunks, rows }
    }

    pub(crate) fn exact(hunks: &'a [Hunk]) -> Self {
        Self::new(hunks, GutterRows::Same)
    }

    pub(crate) fn kind(&self, row: usize, line_count: usize) -> Option<HunkKind> {
        let published_row = self.rows.published_row(row, line_count)?;
        let published_lines = match self.rows {
            GutterRows::Ends {
                published_lines, ..
            } => published_lines,
            _ => line_count,
        };
        let at = self
            .hunks
            .partition_point(|h| h.new.end.max(h.new.start + 1) <= published_row);
        let hunk = self.hunks.get(at)?;
        if hunk.new.start.min(published_lines - 1) > published_row {
            return None;
        }
        let kind = hunk.kind();
        if kind == HunkKind::Deleted && matches!(self.rows, GutterRows::Ends { .. }) {
            // A deletion belongs to a boundary, not just the row below it.
            let stable = if hunk.new.start == published_lines {
                row + 1 == line_count
            } else if published_row == 0 {
                row == 0
            } else {
                row.checked_sub(1)
                    .and_then(|previous| self.rows.published_row(previous, line_count))
                    == Some(published_row - 1)
            };
            if !stable {
                return None;
            }
        }
        Some(kind)
    }
}
