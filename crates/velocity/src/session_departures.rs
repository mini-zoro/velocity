//! Detached Hot Exit windows are immutable, individually durable records.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
use vel_fileio::atomic::{Durability, Stage};
use vel_session::{Recovery, Session};

#[derive(Debug)]
pub(super) struct Journal {
    directory: Option<PathBuf>,
    next: u64,
    loaded: u64,
    adopted: u64,
    committed_on_load: u64,
}

impl Journal {
    pub(super) fn recover(data: Option<&Path>, recovery: &mut Recovery) -> Self {
        let adopted = recovery.session.adopted_departure;
        let mut journal = Self {
            directory: data.map(|p| p.join("Sessions/Detached")),
            next: adopted.saturating_add(1),
            loaded: adopted,
            adopted,
            committed_on_load: adopted,
        };
        let Some(dir) = &journal.directory else {
            return journal;
        };
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    recovery
                        .messages
                        .push(format!("{}: {error}", dir.display()));
                }
                return journal;
            }
        };
        // Only paths/counters for records not replayed this time. The session
        // format still bounds the number of windows and documents it can open.
        let mut records = BTreeMap::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    recovery
                        .messages
                        .push(format!("{}: {error}", dir.display()));
                    return journal;
                }
            };
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "session")
                && let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<u64>().ok())
            {
                journal.next = journal.next.max(id.saturating_add(1));
                records.insert(id, path);
            }
        }
        if adopted > 0 {
            // Keep records needed by the fallback generation too. If it is
            // unreadable, leave the files alone.
            let previous = dir.with_file_name("Session.sublime-session.1");
            if let Ok(file) = fs::File::open(previous)
                && let Ok(header) =
                    serde_json::from_reader::<_, Header>(std::io::BufReader::new(file))
            {
                for (_, path) in records.range(..=adopted.min(header.adopted_departure)) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let session = &mut recovery.session;
        let mut next_id = session
            .documents
            .iter()
            .map(|d| d.id)
            .chain(
                session
                    .windows
                    .iter()
                    .flat_map(|w| w.sheets.iter().map(|s| s.id)),
            )
            .max()
            .unwrap_or_default();
        for (id, path) in records.into_iter().filter(|(id, _)| *id > adopted) {
            if session.windows.len() == 128 || session.documents.len() == 10_000 {
                recovery.messages.push("More detached Hot Exit drafts remain on disk; reopen after freeing session space.".into());
                break;
            }
            let mut record = vel_session::load(&path);
            let readable = record.source.is_some();
            recovery.messages.append(&mut record.messages);
            let mut repairs = Vec::new();
            if !append(session, record.session, &mut next_id, &mut repairs) {
                recovery.messages.push("More detached Hot Exit drafts remain on disk; reopen after freeing session space.".into());
                break;
            }
            // A damaged record still restores the drafts it holds. Name the file
            // and every dropped reference so a report from a user is actionable.
            if !repairs.is_empty() {
                recovery.messages.push(format!(
                    "Detached draft {} was repaired while restoring: {}",
                    path.display(),
                    repairs.join("; ")
                ));
            }
            if !readable {
                // Do not advance the committed cursor over a record that could
                // not be read, and preserve any text recovered from it.
                recovery.messages.push(format!(
                    "Detached draft {} could not be read in full; only the recoverable part was restored.",
                    path.display()
                ));
                break;
            }
            journal.loaded = id;
        }
        journal
    }

    pub(super) fn stage(&mut self, session: Session) -> Result<(u64, PathBuf), String> {
        let dir = self
            .directory
            .as_ref()
            .ok_or("No storage for detached Hot Exit drafts")?;
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or("Detached Hot Exit generation exhausted")?;
        let path = dir.join(format!("{id}.session"));
        // No replacement is expected; a new record never shares another
        // record's file or in-memory snapshot.
        session.validate()?;
        let error = |e| vel_fileio::regular::error(&path, e);
        if !dir.is_dir() {
            fs::create_dir_all(dir).map_err(error)?;
            #[cfg(unix)]
            fs::File::open(vel_fileio::atomic::parent(dir))
                .and_then(|parent| parent.sync_all())
                .map_err(error)?;
        }
        let mut stage = Stage::new(dir, ".velocity-detached-", None).map_err(error)?;
        {
            let mut output = BufWriter::new(stage.file());
            serde_json::to_writer(&mut output, &session)
                .map_err(|e| vel_fileio::regular::error(&path, e))?;
            output.flush().map_err(error)?;
        }
        stage.sync(Durability::Barrier).map_err(error)?;
        if let Some(warning) = stage.publish(&path, true).map_err(error)?.warning {
            return Err(warning);
        }
        Ok((id, path))
    }

    pub(super) fn adopt(&mut self) {
        self.adopted = self.loaded;
    }

    /// Marks a record staged during this process as consumed, so a later cold
    /// launch does not append the same window again.
    pub(super) fn adopt_through(&mut self, id: u64) {
        self.adopted = self.adopted.max(id);
    }

    pub(super) fn adopted(&self) -> u64 {
        self.adopted
    }

    pub(super) fn committed_on_load(&self) -> u64 {
        self.committed_on_load
    }
}

