//! Two-way sync of `Packages/User` through a folder the user chooses.
//!
//! The folder is read from the raw User preferences at the start of a
//! configuration read, so files imported from it are what the editor loads.
//! Nothing is ever deleted. Each machine keeps its own record of what it last
//! synced (in its profile, not in the shared folder), so machines never take
//! turns overwriting each other. A file that changed on both sides keeps the
//! local contents and preserves the other version beside it as
//! `<name>.conflict-<unix seconds>`. A machine syncing a file for the first time
//! takes the shared version and keeps its own as the conflict copy.
//!
//! `settings_sync_dir` names a path on this machine, so it is ignored when
//! Preferences are compared and kept when they are imported.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SETTING: &str = "settings_sync_dir";
const PREFERENCES: &str = "Preferences.sublime-settings";
/// Per-machine record of the fingerprints this profile last synced.
const STATE: &str = "Settings Sync.json";

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) imported: Vec<String>,
    pub(crate) exported: Vec<String>,
    pub(crate) conflicts: Vec<String>,
    pub(crate) errors: Vec<String>,
}

impl Report {
    pub(crate) fn is_empty(&self) -> bool {
        self.imported.is_empty()
            && self.exported.is_empty()
            && self.conflicts.is_empty()
            && self.errors.is_empty()
    }
}

pub(crate) fn user_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("Packages/User")
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE)
}

/// The sync folder named by the on-disk User preferences, if the setting is set.
pub(crate) fn configured_dir(data_dir: &Path) -> Option<PathBuf> {
    let source = std::fs::read_to_string(user_dir(data_dir).join(PREFERENCES)).ok()?;
    // Most profiles never set it; skip parsing them at every launch.
    if !source.contains(SETTING) {
        return None;
    }
    let document = vel_config::json::Document::parse(&source).ok()?;
    let value = document.value.get(SETTING)?.as_str()?.trim();
    (!value.is_empty()).then(|| expand(value))
}

fn expand(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

/// Runs before a configuration read; a failure stays in the startup log.
pub(crate) fn sync_at_startup(data_dir: &Path) {
    let Some(remote) = configured_dir(data_dir) else {
        return;
    };
    if let Err(error) = sync(&user_dir(data_dir), &remote, &state_path(data_dir)) {
        eprintln!("settings sync: {error}");
    }
}

/// Syncs the User folder with the folder named by the live setting value.
pub(crate) fn sync_to(data_dir: &Path, value: &str) -> Result<Report, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("settings_sync_dir is empty".to_owned());
    }
    sync(&user_dir(data_dir), &expand(value), &state_path(data_dir))
}

/// Syncs `local_root` with `remote/Packages/User`, recording this machine's
/// view of the result in `state`.
pub(crate) fn sync(local_root: &Path, remote: &Path, state: &Path) -> Result<Report, String> {
    // An unmounted drive or a cloud folder that has not synced yet must not be
    // recreated as an empty local folder.
    if !remote.is_dir() {
        return Err(format!("{}: folder not found", remote.display()));
    }
    let remote_user = remote.join("Packages/User");
    std::fs::create_dir_all(local_root)
        .map_err(|error| format!("{}: {error}", local_root.display()))?;
    std::fs::create_dir_all(&remote_user)
        .map_err(|error| format!("{}: {error}", remote_user.display()))?;
    let folder = remote.to_string_lossy().into_owned();
    let mut last = read_state(state, &folder);
    let names: BTreeSet<String> = files(local_root)
        .into_iter()
        .chain(files(&remote_user))
        .collect();
    let mut report = Report::default();
    for name in names {
        let local_path = local_root.join(&name);
        let remote_path = remote_user.join(&name);
        let (local, other) = match (read_file(&local_path), read_file(&remote_path)) {
            (Ok(local), Ok(other)) => (local, other),
            (Err(error), _) | (_, Err(error)) => {
                report.errors.push(format!("{name}: {error}"));
                continue;
            }
        };
        let outcome = match (local, other) {
            (Some(local), Some(other)) => {
                let (l, o) = (fingerprint(&name, &local), fingerprint(&name, &other));
                let seen = last.get(&name).map(String::as_str);
                if l == o {
                    Ok((None, l))
                } else if seen == Some(l.as_str()) {
                    // Only the shared copy changed.
                    import(&name, &local_path, &local, &other).map(|()| (Some(Side::In), o))
                } else if seen == Some(o.as_str()) {
                    // Only this machine's copy changed.
                    write_file(&remote_path, &local).map(|()| (Some(Side::Out), l))
                } else if seen.is_none() {
                    // First sync of this file here: join the shared settings and
                    // keep what this machine had beside them.
                    let keep = if blank(&name, &local) {
                        Ok(())
                    } else {
                        write_file(&local_root.join(conflict_name(&name)), &local)
                    };
                    keep.and_then(|()| import(&name, &local_path, &local, &other))
                        .map(|()| (Some(Side::Conflict), o))
                } else {
                    // Both changed since the last sync: this machine's edit wins,
                    // and the shared version is kept beside it.
                    write_file(&local_root.join(conflict_name(&name)), &other)
                        .and_then(|()| write_file(&remote_path, &local))
                        .map(|()| (Some(Side::Conflict), l))
                }
            }
            (Some(local), None) => write_file(&remote_path, &local)
                .map(|()| (Some(Side::Out), fingerprint(&name, &local))),
            (None, Some(other)) => write_file(&local_path, &other)
                .map(|()| (Some(Side::In), fingerprint(&name, &other))),
            (None, None) => continue,
        };
        match outcome {
            Ok((side, print)) => {
                match side {
                    Some(Side::In) => report.imported.push(name.clone()),
                    Some(Side::Out) => report.exported.push(name.clone()),
                    Some(Side::Conflict) => report.conflicts.push(name.clone()),
                    None => {}
                }
                last.insert(name, print);
            }
            Err(error) => report.errors.push(format!("{name}: {error}")),
        }
    }
    write_state(state, &folder, &last)?;
    Ok(report)
}

