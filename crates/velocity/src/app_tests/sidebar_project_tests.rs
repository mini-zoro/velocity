use super::*;
use std::{cell::RefCell, rc::Rc};
use vel_config::keymap::Key;
use vel_text::Text;

type Shared = Rc<RefCell<crate::session::Sessions>>;
pub(super) fn sessions() -> Shared {
    Rc::new(RefCell::new(crate::session::Sessions::new(None)))
}
pub(super) fn app(text: &str, project: Option<PathBuf>, sessions: Shared) -> App {
    app_with_profile(text, project, sessions, None)
}
pub(super) fn app_with_profile(
    text: &str,
    project: Option<PathBuf>,
    sessions: Shared,
    profile: Option<PathBuf>,
) -> App {
    let now = Instant::now();
    let mut workspace = Workspace::new(Text::from(text), profile, project, false).unwrap();
    workspace
        .settings
        .set(Layer::User, "index_files", json!(false));
    let options = Options::default();
    let reporter = Reporter::for_options(&options, now).unwrap();
    App::new(
        options,
        Clock::new(now, std::time::SystemTime::now()),
        reporter,
        workspace,
        Arc::new(AtomicBool::new(false)),
        sessions,
    )
}
pub(super) fn poll(app: &mut App) {
    app.poll_workspace_model();
    app.panels.poll(&mut app.workspace, 0..0);
    app.sync_active_view();
}
#[track_caller]
pub(super) fn until(app: &mut App, predicate: impl Fn(&App) -> bool) {
    // A 25-megapixel image decode runs on a worker beside every other test in the suite;
    // on a loaded CI runner it has taken longer than 12 s (see the project's watchdog
    // guidance of 20-30 s for worker scheduling).
    until_within(app, Duration::from_secs(30), predicate)
}
/// A wait for work that is itself heavy: writing and decoding a 25-megapixel PNG takes
/// seconds on an unloaded machine and several times longer beside the rest of the suite,
/// so the decode's own start is given a wider deadline than ordinary worker scheduling.
#[track_caller]
pub(super) fn until_within(app: &mut App, limit: Duration, predicate: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + limit;
    loop {
        poll(app);
        if predicate(app) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not publish: {:?} ({})",
            app.workspace.tabs[app.workspace.active].path,
            app.panels.message
        );
        std::thread::sleep(Duration::from_millis(7));
    }
}
pub(super) fn key(app: &mut App, chord: &str) {
    assert!(app.dispatch_key_binding(None, &Key::parse(chord).unwrap(), Instant::now(), 0..0));
}
pub(super) fn rows(app: &App) -> Vec<PathBuf> {
    app.panels
        .side_rows
        .iter()
        .map(|r| r.path.clone())
        .collect()
}

pub(super) fn prefs(root: &Path, values: &Value) -> PathBuf {
    let user = root.join("Packages/User");
    std::fs::create_dir_all(&user).unwrap();
    let path = user.join("Preferences.sublime-settings");
    std::fs::write(&path, values.to_string()).unwrap();
    path
}

#[test]
fn sidebar_watch_refresh_and_patterns_sweep() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let settings = prefs(profile.path(), &json!({"index_files":false}));
    std::fs::write(root.join(".gitignore"), "*.png\n").unwrap();
    let mut app = app_with_profile("", None, sessions(), Some(profile.path().into()));
    app.panels
        .add_folder(&mut app.workspace, root.clone())
        .unwrap();
    until(&mut app, |a| rows(a).contains(&root.join(".gitignore")));
    let mut expected = [false; 9];
    let mut rng = 1234u32;
    let mut excludes = false;
    for step in 0..36 {
        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let i = (rng >> 16) as usize % expected.len();
        let path = root.join(format!("item{i}.png"));
        if expected[i] {
            std::fs::remove_file(&path).unwrap();
        } else {
            std::fs::write(&path, b"\0png").unwrap();
        }
        expected[i] = !expected[i];
        if step % 7 == 1 {
            excludes = !excludes;
            let files = if excludes { vec!["**/*.png"] } else { vec![] };
            std::fs::write(
                &settings,
                json!({"index_files":false,"file_exclude_patterns":files}).to_string(),
            )
            .unwrap();
            until(&mut app, |a| {
                a.workspace.settings.get("file_exclude_patterns") == Some(&json!(files))
            });
        }
        if step % 5 == 3 {
            app.run_named(None, "refresh_folder_list", &json!({}));
        }
        until(&mut app, |a| {
            let actual = rows(a);
            (0..expected.len()).all(|i| {
                actual.contains(&root.join(format!("item{i}.png"))) == (expected[i] && !excludes)
            })
        });
    }
}

