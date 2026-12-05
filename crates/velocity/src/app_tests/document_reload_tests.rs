use super::sidebar_project_tests::{app, app_with_profile, key, prefs, rows, sessions, until};
use super::*;

#[test]
fn background_reload_clean_active_inactive_and_dirty() {
    let files = tempfile::tempdir().unwrap();
    let path = files.path().canonicalize().unwrap().join("watched.txt");
    for (background, active, dirty) in [
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (false, false, true),
        (false, true, true),
    ] {
        std::fs::write(&path, "original").unwrap();
        let mut a = app("", None, sessions());
        let w = &mut a.workspace;
        w.settings
            .set(Layer::User, "reload_file_in_background", json!(background));
        w.open(crate::cli::FileLocation::path_only(path.clone()))
            .unwrap();
        let document = w.active;
        if dirty {
            w.editor_mut()
                .run("insert", &json!({"characters":"draft "}))
                .unwrap();
        }
        if !active {
            w.new_file().unwrap();
        }
        std::fs::write(&path, "new file contents").unwrap();
        w.apply_file_changes(vec![Ok(vec![path.clone()])]);
        let tab = &w.tabs[document];
        if dirty {
            assert_eq!(tab.editor.text, "draft original");
            assert_eq!(tab.external.as_ref().unwrap().text, "new file contents");
        } else if background || active {
            assert_eq!(tab.editor.text, "new file contents");
        } else {
            assert_eq!(tab.editor.text, "original");
            assert!(tab.external.is_none());
            w.poll();
            assert_eq!(w.tabs[document].editor.text, "original");
            // Multiple writes while inactive coalesce, even if the last notification
            // has not arrived by the time the user returns to the file.
            std::fs::write(&path, "latest contents on disk").unwrap();
            w.select(document);
            w.poll();
            assert_eq!(w.editor().text, "latest contents on disk");
        }
    }
}

#[test]
fn background_reload_follows_shared_buffer_across_clones() {
    let files = tempfile::tempdir().unwrap();
    let path = files.path().canonicalize().unwrap().join("shared.txt");
    std::fs::write(&path, "original").unwrap();
    let mut a = app("", None, sessions());
    let w = &mut a.workspace;
    w.settings
        .set(Layer::User, "reload_file_in_background", json!(false));
    w.open(crate::cli::FileLocation::path_only(path.clone()))
        .unwrap();
    let original = w.active;
    w.clone_file().unwrap();
    let clone = w.active;
    // Rendering another visible clone can temporarily put ownership there.
    w.prepare_sheet(original).unwrap();
    assert!(w.tabs[clone].editor.shared_shadow);
    std::fs::write(&path, "first disk change").unwrap();
    w.apply_file_changes(vec![Ok(vec![path.clone()])]);
    w.reconcile_installs();
    for i in [original, clone] {
        assert_eq!(w.tabs[i].editor.text, "first disk change");
    }

    w.select(original);
    w.new_file().unwrap();
    std::fs::write(&path, "second, longer disk change").unwrap();
    w.apply_file_changes(vec![Ok(vec![path])]);
    for i in [original, clone] {
        assert_eq!(w.tabs[i].editor.text, "first disk change");
    }
    w.select(clone);
    w.poll();
    assert_eq!(w.tabs[original].document, w.tabs[clone].document);
    for i in [original, clone] {
        assert_eq!(w.tabs[i].editor.text, "second, longer disk change");
    }
}

#[test]
fn selection_and_shift_anchor_survive_external_inserts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for file in ["n.txt", "z.txt"] {
        std::fs::write(root.join(file), file).unwrap();
    }
    let profile = tempfile::tempdir().unwrap();
    prefs(
        profile.path(),
        &json!({"index_files":false,"animation_enabled":false,"preview_on_click":false}),
    );
    let mut a = app_with_profile("", None, sessions(), Some(profile.path().into()));
    a.run_named(None, "add_folder", &json!({"dir":root}));
    until(&mut a, |a| rows(a).contains(&root.join("n.txt")));
    fn click(a: &mut App, path: &Path, extend: bool) {
        a.scene();
        let pt = a.panels.test_sidebar_point(&a.workspace, path);
        assert!(
            a.panels
                .mouse(&mut a.workspace, pt, true, false, extend, 0..0)
                .unwrap()
        );
    }
    click(&mut a, &root.join("n.txt"), false);
    for file in ["a.txt", "b.txt"] {
        std::fs::write(root.join(file), file).unwrap();
    }
    until(&mut a, |a| rows(a).contains(&root.join("b.txt")));
    key(&mut a, "enter");
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&root.join("n.txt"))
    );
    click(&mut a, &root.join("z.txt"), true);
    assert!(
        a.workspace
            .tabs
            .iter()
            .any(|tab| tab.path.as_ref() == Some(&root.join("z.txt")))
    );
    assert!(
        !a.workspace
            .tabs
            .iter()
            .any(|tab| tab.path.as_ref() == Some(&root.join("b.txt")))
    );
}

#[test]
fn follow_file_keeps_the_caret_at_the_growing_end_and_is_off_by_default() {
    let files = tempfile::tempdir().unwrap();
    let path = files.path().canonicalize().unwrap().join("server.log");
    std::fs::write(&path, "first\nsecond\n").unwrap();
    let mut a = app("", None, sessions());
    a.workspace
        .open(crate::cli::FileLocation::path_only(path.clone()))
        .unwrap();
    let document = a.workspace.active;
    // Off by default: a reload keeps the reader's caret where it was.
    assert!(!a.workspace.editor().follow_file);
    assert!(!a.command_checked("toggle_follow_file", "{}"));
    std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
    a.workspace.apply_file_changes(vec![Ok(vec![path.clone()])]);
    assert_eq!(a.workspace.editor().caret, 0);
    assert!(!a.workspace.tabs[document].follow_reveal);

    // Enabling follow moves to the end right away.
    a.run_named(None, "toggle_follow_file", &json!({}));
    assert!(a.workspace.editor().follow_file);
    assert!(a.command_checked("toggle_follow_file", "{}"));
    assert_eq!(a.workspace.editor().caret, "first\nsecond\nthird\n".len());
    assert!(
        a.scene()
            .layers
            .into_iter()
            .flat_map(|layer| layer.text)
            .any(|run| run.text.contains("Following")),
        "the status bar shows that the view follows the file"
    );

    // Appended lines move the caret to the new end and ask the frame to reveal it.
    let grown = "first\nsecond\nthird\nfourth\nfifth\n";
    std::fs::write(&path, grown).unwrap();
    a.workspace.apply_file_changes(vec![Ok(vec![path.clone()])]);
    assert_eq!(a.workspace.editor().text, grown);
    assert_eq!(a.workspace.editor().caret, grown.len());
    assert!(a.workspace.tabs[document].follow_reveal);

    // Turning it off keeps the caret and stops following later writes.
    a.run_named(None, "toggle_follow_file", &json!({}));
    assert!(!a.workspace.editor().follow_file);
    a.workspace.tabs[document].follow_reveal = false;
    a.workspace
        .editor_mut()
        .run("move_to", &json!({"to": "bof"}))
        .unwrap();
    std::fs::write(&path, format!("{grown}sixth\n")).unwrap();
    a.workspace.apply_file_changes(vec![Ok(vec![path.clone()])]);
    assert_eq!(a.workspace.editor().caret, 0);
    assert!(!a.workspace.tabs[document].follow_reveal);
}
