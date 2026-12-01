use super::package_resources_tests::{app, key, location, profile};
use super::*;
use std::fs;

#[cfg(unix)]
#[test]
fn save_dispatch_default_and_adaptive_mode_keep_the_inode_and_finish_clean() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let files = root.path().join("files");
    fs::create_dir(&files).unwrap();
    let file = files.join("test.txt");
    for atomic in [false, true] {
        profile(
            root.path(),
            if atomic {
                r#"{"atomic_save":true}"#
            } else {
                "{}"
            },
        );
        fs::write(&file, "original").unwrap();
        let inode = file.metadata().unwrap().ino();
        let mut a = app(root.path());
        a.workspace.open(location(&file)).unwrap();
        assert_eq!(a.workspace.editor().settings.editor().atomic_save, atomic);
        if atomic {
            fs::set_permissions(&files, fs::Permissions::from_mode(0o555)).unwrap();
        }
        a.run_named(None, "insert", &json!({"characters":"new "}));
        assert!(key(&mut a, "super+s"));
        fs::set_permissions(&files, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(file.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(&file).unwrap(), "new original");
        assert!(
            !a.workspace.tabs[a.workspace.active].dirty(),
            "{}",
            a.panels.message
        );

        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        a.run_named(None, "insert", &json!({"characters":"unsaved "}));
        assert!(key(&mut a, "super+s"));
        assert!(a.workspace.tabs[a.workspace.active].dirty());
        let detail = &a
            .data_loss_dialogs
            .last()
            .expect("failed save dialog")
            .detail;
        assert!(detail.contains("Permission denied"), "{detail}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "new original");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn save_shortcut_recovers_its_interrupted_revision_before_disk_conflict_check() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let root = tempfile::tempdir().unwrap();
    profile(root.path(), "{}");
    let target = root.path().join("doc.txt");
    let old = "old revision text";
    let pending = "pending revision";
    fs::write(&target, old).unwrap();
    let mut a = app(root.path());
    a.open_received_paths(std::slice::from_ref(&target))
        .unwrap();
    a.run_named(None, "insert", &json!({"characters":"live "}));

    // Write the exact on-disk fixture left by an interrupted forward journal,
    // after the app loaded the original bytes and before the retry.
    let recovery = root.path().join("Recovery");
    fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
    let stage = root.path().join(".velocity-save-PartialFixture");
    fs::write(&stage, pending).unwrap();
    let absolute = |path: &Path| {
        path.canonicalize()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()
    };
    let entry = |path: &Path| {
        let meta = path.metadata().unwrap();
        json!({"device":meta.dev(), "inode":meta.ino()})
    };
    let metadata = target.metadata().unwrap();
    let record = recovery.join(format!(
        "{:016x}-{:016x}.save-journal",
        metadata.dev(),
        metadata.ino()
    ));
    fs::write(&record, serde_json::to_vec(&json!({
        "version":2, "target":absolute(&target), "target_entry":entry(&target),
        "stage":absolute(&stage), "stage_entry":entry(&stage), "stage_len":pending.len(),
        "content":vel_fileio::content_identity(&stage).unwrap().unwrap(),
        "mode":metadata.mode() & 0o7777, "original_len":old.len(), "original":{"Inline":old.as_bytes()}
    })).unwrap()).unwrap();
    fs::write(&target, format!("{}{}", &pending[..5], &old[5..])).unwrap();

    assert!(key(&mut a, "super+s"));
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "live old revision text"
    );
    assert!(
        !a.workspace.tabs[a.workspace.active].dirty(),
        "{}",
        a.panels.message
    );
    assert!(!record.exists() && !stage.exists());
    assert!(
        a.workspace
            .resource_reports
            .iter()
            .any(|m| m.contains("Recovered interrupted save"))
            || a.panels.message.contains("Recovered interrupted save")
    );
}

#[test]
fn first_save_and_save_as_publish_complete_new_files() {
    let root = tempfile::tempdir().unwrap();
    profile(root.path(), "{}");
    let mut a = app(root.path());
    a.run_named(None, "insert", &json!({"characters":"new file"}));
    let first = root.path().join("first.txt");
    a.run_named(None, "save", &json!({"file":first}));
    assert_eq!(fs::read_to_string(&first).unwrap(), "new file");
    a.run_named(None, "insert", &json!({"characters":" as"}));
    let second = root.path().join("second.txt");
    a.run_named(None, "save_as", &json!({"file":second}));
    assert_eq!(fs::read_to_string(first).unwrap(), "new file");
    assert_eq!(fs::read_to_string(second).unwrap(), "new file as");
    assert!(!a.workspace.tabs[a.workspace.active].dirty());
}