#[test]
fn recursive_sidebar_keys_and_window_visibility_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("one/two/three")).unwrap();
    std::fs::write(root.join("one/two/three/file"), "text").unwrap();
    std::os::unix::fs::symlink(&root, root.join("one/two/cycle")).unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("private.txt"), "not in this project").unwrap();
    std::os::unix::fs::symlink(other.path(), root.join("one/external")).unwrap();
    let mut a = app("editing", None, sessions());
    a.panels.add_folder(&mut a.workspace, root.clone()).unwrap();
    a.panels.side_focused = true;
    a.panels.side_selected = 0;
    key(&mut a, "alt+right");
    until(&mut a, |a| {
        rows(a).contains(&root.join("one/two/three/file"))
    });
    assert!(!rows(&a).iter().any(|p| p.ends_with("cycle")));
    assert!(rows(&a).contains(&root.join("one/external")));
    assert!(!rows(&a).contains(&root.join("one/external/private.txt")));
    key(&mut a, "alt+left");
    assert_eq!(rows(&a), std::slice::from_ref(&root));
    let (mut window, _) = a.workspace.snapshot().unwrap();
    a.panels.capture_session(&mut window);
    let restored = serde_json::from_slice(&serde_json::to_vec(&window).unwrap()).unwrap();
    let mut b = app("", None, sessions());
    b.restore_ui(&restored);
    assert!(!b.panels.open_files_visible);
    a.run_named(None, "close_folder_list", &json!({}));
    assert!(a.workspace.folders.is_empty());
    assert!(rows(&a).is_empty());
}

#[test]
fn recursive_sidebar_caps_expansion_and_cancels_on_collapse() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for i in 0..5005 {
        std::fs::create_dir(root.join(format!("dir{i:04}"))).unwrap();
    }
    let mut a = app("", None, sessions());
    a.run_named(None, "add_folder", &json!({"dir":root}));
    until(&mut a, |a| a.panels.side_rows.len() == 5006);
    a.panels.side_focused = true;
    key(&mut a, "alt+right");
    key(&mut a, "alt+left");
    poll(&mut a);
    assert_eq!(rows(&a), [root]);
    key(&mut a, "alt+right");
    until(&mut a, |a| a.panels.message.contains("5,000 directories"));
    assert_eq!(a.panels.side_rows.len(), 5006);
}

#[test]
#[ignore = "2,000-directory headless expansion timing"]
fn recursive_sidebar_timing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for i in 0..2000 {
        let folder = root.join(format!("d{i:04}"));
        std::fs::create_dir(&folder).unwrap();
        for j in 0..(3 + usize::from(i < 221)) {
            std::fs::write(folder.join(format!("file{j}.txt")), "fixture").unwrap();
        }
    }
    let mut a = app("", None, sessions());
    a.run_named(None, "add_folder", &json!({"dir":root}));
    until(&mut a, |a| a.panels.side_rows.len() == 2001);
    a.panels.side_focused = true;
    let start = Instant::now();
    key(&mut a, "alt+right");
    let mut worst = Duration::ZERO;
    loop {
        let t = Instant::now();
        poll(&mut a);
        worst = worst.max(t.elapsed());
        if a.panels.side_rows.len() == 8222 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(2));
    }
    eprintln!(
        "recursive side bar: {} rows in {:.3}s, worst poll {:.2}ms",
        a.panels.side_rows.len(),
        start.elapsed().as_secs_f64(),
        worst.as_secs_f64() * 1000.
    );
}

#[test]
fn add_folder_persists_relative_and_reveal_uses_link_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let project = root.join("test.sublime-project");
    let source = root.join("source");
    let external = tempfile::tempdir().unwrap();
    std::fs::create_dir(&source).unwrap();
    std::fs::write(&project, r#"{"folders":[{"path":"source"}],"future":true}"#).unwrap();
    std::fs::write(external.path().join("linked.rs"), "fn test() {}").unwrap();
    let alias = source.join("link");
    std::os::unix::fs::symlink(external.path(), &alias).unwrap();
    let mut a = app("", Some(project.clone()), sessions());
    let destination = root.join("added");
    std::fs::create_dir(&destination).unwrap();
    a.panels.review.native_context = true;
    a.run_named(None, "add_folder", &json!({"dir":destination}));
    until(&mut a, |app| {
        app.workspace.folders.iter().any(|f| f.path == destination)
    });
    let b = app("", Some(project.clone()), sessions());
    assert!(b.workspace.folders.iter().any(|f| f.path == destination));
    let model = vel_session::project::Project::load(&project).unwrap();
    assert_eq!(model.folders[1].path, Path::new("added"));
    assert_eq!(model.extra["future"], true);
    let lexical = alias.join("linked.rs");
    a.open_received_paths(std::slice::from_ref(&lexical))
        .unwrap();
    let original = a.workspace.tabs[a.workspace.active].path.clone().unwrap();
    let count = a.workspace.folders.len();
    a.panels
        .reveal_sidebar_path(&mut a.workspace, original)
        .unwrap();
    until(&mut a, |win| {
        rows(win).get(win.panels.side_selected) == Some(&lexical)
    });
    assert_eq!(a.workspace.folders.len(), count);
}

