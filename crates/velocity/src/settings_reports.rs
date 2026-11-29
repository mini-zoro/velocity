//! Non-modal settings diagnostics, once per physical file revision and across windows.
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};
use vel_config::resources::SettingsDiagnostic;

#[derive(Debug, Default)]
pub(crate) struct Scope(Arc<()>);
#[derive(Default)]
struct Source {
    writer: Weak<()>,
    notice: Option<Routed<String>>,
    invalid: Option<Routed<SettingsDiagnostic>>,
}
struct Routed<T> {
    revision: u64,
    pending: Option<T>,
    owner: Weak<()>,
}
impl<T> Routed<T> {
    fn offer(
        slot: &mut Option<Self>,
        revision: u64,
        message: T,
        writer: &Weak<()>,
        observer: &Weak<()>,
    ) {
        if let Some(current) = slot.as_mut().filter(|r| r.revision == revision) {
            if current.pending.is_some() && current.owner.strong_count() == 0 {
                current.owner = observer.clone();
            }
        } else {
            *slot = Some(Self {
                revision,
                pending: Some(message),
                owner: if writer.strong_count() > 0 {
                    writer.clone()
                } else {
                    observer.clone()
                },
            });
        }
    }
    fn take(slot: &mut Option<Self>, owner: &Weak<()>) -> Option<T> {
        slot.as_mut()
            .filter(|r| r.owner.ptr_eq(owner))?
            .pending
            .take()
    }
}
static SOURCES: OnceLock<Mutex<BTreeMap<PathBuf, Source>>> = OnceLock::new();

pub(crate) fn source(message: &str) -> Option<PathBuf> {
    let (prefix, _) = message.split_once(".sublime-settings")?;
    let path = PathBuf::from(format!("{prefix}.sublime-settings"));
    path.is_absolute()
        .then(|| path.canonicalize().unwrap_or(path))
}
fn registry() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, Source>> {
    SOURCES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
fn prune_removed() {
    let paths = registry().keys().cloned().collect::<Vec<_>>();
    let removed = paths
        .into_iter()
        .filter(|p| !p.exists())
        .collect::<Vec<_>>();
    // IO stays outside the lock. Keep reported revisions across window closes,
    // but drop deleted sources rather than retaining a file/window history.
    registry().retain(|p, source| {
        !removed.contains(p)
            || source.notice.as_ref().is_some_and(|r| r.pending.is_some())
            || source.invalid.as_ref().is_some_and(|r| r.pending.is_some())
    });
}
fn revision(path: &Path) -> u64 {
    // IO stays outside the shared lock. Include mtime so explicitly saving
    // the same broken bytes counts as a new file revision.
    let mut revision = std::collections::hash_map::DefaultHasher::new();
    std::fs::read(path).ok().hash(&mut revision);
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .hash(&mut revision);
    revision.finish()
}
impl Scope {
    /// Remember the initiating window before publishing a save or queued writer.
    pub fn claim(&self, path: &Path) {
        if path.extension().is_some_and(|e| e == "sublime-settings") {
            let path = path.canonicalize().unwrap_or_else(|_| path.into());
            registry().entry(path).or_default().writer = Arc::downgrade(&self.0);
        }
    }
    pub fn take_invalid(&self, diagnostics: Vec<SettingsDiagnostic>) -> Vec<SettingsDiagnostic> {
        if diagnostics.is_empty() {
            return Vec::new();
        }
        let incoming = diagnostics
            .into_iter()
            .map(|diagnostic| {
                let path = diagnostic
                    .path
                    .canonicalize()
                    .unwrap_or_else(|_| diagnostic.path.clone());
                (revision(&path), path, diagnostic)
            })
            .collect::<Vec<_>>();
        prune_removed();
        let owner = Arc::downgrade(&self.0);
        let mut sources = registry();
        for (revision, path, diagnostic) in incoming {
            let entry = sources.entry(path).or_default();
            Routed::offer(
                &mut entry.invalid,
                revision,
                diagnostic,
                &entry.writer,
                &owner,
            );
        }
        sources
            .values_mut()
            .filter_map(|entry| Routed::take(&mut entry.invalid, &owner))
            .collect()
    }
    fn take(
        &self,
        reports: Vec<String>,
        mut invalid: Option<&mut Vec<SettingsDiagnostic>>,
    ) -> Vec<String> {
        let mut output = Vec::new();
        let settings = reports
            .into_iter()
            .filter_map(|message| {
                let Some(path) = source(&message) else {
                    output.push(message);
                    return None;
                };
                Some((revision(&path), path, message))
            })
            .collect::<Vec<_>>();
        if !settings.is_empty() {
            prune_removed();
        }
        let owner = Arc::downgrade(&self.0);
        let mut sources = registry();
        for (revision, path, message) in settings {
            let entry = sources.entry(path).or_default();
            Routed::offer(&mut entry.notice, revision, message, &entry.writer, &owner);
        }
        for entry in sources.values_mut() {
            output.extend(Routed::take(&mut entry.notice, &owner));
            if let Some(diagnostics) = &mut invalid {
                diagnostics.extend(Routed::take(&mut entry.invalid, &owner));
            }
        }
        output
    }
}
impl crate::workspace::Workspace {
    pub(crate) fn take_resource_reports(&mut self) -> Vec<String> {
        self.take_resource_reports_with_settings(None)
    }
    pub(crate) fn take_resource_reports_with_settings(
        &mut self,
        invalid: Option<&mut Vec<SettingsDiagnostic>>,
    ) -> Vec<String> {
        static PLUGINS: OnceLock<Mutex<BTreeSet<(PathBuf, String)>>> = OnceLock::new();
        let mut reports = std::mem::take(&mut self.resource_reports);
        let root = self.data_path().unwrap_or_else(|| Path::new("")).to_owned();
        reports.retain(|message| {
            let Some((key, details)) = message
                .strip_prefix("Package ")
                .and_then(|s| s.split_once(": "))
            else {
                return true;
            };
            if !details.contains(" Python files not run;") {
                return true;
            }
            PLUGINS
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((root.clone(), key.to_owned()))
        });
        self.settings_reports.take(reports, invalid)
    }
}
