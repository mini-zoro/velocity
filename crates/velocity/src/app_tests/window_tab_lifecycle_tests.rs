use super::sidebar_project_tests::{app, app_with_profile, key, poll, prefs, sessions, until};
use super::*;

#[test]
fn two_windows_recents_frame_and_close_rule() {
    let shared = sessions();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("recent.txt");
    std::fs::write(&file, "from window A").unwrap();
    let mut a = app("", None, shared.clone());
    let mut b = app("test", None, shared.clone());
    a.open_received_paths(std::slice::from_ref(&file)).unwrap();
    until(&mut a, |a| {
        a.workspace.tabs[a.workspace.active].loading.is_none()
    });
    a.sync_recents();
    b.checkpoint(false).unwrap();
    let file_menu = b.application_menu();
    assert!(
        file_menu
            .iter()
            .find(|m| m.caption == "File")
            .unwrap()
            .children
            .iter()
            .flat_map(|m| &m.children)
            .flat_map(|m| &m.children)
            .any(|m| m.command.as_deref() == Some("open_recent_file")
                && m.caption == file.display().to_string())
    );
    assert_eq!(
        shared.borrow().test_snapshot().recent_files,
        std::slice::from_ref(&file)
    );
    let mut events = Vec::new();
    shared
        .borrow_mut()
        .update_system_recents(true, |url| events.push(url.map(Path::to_owned)));
    shared
        .borrow_mut()
        .update_system_recents(false, |url| events.push(url.map(Path::to_owned)));
    shared
        .borrow_mut()
        .update_system_recents(false, |url| events.push(url.map(Path::to_owned)));
    assert_eq!(events, [Some(file), None]);
    b.window_frame = Some([100., 300., 670., 440.]);
    b.panels.add_folder(&mut b.workspace, root).unwrap();
    b.workspace
        .settings
        .set(Layer::User, "close_windows_when_empty", json!(true));
    b.run_named(None, "close_all", &json!({}));
    assert!(b.workspace.is_empty() && !b.should_close_empty_window());
    b.run_named(None, "close_folder_list", &json!({}));
    assert!(b.should_close_empty_window());
    b.checkpoint(false).unwrap();
    let window = &shared.borrow().test_snapshot().windows[0];
    let restored: vel_session::Window =
        serde_json::from_slice(&serde_json::to_vec(window).unwrap()).unwrap();
    assert_eq!(restored.frame, b.window_frame);
    let invalid: vel_session::Window = serde_json::from_value(json!({"frame":"bad"})).unwrap();
    assert!(invalid.frame.is_none());
}