#[test]
fn status_fields_and_switcher_follow_settings() {
    use crate::panels::StatusItem;

    let mut a = app("status controls", None, sessions());
    a.scene();
    for (setting, item, other) in [
        ("show_syntax", StatusItem::Syntax, StatusItem::Indentation),
        (
            "show_indentation",
            StatusItem::Indentation,
            StatusItem::Syntax,
        ),
    ] {
        assert!(
            a.panels.status_item(item).is_some(),
            "{setting} defaults on"
        );
        a.workspace
            .editor_mut()
            .settings
            .set(Layer::View, setting, json!(false));
        a.scene();
        assert!(a.panels.status_item(item).is_none());
        assert!(a.panels.status_item(other).is_some());
        a.workspace
            .editor_mut()
            .settings
            .set(Layer::View, setting, json!(true));
        a.scene();
    }
    let hit = a.panels.status_switcher_rect(&a.workspace).unwrap();
    let click = |button| MouseEvent {
        button,
        kind: MouseKind::Down,
        position: Point {
            x: hit.x + hit.width / 2.,
            y: hit.y + hit.height / 2.,
        },
        click_count: 1,
        modifiers: Modifiers::default(),
        timestamp: 0.,
    };
    let sidebar = a.panels.side_visible;
    a.handle_mouse_event(None, click(0));
    assert_ne!(a.panels.side_visible, sidebar);
    a.handle_mouse_event(None, click(0));
    assert_eq!(a.panels.side_visible, sidebar);

    a.workspace
        .settings
        .set(Layer::User, "ui_language", json!("zh-Hans"));
    a.workspace.sync_ui_language();
    a.scene();
    a.handle_mouse_event(None, click(1));
    assert_eq!(a.panels.side_visible, sidebar);
    assert_eq!(a.last_status_switcher_menu[0].caption, "控制台");
    let build = a.last_status_switcher_menu[1].clone();
    a.run_named(
        None,
        build.command.as_deref().unwrap(),
        &serde_json::from_str(&build.args).unwrap(),
    );
    assert_eq!(a.panels.panel, Some(crate::panels::Panel::Output));

    a.workspace
        .editor_mut()
        .settings
        .set(Layer::View, "show_sidebar_button", json!(false));
    a.scene();
    assert!(a.panels.status_switcher_rect(&a.workspace).is_none());
    a.last_status_switcher_menu.clear();
    a.handle_mouse_event(None, click(0));
    a.handle_mouse_event(None, click(1));
    assert_eq!(a.panels.side_visible, sidebar);
    assert!(a.last_status_switcher_menu.is_empty());
}

pub(super) fn type_in_panel(a: &mut App, text: &str) {
    assert!(a.panels.text_input(
        &mut a.workspace,
        vel_platform::TextInput::Insert {
            text: text.into(),
            replacement: None
        },
        0..0,
    ));
    a.changed_state(Instant::now(), true);
}

#[test]
fn path_patterns_preserve_required_slashes_and_project_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let fixtures = [
        "a/b/direct.rs",
        "x/gen/xg.rs",
        "src/gen/sg.rs",
        "root.rs",
        "a/middle/b/hidden.rs",
        "x/middle/gen/hidden.rs",
        "src/middle/gen/hidden.rs",
    ];
    for relative in fixtures {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle").unwrap();
    }
    let profile = tempfile::tempdir().unwrap();
    prefs(
        profile.path(),
        &json!({
            "index_files":false,
            "folder_exclude_patterns":["a/*/b", "x/**/gen", "src/**/gen"]
        }),
    );
    let mut a = app_with_profile("", None, sessions(), Some(profile.path().into()));
    a.run_named(None, "add_folder", &json!({"dir":root}));
    until(&mut a, |a| a.workspace.folders.len() == 1);
    a.run_named(None, "find_in_files", &json!({"text":"needle"}));
    key(&mut a, "enter");
    until(&mut a, |a| a.panels.file_complete);
    let mut found: Vec<_> = a
        .panels
        .result_view
        .rows
        .iter()
        .filter_map(|row| match row {
            vel_search::files::Row::Header(path) => Some(path.strip_prefix(&root).unwrap()),
            _ => None,
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        ["a/b/direct.rs", "root.rs", "src/gen/sg.rs", "x/gen/xg.rs"].map(Path::new)
    );

    // A separate project with file exclusions must still find first-level files.
    for pattern in ["//*/", "//**/"] {
        let project = root.join("settings.sublime-project");
        std::fs::write(
            &project,
            json!({"folders":[{
                "path":".","file_exclude_patterns":[pattern],
            }]})
            .to_string(),
        )
        .unwrap();
        let mut a = app_with_profile("", Some(project), sessions(), Some(profile.path().into()));
        key(&mut a, "super+p");
        type_in_panel(&mut a, "root.rs");
        until(&mut a, |a| {
            !a.panels.quick_pending && a.panels.quick.current().is_some()
        });
        key(&mut a, "enter");
        until(&mut a, |a| a.workspace.editor().text == "needle");
        assert_eq!(
            a.workspace.tabs[a.workspace.active].path.as_ref(),
            Some(&root.join("root.rs"))
        );
    }
}