#[derive(serde::Deserialize)]
struct Header {
    #[serde(default)]
    adopted_departure: u64,
}

/// Merges one detached record into the recovered session, renumbering identities
/// so they cannot collide with what is already restored.
///
/// Returns `false` when the merge would exceed the session bounds. A record with
/// dangling references is repaired rather than rejected: the drafts it still
/// holds are kept and `repairs` names every dropped reference, so a record
/// written by an older or interrupted run can never make startup fail.
fn append(
    into: &mut Session,
    mut record: Session,
    next: &mut u64,
    repairs: &mut Vec<String>,
) -> bool {
    if into.windows.len() + record.windows.len() > 128
        || into.documents.len() + record.documents.len() > 10_000
    {
        return false;
    }
    let mut new_id = || {
        *next += 1;
        *next
    };
    let docs: BTreeMap<_, _> = record
        .documents
        .iter_mut()
        .map(|doc| {
            let old = doc.id;
            doc.id = new_id();
            (old, doc.id)
        })
        .collect();
    for (window_at, window) in record.windows.iter_mut().enumerate() {
        let mut sheets = BTreeMap::new();
        let mut lost = Vec::new();
        let mut kept = Vec::with_capacity(window.sheets.len());
        for mut sheet in std::mem::take(&mut window.sheets) {
            let old = sheet.id;
            let Some(document) = docs.get(&sheet.document).copied() else {
                lost.push(old);
                continue;
            };
            sheet.id = new_id();
            sheet.document = document;
            sheets.insert(old, sheet.id);
            kept.push(sheet);
        }
        window.sheets = kept;
        if !lost.is_empty() {
            repairs.push(format!(
                "window {}: dropped {} tab(s) whose document was missing (sheet {})",
                window_at + 1,
                lost.len(),
                id_list(&lost)
            ));
        }
        for (group_at, group) in window.workbench.groups.iter_mut().enumerate() {
            let mut stale = Vec::new();
            group.sheets.retain_mut(|id| remap(id, &sheets, &mut stale));
            group.mru.retain_mut(|id| remap(id, &sheets, &mut stale));
            group.selected = group
                .selected
                .iter()
                .filter_map(|id| remap_copy(*id, &sheets, &mut stale))
                .collect();
            group.focused = group
                .focused
                .and_then(|id| remap_copy(id, &sheets, &mut stale));
            group.anchor = group
                .anchor
                .and_then(|id| remap_copy(id, &sheets, &mut stale));
            if !stale.is_empty() {
                repairs.push(format!(
                    "window {}, group {}: dropped {} reference(s) to tabs that were not open (sheet {})",
                    window_at + 1,
                    group_at + 1,
                    stale.len(),
                    id_list(&stale)
                ));
            }
        }
        // Focus and selection must stay consistent with the sheets that remain,
        // or the next load of the session would reject the whole window.
        let ids: BTreeSet<u64> = sheets.values().copied().collect();
        if window.workbench.normalize(&ids) {
            repairs.push(format!("window {}: layout normalized", window_at + 1));
        }
    }
    into.windows.extend(record.windows);
    into.documents.extend(record.documents);
    true
}

/// Renames a group reference in place, recording ids the window no longer has.
fn remap(id: &mut u64, sheets: &BTreeMap<u64, u64>, stale: &mut Vec<u64>) -> bool {
    match sheets.get(id) {
        Some(new) => {
            *id = *new;
            true
        }
        None => {
            stale.push(*id);
            false
        }
    }
}