#[test]
fn open_dialog_and_recent_menu_focus_without_repositioning() {
    let profile = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let first = files.path().canonicalize().unwrap().join("first:2.txt");
    let second = first.with_file_name("second.txt");
    std::fs::write(&first, "alpha\nbeta\n".repeat(200)).unwrap();
    std::fs::write(&second, "second\n").unwrap();
    let mut a = app_with_profile("", None, sessions(), Some(profile.path().into()));
    assert_eq!(a.workspace.tabs.len(), 1);
    assert!(a.workspace.tabs[0].path.is_none());
    assert!(a.workspace.editor().text.is_empty());
    assert!(!a.panels.side_visible);
    assert!(a.panels.overlay.is_none() && a.panels.panel.is_none());

    let invalid = files.path().join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&invalid).unwrap();
    a.open_file_choices = Some(vec![first.clone(), invalid, second.clone()]);
    key(&mut a, "super+o");
    assert!(
        a.session_due.is_some(),
        "valid paths still update the window"
    );
    a.publish_problem_sources();
    assert!(
        matches!(a.sessions.borrow().problems.actions.front(), Some((_, Operation::Open(failures)))
        if failures.len() == 1 && failures[0].reason.contains("regular files"))
    );
    until(&mut a, |a| {
        a.workspace.tabs.len() == 2 && a.workspace.tabs.iter().all(|t| t.loading.is_none())
    });
    let first_index = a
        .workspace
        .tabs
        .iter()
        .position(|t| t.path.as_ref() == Some(&first))
        .unwrap();
    let second_index = a.workspace.active;
    let first_sheet = a.workspace.tabs[first_index].sheet;
    assert_eq!(a.workspace.tabs[second_index].path.as_ref(), Some(&second));
    a.workspace.select(first_index);
    a.sync_active_view();
    a.workspace.take_pending_center();
    a.workspace
        .editor_mut()
        .set_selection(vel_buffer::Selection::from_regions([
            vel_buffer::Region::new(6, 9),
        ]));
    let selection = a.workspace.editor().regions();
    a.view.scroll_y = a.view.line_height * 40.;
    let scroll = a.view.scroll_y;
    let open_recent = a
        .application_menu()
        .into_iter()
        .find(|row| row.id == "file")
        .unwrap()
        .children
        .into_iter()
        .find(|row| row.id == "open_recent")
        .unwrap()
        .children
        .into_iter()
        .flat_map(|row| row.children)
        .find(|row| {
            row.command.as_deref() == Some("open_recent_file")
                && row.caption == first.display().to_string()
        })
        .unwrap();
    let args = serde_json::from_str(&open_recent.args).unwrap();
    for from_menu in [false, true] {
        a.workspace.select(second_index);
        a.sync_active_view();
        if from_menu {
            a.run_named(None, open_recent.command.as_deref().unwrap(), &args);
        } else {
            a.open_file_choices = Some(vec![first.clone()]);
            key(&mut a, "super+o");
        }
        assert_eq!(a.workspace.tabs.len(), 2);
        assert_eq!(a.workspace.tabs[a.workspace.active].sheet, first_sheet);
        assert_eq!(a.workspace.editor().regions(), selection);
        assert_eq!(a.view.scroll_y, scroll);
        assert!(!a.workspace.take_pending_center());
    }
    let location = crate::cli::FileLocation::parse(&format!("{}:1:2", first.display()));
    assert!(
        crate::open_requests::open_locations(&mut a.workspace, &mut a.panels, [location])
            .is_empty()
    );
    assert_eq!(a.workspace.editor().caret, 1);
}

#[test]
fn cli_local_forwarded_and_native_reopen_preserve_position() {
    use crate::instance::{Incoming, Instance, Request, Start};

    let profile = tempfile::tempdir().unwrap();
    let path = profile.path().join("source.txt:42");
    std::fs::write(&path, "alpha\nbeta\n".repeat(200)).unwrap();
    let cli = |suffix| {
        let args = [format!("{}{}", path.display(), suffix)];
        Options::parse(args).unwrap().unwrap()
    };
    let mut a = app("", None, sessions());
    let options = cli("");
    assert!(!options.files[0].has_position(), "literal colon filename");
    assert!(
        crate::open_requests::open_locations(&mut a.workspace, &mut a.panels, options.files)
            .is_empty()
    );
    a.sync_active_view();
    let file = a.workspace.active;
    let sheet = a.workspace.tabs[file].sheet;
    let bare = Request::new(&cli(""), None).unwrap();
    let Start::Primary(primary) = Instance::start_fixture(profile.path(), &bare).unwrap() else {
        panic!("expected fixture primary");
    };
    let forwarded = |request: &Request| {
        assert!(matches!(
            Instance::start_fixture(profile.path(), request).unwrap(),
            Start::Forwarded
        ));
        let mut requests = primary.drain();
        assert_eq!(requests.len(), 1);
        requests.pop().unwrap()
    };
    a.workspace.new_file().unwrap();
    let other = a.workspace.active;
    a.workspace.select(file);
    a.sync_active_view();
    a.workspace.editor_mut().set_caret(4, false);
    a.view.scroll_y = a.view.line_height * 40.;
    let scroll = a.view.scroll_y;
    for incoming in [
        Incoming::local(bare.clone()),
        forwarded(&bare),
        Incoming::local(crate::open_requests::native_request(std::slice::from_ref(&path)).unwrap()),
    ] {
        a.workspace.select(other);
        a.sync_active_view();
        a.accept_request(incoming).unwrap();
        a.changed_state(Instant::now(), false);
        assert_eq!(a.workspace.tabs.len(), 2);
        assert_eq!(a.workspace.tabs[a.workspace.active].sheet, sheet);
        assert_eq!(a.workspace.editor().caret, 4);
        assert_eq!(a.view.scroll_y, scroll);
        assert!(!a.workspace.take_pending_center());
    }
    for (suffix, caret) in [(":1:1", 0), (":2", 6), (":2:2", 7)] {
        let request = Request::new(&cli(suffix), None).unwrap();
        a.accept_request(forwarded(&request)).unwrap();
        assert_eq!(a.workspace.editor().caret, caret);
        assert!(a.workspace.take_pending_center());
    }
}

