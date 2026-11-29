//! Profile-wide active diagnostics and deferred operation failures.
use crate::ui_text::UiText;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Level {
    #[default]
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Key {
    Settings(PathBuf),
    Reload(PathBuf),
    SessionSave,
    SessionRestore,
    StartupOpen(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Open(PathBuf, usize, usize),
    Reveal(PathBuf),
    Console,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Problem {
    pub level: Level,
    pub text: UiText,
    pub action: Action,
}

#[derive(Debug)]
pub(crate) struct RestoreFailure {
    pub reason: String,
    pub backup: Result<PathBuf, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileFailure {
    pub path: PathBuf,
    pub reason: String,
}

impl FileFailure {
    pub fn new(path: PathBuf, reason: impl Into<String>) -> Self {
        Self {
            path,
            reason: reason.into(),
        }
    }

    pub fn diagnostic(&self) -> String {
        vel_fileio::regular::error(&self.path, &self.reason)
    }
}

#[derive(Debug, Default)]
pub(crate) struct OpenBatch {
    pub failed: Vec<FileFailure>,
    pub waiting: BTreeSet<u64>,
}

impl OpenBatch {
    pub fn note_load(&mut self, workspace: &crate::workspace::Workspace) {
        let tab = &workspace.tabs[workspace.active];
        if !tab.external_load && (tab.loading.is_some() || tab.binary_loading.is_some()) {
            self.waiting.insert(tab.sheet);
        }
    }
}

pub(crate) fn filename(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug)]
pub(crate) enum Operation {
    Open(Vec<FileFailure>),
    Save(FileFailure),
    Delete(Vec<FileFailure>),
}

#[derive(Debug, Default)]
pub(crate) struct Problems {
    pub active: BTreeMap<Key, Problem>,
    pub revision: u64,
    pub actions: VecDeque<(u64, Operation)>,
    pub restore_prompt: Option<RestoreFailure>,
    pub session_prompt: Option<String>,
    pub ending: bool,
    pub conflicts: BTreeSet<u64>,
    session_failed: bool,
    pub(crate) settings: BTreeMap<PathBuf, String>,
    reloads: BTreeMap<PathBuf, BTreeSet<u64>>,
}

impl Problems {
    pub fn record(&mut self, key: Key, problem: Problem) {
        if self.active.get(&key) != Some(&problem) {
            self.active.insert(key, problem);
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn resolve(&mut self, key: &Key) {
        if self.active.remove(key).is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn dismiss_all(&mut self) {
        if !self.active.is_empty() {
            self.active.clear();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn session_failed(&mut self, reason: &str, can_prompt: bool) -> bool {
        let first = !self.session_failed;
        if first && can_prompt && !self.ending {
            self.session_prompt = Some(reason.into());
        }
        self.session_failed = true;
        first
    }

    pub fn session_saved(&mut self) {
        self.session_failed = false;
        self.session_prompt = None;
        self.resolve(&Key::SessionSave);
    }

    pub fn observe_reload(&mut self, path: &Path, window: u64) -> bool {
        self.reloads.entry(path.into()).or_default().insert(window)
    }

    pub fn resolve_reload(&mut self, path: &Path, window: u64) {
        if let Some(windows) = self.reloads.get_mut(path) {
            windows.remove(&window);
            if windows.is_empty() {
                self.reloads.remove(path);
                self.resolve(&Key::Reload(path.into()));
            }
        }
    }
}