fn remap_copy(id: u64, sheets: &BTreeMap<u64, u64>, stale: &mut Vec<u64>) -> Option<u64> {
    match sheets.get(&id) {
        Some(new) => Some(*new),
        None => {
            stale.push(id);
            None
        }
    }
}

/// Up to five ids, with a count for the rest, so one damaged record cannot
/// produce an unbounded diagnostic.
fn id_list(ids: &[u64]) -> String {
    let mut list: Vec<String> = ids.iter().take(5).map(u64::to_string).collect();
    if ids.len() > 5 {
        list.push(format!("+{} more", ids.len() - 5));
    }
    list.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vel_session::{Document, Sheet, Window};

    fn document(id: u64) -> Document {
        Document {
            id,
            path: None,
            disk: None,
            disk_content: None,
            saved_in_effective_encoding: false,
            effective_encoding: None,
            encoding: "UTF-8".into(),
            encoding_chosen: false,
            preferred_encoding: None,
            encoding_display_name: None,
            bom: false,
            line_ending: "LF".into(),
            dirty: true,
            history: None,
        }
    }

    fn sheet(id: u64, document: u64) -> Sheet {
        Sheet {
            settings: None,
            html: None,
            id,
            document,
            view: Default::default(),
            syntax: None,
            transient: false,
            name: None,
            untitled_name: None,
        }
    }

    /// A window showing one focused tab, as a detached record writes it.
    fn window(sheet: Sheet, mru: Vec<u64>) -> Window {
        let mut window = Window::default();
        let group = &mut window.workbench.groups[0];
        group.sheets = vec![sheet.id];
        group.selected = [sheet.id].into();
        group.focused = Some(sheet.id);
        group.anchor = Some(sheet.id);
        group.mru = mru;
        window.sheets = vec![sheet];
        window
    }

    fn record() -> Session {
        let mut record = Session::default();
        record.documents.push(document(8));
        record
    }

    #[test]
    fn a_recent_tab_that_is_no_longer_open_is_dropped_and_named() {
        let mut record = record();
        record.windows.push(window(sheet(6, 8), vec![9, 6]));
        let mut into = Session::default();
        let mut repairs = Vec::new();
        assert!(append(&mut into, record, &mut 0, &mut repairs));
        assert_eq!(into.windows[0].workbench.groups[0].mru.len(), 1);
        assert_eq!(repairs.len(), 1, "{repairs:?}");
        assert!(repairs[0].contains("(sheet 9)"), "{repairs:?}");
        into.validate()
            .expect("a repaired record is a valid session");
    }

    #[test]
    fn a_tab_whose_document_is_missing_is_dropped_and_named() {
        let mut record = record();
        let mut window = window(sheet(6, 8), vec![6]);
        window.sheets.push(sheet(7, 99));
        record.windows.push(window);
        let mut into = Session::default();
        let mut repairs = Vec::new();
        assert!(append(&mut into, record, &mut 0, &mut repairs));
        assert_eq!(into.windows[0].sheets.len(), 1);
        assert!(
            repairs.iter().any(|repair| repair.contains("(sheet 7)")),
            "{repairs:?}"
        );
        into.validate()
            .expect("a repaired record is a valid session");
    }

    #[test]
    fn a_consistent_record_restores_without_a_repair_message() {
        let mut record = record();
        record.windows.push(window(sheet(6, 8), vec![6]));
        let mut into = Session::default();
        let mut repairs = Vec::new();
        assert!(append(&mut into, record, &mut 0, &mut repairs));
        assert!(repairs.is_empty(), "{repairs:?}");
        into.validate()
            .expect("an untouched record is a valid session");
    }

    #[test]
    fn a_damaged_detached_record_does_not_stop_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let detached = directory.path().join("Sessions/Detached");
        fs::create_dir_all(&detached).unwrap();
        let mut record = record();
        record.windows.push(window(sheet(6, 8), vec![9, 6]));
        let path = detached.join("31.session");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let mut recovery = vel_session::Recovery::default();
        let journal = Journal::recover(Some(directory.path()), &mut recovery);
        assert_eq!(recovery.session.windows.len(), 1, "{:?}", recovery.messages);
        assert_eq!(recovery.session.documents.len(), 1);
        assert!(
            recovery
                .messages
                .iter()
                .any(|message| { message.contains("31.session") && message.contains("(sheet 9)") }),
            "{:?}",
            recovery.messages
        );
        assert_eq!(journal.loaded, 31, "a repaired record is still consumed");
    }
}