#[test]
fn cmd_w_keeps_a_named_project_without_folders() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("empty.sublime-project");
    std::fs::write(&project, r#"{"folders":[]}"#).unwrap();
    for (project, should_close) in [(Some(project), false), (None, true)] {
        let mut a = app("", project.clone(), sessions());
        a.workspace
            .settings
            .set(Layer::User, "close_windows_when_empty", json!(true));
        assert!(a.workspace.folders.is_empty());
        assert_eq!(a.workspace.project_path().is_some(), project.is_some());
        assert_eq!(a.workspace.tabs.len(), 1);
        key(&mut a, "super+w");
        assert!(a.workspace.is_empty());
        assert_eq!(a.empty_close_requested, should_close, "{project:?}");
    }
}

#[test]
fn menu_roles_and_line_ending_state() {
    let mut a = app("text", None, sessions());
    let menu = a.application_menu();
    let window = menu.iter().find(|item| item.caption == "Window").unwrap();
    for role in [
        "native_minimize",
        "native_zoom",
        "native_bring_all_to_front",
    ] {
        assert!(
            window
                .children
                .iter()
                .any(|item| item.command.as_deref() == Some(role))
        );
    }
    let endings = menu
        .iter()
        .find(|item| item.caption == "View")
        .unwrap()
        .children
        .iter()
        .find(|item| item.caption == "Line Endings")
        .unwrap();
    for (format, argument) in [
        (vel_fileio::LineEnding::Lf, "unix"),
        (vel_fileio::LineEnding::CrLf, "windows"),
        (vel_fileio::LineEnding::Cr, "cr"),
    ] {
        a.workspace.tabs[0].format.line_ending = format;
        assert_eq!(
            endings
                .children
                .iter()
                .filter(|item| a.command_checked("set_line_ending", &item.args))
                .map(
                    |item| serde_json::from_str::<Value>(&item.args).unwrap()["type"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                )
                .collect::<Vec<_>>(),
            [argument]
        );
    }
}

#[test]
fn tab_transfer_keeps_dirty_selection_and_undo() {
    let shared = sessions();
    let fixtures = tempfile::tempdir().unwrap();
    let make = |tab_size, word_wrap, name, keys: &str, shared| {
        let profile = fixtures.path().join(name);
        let settings = prefs(
            &profile,
            &json!({"index_files":false,"detect_indentation":false,"fixture_profile":name}),
        );
        let user = settings.parent().unwrap();
        std::fs::write(
            user.join("Plain Text.sublime-settings"),
            json!({"fixture_syntax":name}).to_string(),
        )
        .unwrap();
        // Only the documented User keymap names are loaded (key_bindings docs).
        std::fs::write(user.join("Default (OSX).sublime-keymap"), keys).unwrap();
        let project = profile.join("transfer.sublime-project");
        std::fs::write(
            &project,
            json!({"settings":{"tab_size":tab_size,"word_wrap":word_wrap}}).to_string(),
        )
        .unwrap();
        app_with_profile("", Some(project), shared, Some(profile))
    };
    let mut a = make(7, true, "A", "[]", shared.clone());
    let mut b = make(
        3,
        false,
        "B",
        r#"[{"keys":["ctrl+9"],"command":"insert","args":{"characters":"destination"}}]"#,
        shared,
    );
    a.run_named(None, "insert", &json!({"characters":"unsaved"}));
    a.workspace
        .editor_mut()
        .settings
        .set(Layer::View, "fixture_view", json!(42));
    let sheet = a.workspace.tabs[a.workspace.active].sheet;
    let mut rng = 3u32;
    for turn in 0..31 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let (source, dest) = if a.workspace.sheet_index(sheet).is_some() {
            (&mut a, &mut b)
        } else {
            (&mut b, &mut a)
        };
        let at = ((rng >> 24) % 8) as usize;
        source.workspace.editor_mut().set_caret(at, false);
        source.run_named(
            None,
            "move_tab_to_window",
            &json!({"sheet": sheet, "window": dest.session_id}),
        );
        poll(dest);
        assert!(source.workspace.sheet_index(sheet).is_none());
        assert_eq!(dest.workspace.editor().text.to_string(), "unsaved");
        assert_eq!(dest.workspace.editor().caret, at);
        assert!(dest.workspace.tabs[dest.workspace.active].dirty());
        let (size, wrap, profile) = if turn % 2 == 0 {
            (3, false, "B")
        } else {
            (7, true, "A")
        };
        let settings = &dest.workspace.editor().settings;
        assert_eq!(settings.get("tab_size"), Some(&json!(size)));
        assert_eq!(settings.get("word_wrap"), Some(&json!(wrap)));
        assert_eq!(settings.get("fixture_profile"), Some(&json!(profile)));
        assert_eq!(settings.get("fixture_syntax"), Some(&json!(profile)));
        assert_eq!(settings.get("fixture_view"), Some(&json!(42)));
    }
    b.run_named(None, "undo", &json!({}));
    assert!(b.workspace.editor().text.is_empty());
    key(&mut b, "ctrl+9");
    assert_eq!(b.workspace.editor().text.to_string(), "destination");
}