#[test]
fn find_in_files_where_uses_shared_patterns() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for relative in [
        "root.rs",
        "one/a/file.rs",
        "nested/a/file.rs",
        "nested/a/d/e/file.rs",
        "x/gen/gen.rs",
        "x/sub/gen/no.rs",
        "nested/[ab].rs",
        "nested/a.rs",
        "nested/{a,b}.rs",
    ] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle").unwrap();
    }
    let mut a = app("", None, sessions());
    a.run_named(None, "add_folder", &json!({"dir":root}));
    until(&mut a, |a| a.workspace.folders.len() == 1);
    a.run_named(None, "find_in_files", &json!({"text":"needle"}));
    key(&mut a, "tab"); // Replace
    key(&mut a, "tab"); // Where
    type_in_panel(
        &mut a,
        "<project>, a/**/file.rs, gen.rs, [ab].rs, \"{a,b}.rs\", -x/**/gen",
    );
    assert!(a.panels.where_input.value().contains("a/**/file.rs"));
    key(&mut a, "enter");
    until(&mut a, |a| a.panels.file_complete);
    let mut found: Vec<_> = a
        .panels
        .result_view
        .rows
        .iter()
        .filter_map(|row| match row {
            vel_search::files::Row::Header(path) => Some(path.strip_prefix(&root).unwrap()),
            _ => None,
        })
        .collect();
    found.sort_unstable();
    assert_eq!(
        found,
        [
            "nested/[ab].rs",
            "nested/a/d/e/file.rs",
            "nested/{a,b}.rs",
            "x/gen/gen.rs"
        ]
        .map(Path::new)
    );
}

#[test]
fn reveal_outside_project_is_transient_until_explicit_add() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let project = root.join("p.sublime-project");
    let source = "{\n\t\"folders\": [\n\t\t{ \"path\": \"inside\" }, // existing root\n\t],\n\t/* keep this */ \"setting\": 42,\n}\n";
    std::fs::create_dir(root.join("inside")).unwrap();
    std::fs::create_dir(root.join("outside")).unwrap();
    std::fs::write(&project, source).unwrap();
    let file = root.join("outside/document.txt");
    std::fs::write(&file, "outside").unwrap();
    let mut a = app("", Some(project.clone()), sessions());
    a.panels.review.native_context = true;
    a.run_named(None, "open_file", &json!({"file":file}));
    until(&mut a, |a| a.workspace.editor().text == "outside");
    a.run_named(None, "reveal_in_side_bar", &json!({"path":file}));
    until(&mut a, |a| {
        rows(a).get(a.panels.side_selected) == Some(&file)
    });
    assert_eq!(std::fs::read_to_string(&project).unwrap(), source);
    assert_eq!(
        a.workspace.snapshot().unwrap().0.folders,
        [root.join("inside")]
    );
    let alias = root.join("alias");
    std::os::unix::fs::symlink(root.join("outside"), &alias).unwrap();
    a.run_named(None, "add_folder", &json!({"dir":alias}));
    until(&mut a, |a| {
        a.workspace.folders.iter().any(|f| f.path == alias)
    });
    let saved = std::fs::read_to_string(&project).unwrap();
    assert!(saved.contains("\t\t{ \"path\": \"inside\" }, // existing root"));
    assert!(saved.contains("\t/* keep this */ \"setting\": 42,"));
    let fresh = app("", Some(project), sessions());
    assert_eq!(
        fresh
            .workspace
            .folders
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>(),
        [root.join("inside"), alias]
    );
}
