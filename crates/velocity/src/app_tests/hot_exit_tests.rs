use super::package_resources_tests::{app, location, profile};
use super::*;
use std::fs;

#[test]
fn hot_exit_quits_without_loading_twenty_hidden_documents() {
    let root = tempfile::tempdir().unwrap();
    profile(root.path(), "{}");
    let mut launch = app(root.path());
    for i in 0..21 {
        let file = root.path().join(format!("document-{i}.txt"));
        fs::write(&file, i.to_string()).unwrap();
        launch.workspace.open(location(&file)).unwrap();
    }
    let (window, documents) = launch.workspace.snapshot().unwrap();
    drop(launch);
    let mut restored = app(root.path());
    restored
        .workspace
        .restore_window(&window, &documents)
        .unwrap();
    let count = |a: &App| {
        a.workspace
            .tabs
            .iter()
            .filter(|tab| tab.lazy.is_some())
            .count()
    };
    assert_eq!(count(&restored), 20);
    crate::restore_io::block_next();
    let started = Instant::now();
    assert!(restored.prepare_quit(None));
    // Loading a hidden document would meet the blocked reader and wait out the restore
    // budget, so quitting well inside that budget shows nothing was loaded. 100 ms is the
    // timing-run contract.
    let elapsed = started.elapsed();
    assert!(
        elapsed
            < crate::test_timing::budget(
                Duration::from_millis(100),
                crate::restore_io::BUDGET * 3 / 4
            ),
        "{elapsed:?}"
    );
    assert_eq!(count(&restored), 20);
}

#[test]
fn lazy_restore_timeout_keeps_newer_checkpoint_and_launch_backup() {
    let root = tempfile::tempdir().unwrap();
    profile(root.path(), "{}");
    let mut first = app(root.path());
    for name in ["lazy.txt", "visible.txt"] {
        let file = root.path().join(name);
        fs::write(&file, name).unwrap();
        first.workspace.open(location(&file)).unwrap();
    }
    let (window, documents) = first.workspace.snapshot().unwrap();
    let path = root.path().join("Sessions/Session.sublime-session");
    let mut snapshot = vel_session::Session {
        windows: vec![window.clone()],
        documents: documents.clone(),
        ..Default::default()
    };
    vel_session::save(&path, &snapshot).unwrap();
    let launch = fs::read(&path).unwrap();
    drop(first);

    let mut a = app(root.path());
    a.workspace.restore_window(&window, &documents).unwrap();
    let lazy = a
        .workspace
        .tabs
        .iter()
        .position(|t| t.lazy.is_some())
        .unwrap();
    snapshot
        .recent_files
        .push(root.path().join("new-checkpoint"));
    vel_session::save(&path, &snapshot).unwrap();
    let newest = fs::read(&path).unwrap();
    crate::restore_io::block_next();
    let _ = a.workspace.prepare_sheet(lazy);
    assert_eq!(fs::read(&path).unwrap(), newest);
    assert!(
        path.parent()
            .unwrap()
            .read_dir()
            .unwrap()
            .flatten()
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains("restore-failed")
                    && fs::read(entry.path()).is_ok_and(|bytes| bytes == launch)
            })
    );
}

#[test]
fn project_hot_exit_rotates_only_in_the_profile_and_restores_the_previous_text() {
    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    profile(root.path(), "{}");
    let project = external.path().join("test.sublime-project");
    fs::write(&project, "{}").unwrap();
    let mut a = app(root.path());
    a.workspace.open_project(project.clone()).unwrap();
    for text in ["unsaved text", " on the next checkpoint"] {
        a.run_named(None, "insert", &json!({"characters":text}));
        a.checkpoint_reason(false, false).unwrap();
        a.sessions.borrow().flush().unwrap();
    }
    let primary = vel_session::project::workspace_path(&project);
    let mut files: Vec<_> = fs::read_dir(external.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    files.sort();
    assert_eq!(files, ["test.sublime-project", "test.sublime-workspace"]);
    fs::write(&primary, "truncated workspace").unwrap();
    let recovery = vel_session::load_project_workspace(&project, Some(root.path()));
    assert!(
        recovery
            .source
            .as_ref()
            .unwrap()
            .starts_with(root.path().join("Sessions"))
    );
    assert!(!recovery.messages.is_empty());
    let mut reopened = app(root.path());
    reopened.workspace.open_project(project).unwrap();
    reopened.workspace.materialize_input();
    assert_eq!(reopened.workspace.editor().text, "unsaved text");
    assert!(reopened.workspace.tabs[reopened.workspace.active].dirty());
}