#[test]
fn close_selected_save_and_last_transfer_request_empty_window_close() {
    let dir = tempfile::tempdir().unwrap();
    let project_file = dir.path().join("saved.txt");
    for name in [
        "save_and_close",
        "close_selected_tabs",
        "move_tab_to_window",
    ] {
        let shared = sessions();
        let mut a = app("edited", None, shared.clone());
        let mut b = app("", None, shared);
        a.workspace
            .editor_mut()
            .settings
            .set(Layer::View, "close_windows_when_empty", json!(true));
        a.workspace
            .settings
            .set(Layer::User, "close_windows_when_empty", json!(true));
        a.run_named(
            None,
            name,
            &json!({"file":project_file,"window":b.session_id,"force":true}),
        );
        assert!(
            a.workspace.is_empty() && a.empty_close_requested,
            "{name}: {}",
            a.panels.message
        );
        poll(&mut b);
        if name == "move_tab_to_window" {
            assert_eq!(b.workspace.editor().text.to_string(), "edited");
        }
    }
    let frame: vel_session::Window =
        serde_json::from_value(json!({"frame":[1e308,-5,0.5,1e-9]})).unwrap();
    assert_eq!(frame.frame, Some([1_000_000., -5., 320., 200.]));
    let windows: Vec<vel_session::Window> =
        serde_json::from_str(r#"[{"frame":[1e999,0,500,600]},{"frame":[1,2,500,600]}]"#).unwrap();
    assert!(windows[0].frame.is_none());
    assert_eq!(windows[1].frame, Some([1., 2., 500., 600.]));
}
