//! Built-in, read-only Git history pages for when no external Git tool is set.
//!
//! The walk runs on its own thread against `vel_git::Repository` (pure gix, no
//! shell `git`, no writes). The result opens as an ordinary untitled tab that is
//! marked saved, so closing it never asks to save.

use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// Listed commits; a longer history notes that it stopped.
pub(crate) const LIMIT: usize = 300;
/// Commits a path-filtered walk may look through before it stops.
pub(crate) const BUDGET: usize = 20_000;

#[derive(Debug)]
pub(crate) struct Job {
    root: PathBuf,
    path: Option<PathBuf>,
    rx: mpsc::Receiver<Result<vel_git::History, String>>,
}

impl Job {
    /// Starts the walk for `path` (a file or folder), or the whole repository.
    pub(crate) fn start(root: PathBuf, path: Option<PathBuf>) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let (walk_root, walk_path) = (root.clone(), path.clone());
        std::thread::Builder::new()
            .name("velocity-git-history".into())
            .spawn(move || {
                let result = vel_git::Repository::discover(&walk_root)
                    .and_then(|repo| repo.history(walk_path.as_deref(), LIMIT, BUDGET))
                    .map_err(|error| error.to_string());
                let _ = tx.send(result);
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { root, path, rx })
    }

    /// The finished walk, once; `None` while it is still running.
    pub(crate) fn try_finish(&self) -> Option<Result<vel_git::History, String>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("the history worker stopped".to_owned()))
            }
        }
    }

    /// What the page is about: the path inside the repository, or the repository folder.
    pub(crate) fn subject(&self) -> String {
        match &self.path {
            Some(path) => relative(&self.root, path),
            None => self.root.file_name().map_or_else(
                || self.root.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
        }
    }
}

fn relative(root: &Path, path: &Path) -> String {
    let shown = path.strip_prefix(root).unwrap_or(path);
    let text = shown.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// Labels the page needs, already in the UI language.
pub(crate) struct Labels {
    pub(crate) title: String,
    pub(crate) empty: String,
    pub(crate) more: String,
    pub(crate) truncated: String,
}

/// One commit per line: short ID, author date, author and subject, in aligned columns.
pub(crate) fn page(history: &vel_git::History, labels: &Labels) -> String {
    let mut out = format!("{}\n\n", labels.title);
    if history.commits.is_empty() {
        out.push_str(&labels.empty);
        out.push('\n');
    }
    let width = history
        .commits
        .iter()
        .map(|commit| commit.author.chars().count())
        .max()
        .unwrap_or(0)
        .min(24);
    for commit in &history.commits {
        let author: String = commit.author.chars().take(width).collect();
        let pad = width - author.chars().count();
        out.push_str(&format!(
            "{}  {}  {author}{}  {}\n",
            commit.short_id(),
            commit.date(),
            " ".repeat(pad),
            commit.summary
        ));
    }
    if history.truncated {
        out.push('\n');
        out.push_str(&labels.truncated);
        out.push('\n');
    } else if history.commits.len() >= LIMIT {
        out.push('\n');
        out.push_str(&labels.more);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(id: &str, author: &str, summary: &str) -> vel_git::CommitSummary {
        vel_git::CommitSummary {
            id: id.into(),
            summary: summary.into(),
            author: author.into(),
            seconds: 1_767_364_200,
            offset: 0,
        }
    }

    fn labels() -> Labels {
        Labels {
            title: "History of a.txt".into(),
            empty: "No commits.".into(),
            more: "More.".into(),
            truncated: "Stopped.".into(),
        }
    }

    #[test]
    fn pages_align_columns_and_explain_where_they_stop() {
        let history = vel_git::History {
            commits: vec![
                commit("aaaaaaa1111", "Li", "Second"),
                commit("bbbbbbb2222", "Ada Lovelace", "First"),
            ],
            truncated: false,
        };
        assert_eq!(
            page(&history, &labels()),
            "History of a.txt\n\n\
             aaaaaaa  2026-01-02  Li            Second\n\
             bbbbbbb  2026-01-02  Ada Lovelace  First\n"
        );
        let empty = vel_git::History::default();
        assert_eq!(page(&empty, &labels()), "History of a.txt\n\nNo commits.\n");
        let stopped = vel_git::History {
            commits: vec![],
            truncated: true,
        };
        assert!(page(&stopped, &labels()).ends_with("\nStopped.\n"));
        let full = vel_git::History {
            commits: (0..LIMIT).map(|_| commit("ccccccc", "A", "x")).collect(),
            truncated: false,
        };
        assert!(page(&full, &labels()).ends_with("\nMore.\n"));
    }

    #[test]
    fn subjects_are_relative_and_use_forward_slashes() {
        assert_eq!(
            relative(Path::new("/r"), Path::new("/r/src/a.rs")),
            "src/a.rs"
        );
        assert_eq!(relative(Path::new("/r"), Path::new("/r")), ".");
    }
}