enum Side {
    In,
    Out,
    Conflict,
}

/// Writes the shared copy here; Preferences keep this machine's sync folder.
fn import(name: &str, path: &Path, local: &[u8], other: &[u8]) -> Result<(), String> {
    if name != PREFERENCES {
        return write_file(path, other);
    }
    let kept = std::str::from_utf8(local)
        .ok()
        .and_then(|text| vel_config::json::Document::parse(text).ok())
        .and_then(|doc| doc.value.get(SETTING).cloned());
    let merged = std::str::from_utf8(other)
        .ok()
        .and_then(|text| crate::workbench::update_preference(text, SETTING, kept.as_ref()).ok());
    match merged {
        Some(text) => write_file(path, text.as_bytes()),
        None => write_file(path, other),
    }
}

/// What is compared: the bytes, except that Preferences ignore the sync folder.
fn fingerprint(name: &str, bytes: &[u8]) -> String {
    if name == PREFERENCES
        && let Some(text) = std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| crate::workbench::update_preference(text, SETTING, None).ok())
    {
        return hash(text.as_bytes());
    }
    hash(bytes)
}

/// Preferences that hold nothing but this machine's sync folder.
fn blank(name: &str, bytes: &[u8]) -> bool {
    name == PREFERENCES
        && std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| crate::workbench::update_preference(text, SETTING, None).ok())
            .and_then(|text| vel_config::json::Document::parse(&text).ok())
            .is_some_and(|doc| doc.value.as_object().is_some_and(serde_json::Map::is_empty))
}

/// Relative paths of the syncable files under `root`.
fn files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && let Some(name) = path
                    .strip_prefix(root)
                    .ok()
                    .and_then(|relative| relative.to_str())
                    .map(|relative| relative.replace('\\', "/"))
                && syncable(&name)
            {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}

/// Editor artifacts and OS junk stay on the machine that wrote them.
fn syncable(name: &str) -> bool {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    !leaf.contains(".conflict-")
        && !matches!(leaf, ".DS_Store" | "Thumbs.db" | "desktop.ini")
        && !leaf.ends_with(".tmp")
}

fn conflict_name(name: &str) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!("{name}.conflict-{stamp}")
}

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn read_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    vel_session::atomic_write(path, |file| {
        file.write_all(bytes).map_err(|error| error.to_string())
    })
}

fn read_state(path: &Path, folder: &str) -> BTreeMap<String, String> {
    let Ok(source) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&source) else {
        return BTreeMap::new();
    };
    // A different folder starts over: this machine has not synced with it yet.
    if value.get("folder").and_then(serde_json::Value::as_str) != Some(folder) {
        return BTreeMap::new();
    }
    value
        .get("files")
        .and_then(serde_json::Value::as_object)
        .map(|files| {
            files
                .iter()
                .filter_map(|(name, hash)| Some((name.clone(), hash.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn write_state(path: &Path, folder: &str, files: &BTreeMap<String, String>) -> Result<(), String> {
    let files: serde_json::Map<_, _> = files
        .iter()
        .map(|(name, hash)| (name.clone(), serde_json::Value::String(hash.clone())))
        .collect();
    let value = serde_json::json!({ "version": 1, "folder": folder, "files": files });
    let text = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    write_file(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One machine: its profile (User folder and sync record).
    struct Machine(tempfile::TempDir);
    impl Machine {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        fn user(&self) -> PathBuf {
            user_dir(self.0.path())
        }
        fn sync(&self, folder: &Path) -> Report {
            sync(&self.user(), folder, &state_path(self.0.path())).unwrap()
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn conflict_copies(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.contains(".conflict-"))
            .collect()
    }

    #[test]
    fn first_sync_exports_local_files_and_keeps_its_record_out_of_the_folder() {
        let home = Machine::new();
        let cloud = tempfile::tempdir().unwrap();
        write(&home.user().join(PREFERENCES), "{\"font_size\":13}");
        write(
            &home.user().join("snips/Note.sublime-snippet"),
            "<snippet/>",
        );
        let report = home.sync(cloud.path());
        assert_eq!(report.exported.len(), 2);
        assert!(report.imported.is_empty() && report.conflicts.is_empty());
        let mirror = cloud.path().join("Packages/User");
        assert_eq!(read(&mirror.join(PREFERENCES)), "{\"font_size\":13}");
        assert_eq!(
            read(&mirror.join("snips/Note.sublime-snippet")),
            "<snippet/>"
        );
        // The record is per machine and lives in the profile.
        assert!(home.0.path().join(STATE).is_file());
        assert_eq!(std::fs::read_dir(cloud.path()).unwrap().count(), 1);
        let again = home.sync(cloud.path());
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn remote_changes_are_imported_and_local_changes_are_exported() {
        let home = Machine::new();
        let cloud = tempfile::tempdir().unwrap();
        let prefs = home.user().join(PREFERENCES);
        write(&prefs, "{\"font_size\":13}");
        home.sync(cloud.path());
        let mirror = cloud.path().join("Packages/User").join(PREFERENCES);
        write(&mirror, "{\"font_size\":16}");
        let report = home.sync(cloud.path());
        assert_eq!(report.imported, [PREFERENCES]);
        assert_eq!(read(&prefs), "{\"font_size\":16}");
        write(&prefs, "{\"font_size\":18}");
        let report = home.sync(cloud.path());
        assert_eq!(report.exported, [PREFERENCES]);
        assert_eq!(read(&mirror), "{\"font_size\":18}");
    }

    #[test]
    fn two_machines_converge_instead_of_overwriting_each_other() {
        let cloud = tempfile::tempdir().unwrap();
        let (a, b) = (Machine::new(), Machine::new());
        write(&a.user().join("Default.sublime-keymap"), "[\"a\"]");
        a.sync(cloud.path());
        // B joins with its own keymap: it takes the shared one and keeps its own aside.
        write(&b.user().join("Default.sublime-keymap"), "[\"b\"]");
        let report = b.sync(cloud.path());
        assert_eq!(report.conflicts, ["Default.sublime-keymap"]);
        assert_eq!(read(&b.user().join("Default.sublime-keymap")), "[\"a\"]");
        let kept = conflict_copies(&b.user());
        assert_eq!(read(&b.user().join(&kept[0])), "[\"b\"]");
        // Neither machine changes anything when they sync again.
        assert!(a.sync(cloud.path()).is_empty());
        assert!(b.sync(cloud.path()).is_empty());
        // B edits; A receives it; then both are quiet.
        write(&b.user().join("Default.sublime-keymap"), "[\"b2\"]");
        assert_eq!(b.sync(cloud.path()).exported, ["Default.sublime-keymap"]);
        assert_eq!(a.sync(cloud.path()).imported, ["Default.sublime-keymap"]);
        assert_eq!(read(&a.user().join("Default.sublime-keymap")), "[\"b2\"]");
        assert!(a.sync(cloud.path()).is_empty());
        assert!(b.sync(cloud.path()).is_empty());
    }

    #[test]
    fn each_machine_keeps_its_own_sync_folder_path() {
        let cloud = tempfile::tempdir().unwrap();
        let (mac, pc) = (Machine::new(), Machine::new());
        write(
            &mac.user().join(PREFERENCES),
            "{\"settings_sync_dir\": \"/Users/me/Dropbox/vel\", \"font_size\": 14}",
        );
        mac.sync(cloud.path());
        // The PC only chose its folder; it joins without a conflict copy.
        write(
            &pc.user().join(PREFERENCES),
            "{\"settings_sync_dir\": \"D:\\\\Dropbox\\\\vel\"}",
        );
        let report = pc.sync(cloud.path());
        assert!(conflict_copies(&pc.user()).is_empty(), "{report:?}");
        let pc_prefs = vel_config::json::Document::parse(&read(&pc.user().join(PREFERENCES)))
            .unwrap()
            .value;
        assert_eq!(pc_prefs["font_size"], 14);
        assert_eq!(pc_prefs[SETTING], "D:\\Dropbox\\vel");
        // A difference in the path alone is not a change on either side.
        assert!(mac.sync(cloud.path()).is_empty());
        assert!(pc.sync(cloud.path()).is_empty());
        let mac_prefs = vel_config::json::Document::parse(&read(&mac.user().join(PREFERENCES)))
            .unwrap()
            .value;
        assert_eq!(mac_prefs[SETTING], "/Users/me/Dropbox/vel");
    }

    #[test]
    fn a_file_changed_on_both_sides_keeps_a_conflict_copy_and_loses_nothing() {
        let home = Machine::new();
        let cloud = tempfile::tempdir().unwrap();
        let prefs = home.user().join(PREFERENCES);
        write(&prefs, "{\"font_size\":13}");
        home.sync(cloud.path());
        write(&prefs, "{\"font_size\":14}");
        let mirror = cloud.path().join("Packages/User").join(PREFERENCES);
        write(&mirror, "{\"font_size\":15}");
        let report = home.sync(cloud.path());
        assert_eq!(report.conflicts, [PREFERENCES]);
        assert_eq!(read(&prefs), "{\"font_size\":14}");
        let kept = conflict_copies(&home.user());
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(read(&home.user().join(&kept[0])), "{\"font_size\":15}");
        // This machine's edit won the folder; conflict copies are never shared.
        assert_eq!(read(&mirror), "{\"font_size\":14}");
        assert!(conflict_copies(&cloud.path().join("Packages/User")).is_empty());
        assert!(home.sync(cloud.path()).is_empty());
    }

    #[test]
    fn files_missing_on_one_side_are_restored_without_deleting_anything() {
        let home = Machine::new();
        let cloud = tempfile::tempdir().unwrap();
        let prefs = home.user().join(PREFERENCES);
        write(&prefs, "{}");
        home.sync(cloud.path());
        std::fs::remove_file(&prefs).unwrap();
        assert_eq!(home.sync(cloud.path()).imported, [PREFERENCES]);
        assert_eq!(read(&prefs), "{}");
        write(&cloud.path().join("Packages/User/Key.sublime-keymap"), "[]");
        assert_eq!(home.sync(cloud.path()).imported, ["Key.sublime-keymap"]);
        assert_eq!(read(&home.user().join("Key.sublime-keymap")), "[]");
    }

    #[test]
    fn a_new_folder_starts_a_new_record() {
        let home = Machine::new();
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write(&home.user().join("Default.sublime-keymap"), "[1]");
        home.sync(first.path());
        // Another folder already holds a different keymap: treat it as joining.
        write(
            &second.path().join("Packages/User/Default.sublime-keymap"),
            "[2]",
        );
        let report = home.sync(second.path());
        assert_eq!(report.conflicts, ["Default.sublime-keymap"]);
        assert_eq!(read(&home.user().join("Default.sublime-keymap")), "[2]");
    }

    #[test]
    fn a_missing_folder_is_reported_and_not_created() {
        let home = Machine::new();
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("Unmounted Drive");
        write(&home.user().join(PREFERENCES), "{}");
        let error = sync(&home.user(), &missing, &state_path(home.0.path())).unwrap_err();
        assert!(error.contains("folder not found"), "{error}");
        assert!(!missing.exists());
    }

    #[test]
    fn junk_is_never_copied() {
        let home = Machine::new();
        let cloud = tempfile::tempdir().unwrap();
        write(&home.user().join(".DS_Store"), "junk");
        write(&home.user().join("Thumbs.db"), "junk");
        write(&home.user().join("draft.sublime-settings.tmp"), "temporary");
        let report = home.sync(cloud.path());
        assert!(report.is_empty(), "{report:?}");
        let mirror = cloud.path().join("Packages/User");
        assert!(std::fs::read_dir(&mirror).unwrap().next().is_none());
    }
}
