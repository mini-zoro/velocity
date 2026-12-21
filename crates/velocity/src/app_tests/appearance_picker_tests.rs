//! Appearance picker preview, resource errors and preference commits.
use super::editor_input_tests::{app, input, key, named, set};
use super::navigation_history_tests::drive_until;
use super::*;
use crate::panels::Overlay;

fn profile() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("Packages/Fixture");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::create_dir_all(dir.path().join("Packages/User")).unwrap();
    std::fs::write(dir.path().join("Packages/User/Preferences.sublime-settings"),
        "{ // keep this comment\n  \"font_size\": 13,\n  \"color_scheme\": \"auto\",\n  \"theme\": \"auto\",\n}\n").unwrap();
    std::fs::write(package.join("Amber.sublime-color-scheme"),
        r##"{"name":"Amber", "globals":{"background":"#242000","foreground":"#ffeeaa"},"rules":[]}"##).unwrap();
    std::fs::write(package.join("Broken.sublime-color-scheme"), "{ invalid").unwrap();
    std::fs::write(
        package.join("Secret.hidden-color-scheme"),
        r##"{"globals":{"background":"#112233","foreground":"#ffffff"}}"##,
    )
    .unwrap();
    std::fs::write(
        package.join("Invisible.sublime-color-scheme"),
        r##"{"hidden":true,"globals":{"background":"#112233","foreground":"#ffffff"}}"##,
    )
    .unwrap();
    std::fs::write(package.join("Legacy.tmTheme"),
        r##"<?xml version="1.0"?><plist version="1.0"><dict><key>name</key><string>Legacy</string><key>settings</key><array><dict><key>settings</key><dict><key>background</key><string>#112233</string><key>foreground</key><string>#ffffff</string></dict></dict></array></dict></plist>"##).unwrap();
    std::fs::write(package.join("Amber.sublime-theme"),
        r##"{"rules":[{"class":"sidebar_container","layer0.tint":"#242000","layer0.opacity":1}] }"##).unwrap();
    dir
}

fn scheme(a: &App) -> Arc<vel_color_scheme::ColorScheme> {
    a.workspace
        .editor()
        .language
        .borrow()
        .as_ref()
        .unwrap()
        .scheme
        .clone()
}

fn choose(a: &mut App, caption: &str, setting: &str) {
    let target = a
        .panels
        .quick
        .items
        .iter()
        .position(|item| item.caption == caption && item.annotation == setting)
        .unwrap_or_else(|| panic!("missing {caption}/{setting}: {:?}", a.panels.quick.items));
    while a.panels.quick.selected != target {
        key(a, "down");
    }
}

#[test]
fn appearance_preview_commit_cancel_and_broken_scheme() {
    let dir = profile();
    let path = dir
        .path()
        .join("Packages/User/Preferences.sublime-settings");
    let original_file = std::fs::read(&path).unwrap();
    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
    let original_scheme = scheme(&a);
    let assets = a.workspace.assets.clone();
    let revision = a.workspace.resource_revision;
    let view = a.workspace.editor().settings.layer(Layer::View).clone();
    named(&mut a, "select_color_scheme", json!({}));
    assert_eq!(a.panels.overlay, Some(Overlay::Appearance));
    assert_eq!(a.panels.quick.current(), Some(0));
    assert!(Arc::ptr_eq(&scheme(&a), &original_scheme));
    assert!(a.panels.quick.items.iter().any(|r| r.caption == "Legacy"));
    assert!(
        !a.panels
            .quick
            .items
            .iter()
            .any(|r| r.caption.contains("Secret") || r.caption.contains("Invisible"))
    );
    choose(&mut a, "Amber", "color_scheme");
    let amber = scheme(&a);
    assert!(!Arc::ptr_eq(&amber, &original_scheme));
    choose(&mut a, "Velocity Light", "color_scheme");
    choose(&mut a, "Amber", "color_scheme");
    assert!(
        Arc::ptr_eq(&amber, &scheme(&a)),
        "compiled scheme reused by resource path"
    );
    input(&mut a, "Broken");
    assert!(Arc::ptr_eq(&amber, &scheme(&a)));
    assert!(a.panels.message.contains("Broken") || a.panels.message.contains("invalid"));
    key(&mut a, "enter");
    assert_eq!(a.panels.overlay, Some(Overlay::Appearance));
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
    key(&mut a, "escape");
    assert!(Arc::ptr_eq(&scheme(&a), &original_scheme));
    assert_eq!(a.workspace.editor().settings.layer(Layer::View), &view);
    assert_eq!(std::fs::read(&path).unwrap(), original_file);
    assert!(Arc::ptr_eq(&assets, &a.workspace.assets));
    assert_eq!(a.workspace.resource_revision, revision);

    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    key(&mut a, "enter");
    assert!(a.panels.overlay.is_none());
    a.workspace.wait_resources();
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 1);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("keep this comment"));
    assert_eq!(
        vel_config::json::Document::parse(&saved).unwrap().value["color_scheme"],
        "Amber.sublime-color-scheme"
    );
}

#[test]
fn auto_variants_restore_exactly_and_commit_once() {
    for (command, root, target, key_name) in [
        (
            "select_color_scheme",
            "color_scheme",
            "Dark: Amber (applies in Dark mode)",
            "dark_color_scheme",
        ),
        (
            "select_color_scheme",
            "color_scheme",
            "Light: Amber (applies in Light mode)",
            "light_color_scheme",
        ),
        (
            "select_theme",
            "theme",
            "Dark: Amber (applies in Dark mode)",
            "dark_theme",
        ),
        (
            "select_theme",
            "theme",
            "Light: Amber (applies in Light mode)",
            "light_theme",
        ),
    ] {
        let dir = profile();
        let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
        let mut other = app("unrelated", "Rust", Some(dir.path()));
        other
            .workspace
            .editor_mut()
            .settings
            .set(Layer::View, root, json!("auto"));
        let other_view = other.workspace.editor().settings.layer(Layer::View).clone();
        let before = a.workspace.editor().settings.effective();
        named(&mut a, command, json!({}));
        choose(&mut a, target, key_name);
        key(&mut a, "escape");
        assert_eq!(a.workspace.editor().settings.effective(), before);
        assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
        assert_eq!(
            other.workspace.editor().settings.layer(Layer::View),
            &other_view
        );
        named(&mut a, command, json!({}));
        choose(&mut a, target, key_name);
        key(&mut a, "enter");
        a.workspace.wait_resources();
        assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 1);
        let saved = std::fs::read_to_string(
            dir.path()
                .join("Packages/User/Preferences.sublime-settings"),
        )
        .unwrap();
        let saved = vel_config::json::Document::parse(&saved).unwrap().value;
        assert_eq!(saved[root], "auto");
        assert!(saved[key_name].as_str().unwrap().starts_with("Amber."));
        assert_eq!(
            other.workspace.editor().settings.layer(Layer::View),
            &other_view
        );
    }
}

#[test]
fn appearance_dismissal_and_window_view_overrides() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    set(
        &mut a,
        "color_scheme",
        json!("Velocity Light.sublime-color-scheme"),
    );
    let before = a.workspace.editor().settings.layer(Layer::View).clone();
    for replacement in ["show_overlay", "show_panel", "select_theme"] {
        named(&mut a, "select_color_scheme", json!({}));
        choose(&mut a, "Amber", "color_scheme");
        named(&mut a, replacement, json!({}));
        assert_eq!(a.workspace.editor().settings.layer(Layer::View), &before);
        key(&mut a, "escape");
    }
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    // Clicking outside the quick panel closes through the same native/headless mouse route.
    a.handle_mouse_event(
        None,
        MouseEvent {
            button: 0,
            kind: MouseKind::Down,
            position: Point { x: 1., y: 1. },
            click_count: 1,
            modifiers: Modifiers(0),
            timestamp: 0.,
        },
    );
    assert!(a.panels.overlay.is_none());
    assert_eq!(a.workspace.editor().settings.layer(Layer::View), &before);
}

#[test]
fn picker_filters_input_preselects_fixed_and_survives_appearance_change() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    a.workspace.set_appearance(false).unwrap();
    let light = scheme(&a);
    named(&mut a, "select_color_scheme", json!({}));
    input(&mut a, "Amber");
    assert!(
        a.panels
            .quick
            .items
            .iter()
            .all(|r| r.caption.contains("Amber"))
    );
    key(&mut a, "escape");
    assert!(Arc::ptr_eq(&light, &scheme(&a)));
    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    a.workspace.set_appearance(true).unwrap();
    key(&mut a, "escape");
    assert_eq!(
        a.workspace.editor().settings.string("color_scheme", ""),
        "auto"
    );
    assert!(
        !Arc::ptr_eq(&light, &scheme(&a)),
        "auto follows new system appearance after cancel"
    );
    set(
        &mut a,
        "color_scheme",
        json!("Velocity Light.sublime-color-scheme"),
    );
    named(&mut a, "select_color_scheme", json!({}));
    let current = &a.panels.quick.items[a.panels.quick.selected];
    assert_eq!(current.caption, "Velocity Light");
    choose(&mut a, "Amber", "color_scheme");
    key(&mut a, "enter");
    a.workspace.wait_resources();
    assert_eq!(
        a.workspace.editor().settings.string("color_scheme", ""),
        "Velocity Light.sublime-color-scheme",
        "a genuine View override survives commit"
    );
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 1);
}

#[test]
fn broken_theme_is_nonmodal_and_cannot_commit() {
    let dir = profile();
    std::fs::write(
        dir.path().join("Packages/Fixture/Broken.sublime-theme"),
        "{ invalid",
    )
    .unwrap();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    a.workspace.messages.clear();
    let original = a.workspace.editor().settings.effective();
    let bytes = std::fs::read(
        dir.path()
            .join("Packages/User/Preferences.sublime-settings"),
    )
    .unwrap();
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Broken", "theme");
    assert!(a.panels.message.contains("Broken"));
    assert!(a.workspace.messages.is_empty());
    let before = a.workspace.editor().settings.effective();
    key(&mut a, "enter");
    assert_eq!(a.panels.overlay, Some(Overlay::Appearance));
    assert_eq!(a.workspace.editor().settings.effective(), before);
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
    assert_eq!(
        std::fs::read(
            dir.path()
                .join("Packages/User/Preferences.sublime-settings")
        )
        .unwrap(),
        bytes
    );
    key(&mut a, "escape");
    assert_eq!(a.workspace.editor().settings.effective(), original);
    assert!(a.workspace.messages.is_empty());
}

#[test]
fn commit_preserves_view_and_syntax_overrides() {
    let dir = profile();
    std::fs::write(
        dir.path().join("Packages/User/Rust.sublime-settings"),
        r#"{"color_scheme":"Velocity Light.sublime-color-scheme"}"#,
    )
    .unwrap();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    let overrides = a.workspace.editor().settings.layer(Layer::View).clone();
    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    assert_eq!(
        a.workspace.editor().settings.string("color_scheme", ""),
        "Velocity Light.sublime-color-scheme"
    );
    let preview = scheme(&a);
    key(&mut a, "enter");
    drive_until(&mut a, |a| {
        a.workspace.appearance_writes.load(Ordering::Relaxed) == 1
            && a.panels.message.contains("overrides")
    });
    assert!(a.panels.message.contains("overrides"));
    assert_eq!(
        scheme(&a).globals.color("background"),
        preview.globals.color("background")
    );
    assert_eq!(
        a.workspace.editor().settings.string("color_scheme", ""),
        "Velocity Light.sublime-color-scheme"
    );
    assert_eq!(a.workspace.editor().settings.layer(Layer::View), &overrides);
}

#[test]
fn variants_preview_the_committed_system_mode() {
    for dark in [false, true] {
        let dir = profile();
        let mut a = app("fixture", "Rust", Some(dir.path()));
        a.workspace.set_appearance(dark).unwrap();
        for (caption, key_name, active) in [
            (
                "Dark: Amber (applies in Dark mode)",
                "dark_color_scheme",
                dark,
            ),
            (
                "Light: Amber (applies in Light mode)",
                "light_color_scheme",
                !dark,
            ),
        ] {
            let before = scheme(&a);
            named(&mut a, "select_color_scheme", json!({}));
            choose(&mut a, caption, key_name);
            assert_eq!(!Arc::ptr_eq(&scheme(&a), &before), active);
            let preview = scheme(&a);
            key(&mut a, "enter");
            a.workspace.wait_resources();
            assert_eq!(
                scheme(&a).globals.color("background"),
                preview.globals.color("background")
            );
            assert_eq!(
                a.workspace.editor().settings.string("color_scheme", ""),
                "auto"
            );
            named(&mut a, "select_color_scheme", json!({}));
            choose(
                &mut a,
                "Automatic (follow system appearance)",
                "color_scheme",
            );
            key(&mut a, "escape");
        }
    }
}

#[test]
fn malformed_preferences_roll_back_once() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    let original = a.workspace.editor().settings.effective();
    let original_scheme = scheme(&a);
    let path = dir
        .path()
        .join("Packages/User/Preferences.sublime-settings");
    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    std::fs::write(&path, "{ broken user json").unwrap();
    a.workspace.messages.clear();
    key(&mut a, "enter");
    drive_until(&mut a, |a| {
        a.panels.message.starts_with("could not save Preferences:")
    });
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{ broken user json"
    );
    assert_eq!(a.workspace.editor().settings.effective(), original);
    assert!(Arc::ptr_eq(&scheme(&a), &original_scheme));
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
    assert!(
        a.workspace.messages.is_empty(),
        "{:?}",
        a.workspace.messages
    );
    assert!(
        a.workspace.appearance_notice.is_none(),
        "one status delivery"
    );
}

#[test]
fn scheme_rows_deduplicate_user_overrides() {
    let dir = profile();
    std::fs::write(
        dir.path().join("Packages/User/Amber.sublime-color-scheme"),
        r##"{"globals":{"background":"#332200"}}"##,
    )
    .unwrap();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    named(&mut a, "select_color_scheme", json!({}));
    for caption in [
        "Amber",
        "Dark: Amber (applies in Dark mode)",
        "Light: Amber (applies in Light mode)",
    ] {
        assert_eq!(
            a.panels
                .quick
                .items
                .iter()
                .filter(|r| r.caption == caption)
                .count(),
            1
        );
    }
    choose(&mut a, "Amber", "color_scheme");
    assert_eq!(scheme(&a).globals.color("background").unwrap().r, 0x33);
}

#[test]
fn picker_dismisses_on_tab_commands_and_window_focus_loss() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    named(&mut a, "new_file", json!({}));
    for action in [
        "ctrl+tab",
        "next_view",
        "select_by_index",
        "focus_loss",
        "activation",
    ] {
        let source = a.workspace.active;
        let before_scheme = scheme(&a);
        let before: Vec<_> = a
            .workspace
            .tabs
            .iter()
            .map(|t| t.editor.settings.effective())
            .collect();
        named(&mut a, "select_color_scheme", json!({}));
        choose(&mut a, "Amber", "color_scheme");
        match action {
            "ctrl+tab" | "next_view" | "select_by_index" => {
                if action == "ctrl+tab" {
                    key(&mut a, "ctrl+tab");
                } else {
                    named(&mut a, action, json!({"index":1 - source}));
                }
                // Native window commands are unavailable headlessly. Exercise the
                // same actual sheet selection after checking command dismissal.
                a.workspace.select(1 - source);
                assert_ne!(a.workspace.active, source);
            }
            "activation" => {
                a.workspace.select(1 - source);
                let viewport = a.viewport();
                a.panels.poll(&mut a.workspace, viewport);
            }
            _ => a.set_window_focused(false),
        }
        assert!(a.panels.overlay.is_none(), "{action}");
        for (tab, settings) in a.workspace.tabs.iter().zip(before) {
            assert_eq!(tab.editor.settings.effective(), settings);
        }
        a.set_window_focused(true);
        a.workspace.select(source);
        assert!(
            Arc::ptr_eq(&scheme(&a), &before_scheme),
            "hidden preview must refresh when activated"
        );
    }
}

#[test]
fn preview_touches_only_visible_views_and_activation_is_lazy() {
    let dir = profile();
    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
    for _ in 0..30 {
        named(&mut a, "new_file", json!({}));
    }
    let active = a.workspace.active;
    let versions: Vec<_> = a
        .workspace
        .tabs
        .iter()
        .map(|t| t.editor.settings.revision())
        .collect();
    let schemes: Vec<_> = a
        .workspace
        .tabs
        .iter()
        .map(|t| {
            t.editor
                .language
                .borrow()
                .as_ref()
                .map(|l| l.scheme.clone())
        })
        .collect();
    let mut timings = Vec::new();
    named(&mut a, "select_color_scheme", json!({}));
    choose(&mut a, "Amber", "color_scheme");
    for _ in 0..10 {
        let begin = Instant::now();
        key(&mut a, "down");
        timings.push(begin.elapsed());
        key(&mut a, "up");
    }
    for (index, tab) in a
        .workspace
        .tabs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != active)
    {
        assert_eq!(tab.editor.settings.revision(), versions[index]);
        if let Some(before) = &schemes[index] {
            assert!(Arc::ptr_eq(
                before,
                &tab.editor.language.borrow().as_ref().unwrap().scheme
            ));
        }
    }
    timings.sort();
    eprintln!(
        "31-tab visible preview median {:.3}ms max {:.3}ms",
        timings[5].as_secs_f64() * 1000.,
        timings[9].as_secs_f64() * 1000.
    );
    choose(&mut a, "Amber", "color_scheme");
    key(&mut a, "enter");
    drive_until(&mut a, |a| {
        a.workspace.settings.string("color_scheme", "") == "Amber.sublime-color-scheme"
    });
    // Activate before a resource reload: the background adapter refreshes on demand.
    a.workspace.select(0);
    a.workspace.editor_mut().sync();
    assert_eq!(
        a.workspace.editor().settings.string("color_scheme", ""),
        "Amber.sublime-color-scheme"
    );
}

#[test]
fn appearance_commit_persists_exact_pairs_after_inflight_reload() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker = crate::release::enqueue(move || {
        release_rx
            .recv_timeout(Duration::from_secs(20))
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .unwrap();
    named(&mut a, "select_color_scheme", json!({}));
    choose(
        &mut a,
        "Dark: Amber (applies in Dark mode)",
        "dark_color_scheme",
    );
    key(&mut a, "enter");
    let revision = a.workspace.resource_revision;
    a.workspace.request_resource_reload();
    drive_until(&mut a, |a| a.workspace.resource_revision != revision);
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
    // The reload finished before the queued write: the committed value must survive it.
    assert_eq!(
        a.workspace.editor().settings.get("dark_color_scheme"),
        Some(&json!("Amber.sublime-color-scheme"))
    );
    release_tx.send(()).unwrap();
    blocker
        .recv_timeout(crate::test_timing::HANG_GUARD)
        .unwrap()
        .unwrap();
    a.workspace.wait_resources();
    let saved = vel_config::json::Document::parse(
        &std::fs::read_to_string(
            dir.path()
                .join("Packages/User/Preferences.sublime-settings"),
        )
        .unwrap(),
    )
    .unwrap()
    .value;
    assert_eq!(saved["color_scheme"], "auto");
    assert_eq!(saved["dark_color_scheme"], "Amber.sublime-color-scheme");
    assert_eq!(
        a.workspace.editor().settings.get("dark_color_scheme"),
        saved.get("dark_color_scheme")
    );
    assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 1);
    let path = dir
        .path()
        .join("Packages/User/Preferences.sublime-settings");
    let source = std::fs::read_to_string(&path).unwrap();
    let edited = vel_config::json::Document::parse(&source)
        .unwrap()
        .set(
            "dark_color_scheme",
            &json!("Velocity Light.sublime-color-scheme"),
        )
        .unwrap();
    std::fs::write(&path, edited).unwrap();
    a.workspace.request_resource_reload();
    a.workspace.wait_resources();
    assert_eq!(
        a.workspace
            .editor()
            .settings
            .string("dark_color_scheme", ""),
        "Velocity Light.sublime-color-scheme"
    );
}

// Hold the serial writer so the test observes Enter before any file write can finish.
// Drop releases it even after an assertion failure, avoiding stalls in other tests.
struct BlockedWrite(Option<std::sync::mpsc::Sender<()>>);

impl BlockedWrite {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        crate::release::enqueue(move || {
            rx.recv_timeout(Duration::from_secs(30))
                .map_err(|e| e.to_string())
        })
        .unwrap();
        Self(Some(tx))
    }
}

impl Drop for BlockedWrite {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[cfg(unix)]
#[test]
fn failed_appearance_write_revokes_reload_override_before_error_frame() {
    use std::os::unix::fs::PermissionsExt;
    struct WritableAgain(std::path::PathBuf, std::fs::Permissions);
    impl Drop for WritableAgain {
        fn drop(&mut self) {
            std::fs::set_permissions(&self.0, self.1.clone()).unwrap();
        }
    }
    for root in ["color_scheme", "theme", "dark_color_scheme"] {
        let dir = profile();
        let mut a = app("fixture", "Rust", Some(dir.path()));
        let user = dir.path().join("Packages/User");
        let file = user.join("Preferences.sublime-settings");
        // A real zoom writes a separate key before the barrier, but its tracker
        // completion is still pending when the appearance commit is registered.
        named(&mut a, "increase_font_size", json!({}));
        let font_size = a.workspace.editor().settings.get("font_size").cloned();
        let blocked = BlockedWrite::new();
        let original = a.workspace.editor().settings.get(root).cloned();
        let original_root = a.workspace.editor().settings.get("color_scheme").cloned();
        let background = scheme(&a).globals.color("background");
        named(
            &mut a,
            if root == "theme" {
                "select_theme"
            } else {
                "select_color_scheme"
            },
            json!({}),
        );
        choose(
            &mut a,
            if root.starts_with("dark_") {
                "Dark: Amber (applies in Dark mode)"
            } else {
                "Amber"
            },
            root,
        );
        key(&mut a, "enter");
        // Let the real zoom finish before denying atomic writes. A second barrier
        // on the queue is unnecessary: reading the file observes that first write.
        let until = Instant::now() + crate::test_timing::HANG_GUARD;
        while !std::fs::read_to_string(&file)
            .unwrap()
            .contains("font_size")
            || vel_config::json::Document::parse(&std::fs::read_to_string(&file).unwrap())
                .unwrap()
                .value
                .get("font_size")
                != font_size.as_ref()
        {
            assert!(Instant::now() < until);
            std::thread::park_timeout(Duration::from_millis(1));
        }
        let _writable = WritableAgain(
            user.clone(),
            std::fs::metadata(&user).unwrap().permissions(),
        );
        std::fs::set_permissions(&user, std::fs::Permissions::from_mode(0o555)).unwrap();
        // The zoom or the scheme choice may have started a load that is still on the
        // worker. Its completion bumps the revision on the next poll, but it is not a
        // load started while the writer is blocked, which is what this checks.
        let settled = Instant::now() + crate::test_timing::HANG_GUARD;
        while a.workspace.resource_load_in_flight() {
            assert!(
                Instant::now() < settled,
                "an earlier resource load never finished"
            );
            a.workspace.poll();
            std::thread::park_timeout(Duration::from_millis(1));
        }
        let revision = a.workspace.resource_revision;
        a.workspace.request_resource_reload();
        a.workspace.poll();
        assert_eq!(
            a.workspace.resource_revision, revision,
            "resource load starts while the writer is blocked"
        );
        drop(blocked);
        let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
        let mut errors = 0;
        loop {
            a.workspace.poll();
            if a.workspace
                .appearance_notice
                .as_ref()
                .is_some_and(|s| s.starts_with("could not save Preferences:"))
            {
                errors += 1;
            }
            let viewport = a.viewport();
            a.panels.poll(&mut a.workspace, viewport);
            if errors > 0 {
                assert_eq!(
                    a.workspace.editor().settings.get(root),
                    original.as_ref(),
                    "failed {root} must not reappear in the error frame"
                );
                assert_eq!(
                    a.workspace.editor().settings.get("color_scheme"),
                    original_root.as_ref()
                );
                assert_eq!(scheme(&a).globals.color("background"), background);
                assert_eq!(
                    a.workspace.editor().settings.get("font_size"),
                    font_size.as_ref(),
                    "zoom override survives revocation"
                );
            }
            assert!(
                a.workspace.messages.is_empty(),
                "{:?}",
                a.workspace.messages
            );
            if errors > 0 && !a.workspace.resources_busy() {
                break;
            }
            assert!(Instant::now() < deadline, "{}", a.panels.message);
            std::thread::park_timeout(Duration::from_millis(1));
        }
        assert_eq!(errors, 1);
        assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
        assert!(a.workspace.resource_revision != revision);
    }
}

#[test]
fn commit_keeps_preview_visible_until_write_completes() {
    for root in ["color_scheme", "theme"] {
        let dir = profile();
        let mut a = app("fixture", "Rust", Some(dir.path()));
        let blocked = BlockedWrite::new();
        named(&mut a, &format!("select_{root}"), json!({}));
        choose(&mut a, "Amber", root);
        let preview = scheme(&a);
        let selected = a.workspace.editor().settings.get(root).cloned().unwrap();
        key(&mut a, "enter");
        assert_eq!(a.panels.overlay, None);
        assert_eq!(a.workspace.editor().settings.get(root), Some(&selected));
        assert_eq!(
            a.workspace.settings.layer(Layer::User).get(root),
            Some(&selected)
        );
        assert!(
            Arc::ptr_eq(&preview, &scheme(&a)),
            "Enter must not restore the old colors"
        );
        for _ in 0..10 {
            a.workspace.poll();
            let viewport = a.viewport();
            a.panels.poll(&mut a.workspace, viewport);
            assert!(Arc::ptr_eq(&preview, &scheme(&a)));
            assert_eq!(a.workspace.editor().settings.get(root), Some(&selected));
        }
        assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 0);
        drop(blocked);
        a.workspace.wait_resources();
        assert_eq!(a.workspace.appearance_writes.load(Ordering::Relaxed), 1);
        assert_eq!(a.workspace.editor().settings.get(root), Some(&selected));
    }
}

#[test]
fn theme_rows_match_each_theme_appearance() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    named(&mut a, "select_theme", json!({}));
    let rows: Vec<(&str, &str)> = a
        .panels
        .quick
        .items
        .iter()
        .map(|item| (item.caption.as_str(), item.annotation.as_str()))
        .collect();
    assert!(rows.contains(&("Dark: Velocity (applies in Dark mode)", "dark_theme")));
    assert!(rows.contains(&(
        "Light: Velocity Light (applies in Light mode)",
        "light_theme"
    )));
    // A light-only theme must not be offered as the dark-mode theme, and the
    // dark theme must not be offered as the light-mode one.
    assert!(!rows.iter().any(|(caption, key)| {
        *key == "dark_theme" && caption.starts_with("Dark: Velocity Light ")
    }));
    assert!(!rows.iter().any(|(caption, key)| {
        *key == "light_theme" && caption.starts_with("Light: Velocity (")
    }));
}

#[test]
fn fixed_light_theme_pairs_the_light_scheme_in_dark_mode() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    assert!(a.workspace.dark, "the test window starts in dark mode");
    a.workspace.editor_mut().settings.set(
        Layer::User,
        "theme",
        json!("Velocity Light.sublime-theme"),
    );
    a.workspace.set_appearance(true).unwrap();
    assert_eq!(scheme(&a).name, "Velocity Light");

    a.workspace
        .editor_mut()
        .settings
        .set(Layer::User, "theme", json!("Velocity.sublime-theme"));
    a.workspace.set_appearance(true).unwrap();
    assert_eq!(scheme(&a).name, "Velocity Dark");
}

#[test]
fn previewing_a_light_theme_recolors_the_editor_light() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Velocity Light", "theme");
    assert_eq!(scheme(&a).name, "Velocity Light");
    key(&mut a, "escape");
}

#[test]
fn one_dark_and_one_light_are_offered_for_their_own_mode() {
    let dir = profile();
    let mut a = app("fixture", "Rust", Some(dir.path()));
    named(&mut a, "select_theme", json!({}));
    let rows: Vec<(&str, &str)> = a
        .panels
        .quick
        .items
        .iter()
        .map(|item| (item.caption.as_str(), item.annotation.as_str()))
        .collect();
    for row in [
        ("One Dark", "theme"),
        ("Dark: One Dark (applies in Dark mode)", "dark_theme"),
        ("One Light", "theme"),
        ("Light: One Light (applies in Light mode)", "light_theme"),
    ] {
        assert!(rows.contains(&row), "missing {row:?} in {rows:?}");
    }
    assert!(!rows.iter().any(|(caption, key)| {
        *key == "light_theme" && caption.starts_with("Light: One Dark ")
    }));
    assert!(
        !rows.iter().any(|(caption, key)| {
            *key == "dark_theme" && caption.starts_with("Dark: One Light ")
        })
    );
    let settings = a.workspace.settings.clone();
    assert_eq!(
        a.workspace
            .themes
            .appearance("One Dark.sublime-theme", &settings),
        Some(vel_theme::Appearance::Dark)
    );
    assert_eq!(
        a.workspace
            .themes
            .appearance("One Light.sublime-theme", &settings),
        Some(vel_theme::Appearance::Light)
    );

    // Selecting a theme unifies chrome and editor colors by pairing its matching scheme.
    choose(&mut a, "One Light", "theme");
    assert_eq!(scheme(&a).name, "One Light");
    key(&mut a, "escape");
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "One Dark", "theme");
    assert_eq!(scheme(&a).name, "One Dark");
}

#[test]
fn bundled_unified_themes_switch_chrome_and_editor_together() {
    let dir = profile();
    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
    named(&mut a, "select_theme", json!({}));
    let rows: Vec<(&str, &str)> = a
        .panels
        .quick
        .items
        .iter()
        .map(|item| (item.caption.as_str(), item.annotation.as_str()))
        .collect();
    for (name, dark) in [
        ("Catppuccin Mocha", true),
        ("Catppuccin Latte", false),
        ("Tokyo Night", true),
        ("Tokyo Night Light", false),
        ("Nord", true),
        ("Gruvbox Dark", true),
        ("Gruvbox Light", false),
        ("Kessoku · Bocchi Pink (波奇粉)", true),
        ("Kessoku · Ryo Blue (山田凉蓝)", true),
        ("Kessoku · Nijika Gold (虹夏金)", false),
        ("Kessoku · Kita Red (喜多红)", false),
    ] {
        assert!(rows.contains(&(name, "theme")), "missing {name}");
        if dark {
            assert!(
                rows.contains(&(
                    format!("Dark: {name} (applies in Dark mode)").as_str(),
                    "dark_theme"
                )),
                "missing dark_theme row for {name}"
            );
            assert!(!rows.iter().any(|(c, k)| {
                *k == "light_theme" && c.starts_with(&format!("Light: {name} ("))
            }));
        } else {
            assert!(
                rows.contains(&(
                    format!("Light: {name} (applies in Light mode)").as_str(),
                    "light_theme"
                )),
                "missing light_theme row for {name}"
            );
            assert!(
                !rows.iter().any(|(c, k)| {
                    *k == "dark_theme" && c.starts_with(&format!("Dark: {name} ("))
                })
            );
        }
    }
    choose(&mut a, "Catppuccin Mocha", "theme");
    assert_eq!(scheme(&a).name, "Catppuccin Mocha");
    assert_eq!(
        scheme(&a).globals.color("background"),
        Some(vel_color_scheme::Color::rgb(0x1e, 0x1e, 0x2e))
    );
    choose(&mut a, "Gruvbox Light", "theme");
    assert_eq!(scheme(&a).name, "Gruvbox Light");
    assert_eq!(
        scheme(&a).globals.color("background"),
        Some(vel_color_scheme::Color::rgb(0xfb, 0xf1, 0xc7))
    );
    key(&mut a, "enter");
    a.workspace.wait_resources();
    assert_eq!(scheme(&a).name, "Gruvbox Light");
}

#[test]
fn themes_folder_loads_custom_files_folders_zip_packs_and_overrides() {
    let dir = profile();
    let themes = dir.path().join("Themes");
    std::fs::create_dir_all(&themes).unwrap();

    // 1. Single loose .velocity-theme file.
    std::fs::write(
        themes.join("Oceanic.velocity-theme"),
        r##"{
            "name": "Oceanic",
            "appearance": "dark",
            "variables": {"bg": "#0b192c", "surface": "#07111f", "fg": "#e2ecf8", "blue": "#66b2ff"}
        }"##,
    )
    .unwrap();

    // 2. Folder theme pack.
    let folder = themes.join("ForestPack");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("Forest.velocity-theme"),
        r##"{
            "name": "Forest",
            "appearance": "dark",
            "variables": {"bg": "#112218", "surface": "#0b1710", "fg": "#dcefe2", "blue": "#74d69c"}
        }"##,
    )
    .unwrap();

    // 3. Zip theme pack.
    {
        let file = std::fs::File::create(themes.join("DuskPack.zip")).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer
            .start_file("DuskPack/Dusk.velocity-theme", options)
            .unwrap();
        std::io::Write::write_all(
            &mut writer,
            br##"{"name":"Dusk","appearance":"light","variables":{"bg":"#f6f2eb","surface":"#ebe4d8","fg":"#2d2a26","blue":"#2a6099"}}"##,
        )
        .unwrap();
        writer.finish().unwrap();
    }

    // 4. Partial user override in Themes/ merging onto built-in Nord.
    std::fs::write(
        themes.join("Nord.velocity-theme"),
        r##"{"variables": {"bg": "#242933"}}"##,
    )
    .unwrap();

    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
    named(&mut a, "select_theme", json!({}));
    for (name, expected_bg) in [
        ("Oceanic", vel_color_scheme::Color::rgb(0x0b, 0x19, 0x2c)),
        ("Forest", vel_color_scheme::Color::rgb(0x11, 0x22, 0x18)),
        ("Dusk", vel_color_scheme::Color::rgb(0xf6, 0xf2, 0xeb)),
        ("Nord", vel_color_scheme::Color::rgb(0x24, 0x29, 0x33)),
    ] {
        choose(&mut a, name, "theme");
        assert_eq!(scheme(&a).name, name);
        assert_eq!(
            scheme(&a).globals.color("background"),
            Some(expected_bg),
            "{name}"
        );
    }
    key(&mut a, "escape");

    // open_dir with $themes resolves to data_dir/Themes.
    named(&mut a, "open_dir", json!({"dir": "$themes"}));
    assert_eq!(a.revealed_directory.as_deref(), Some(themes.as_path()));

    // customize_theme on a .velocity-theme opens Themes/<Name>.velocity-theme with the unified template.
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Tokyo Night", "theme");
    key(&mut a, "enter");
    a.workspace.wait_resources();
    named(&mut a, "customize_theme", json!({}));
    let customized = a.opened_settings.last().expect("customize window");
    let expected_user = dir
        .path()
        .canonicalize()
        .unwrap()
        .join("Themes/Tokyo Night.velocity-theme");
    assert_eq!(
        customized.workspace.tabs[customized.workspace.active].path,
        Some(expected_user.clone())
    );
    let doc = vel_config::json::Document::parse(&std::fs::read_to_string(&expected_user).unwrap())
        .unwrap();
    assert!(doc.value["ui"].is_object());
    assert!(doc.value["editor"].is_object());
}

#[test]
fn legacy_color_scheme_override_works_and_unified_theme_selection_replaces_it() {
    let dir = profile();
    let prefs = dir
        .path()
        .join("Packages/User/Preferences.sublime-settings");
    std::fs::write(
        &prefs,
        r#"{"color_scheme": "Amber.sublime-color-scheme", "theme": "auto"}"#,
    )
    .unwrap();
    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));
    // Legacy explicit JSON color_scheme still takes effect.
    assert_eq!(scheme(&a).name, "Amber");

    // Selecting a unified theme in the picker previews and commits its own paired scheme.
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Tokyo Night", "theme");
    assert_eq!(scheme(&a).name, "Tokyo Night");
    key(&mut a, "escape");
    assert_eq!(scheme(&a).name, "Amber");

    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Tokyo Night", "theme");
    key(&mut a, "enter");
    a.workspace.wait_resources();
    assert_eq!(scheme(&a).name, "Tokyo Night");
    let saved = vel_config::json::Document::parse(&std::fs::read_to_string(&prefs).unwrap())
        .unwrap()
        .value;
    assert_eq!(saved["theme"], "Tokyo Night.velocity-theme");
    assert_eq!(saved["color_scheme"], "auto");
}

#[test]
fn bundled_kessoku_band_themes_stay_compressed_until_painted_and_release_on_switch() {
    let dir = profile();
    let mut a = app("fn fixture() {}", "Rust", Some(dir.path()));

    // Default Velocity theme paints without decoding any Kessoku Band artwork.
    a.scene();
    let initial = a.workspace.themes.ui.borrow().decoded_texture_names();
    assert!(
        initial
            .iter()
            .all(|name| !name.starts_with("Theme - Kessoku Band/")),
        "unselected Kessoku Band artwork should stay compressed: {initial:?}"
    );

    // Selecting Bocchi Pink decodes only Bocchi's painted artwork.
    named(&mut a, "select_theme", json!({}));
    choose(&mut a, "Kessoku · Bocchi Pink (波奇粉)", "theme");
    assert_eq!(scheme(&a).name, "Kessoku · Bocchi Pink (波奇粉)");
    a.scene();
    let bocchi = a.workspace.themes.ui.borrow().decoded_texture_names();
    assert!(
        bocchi.iter().any(|name| name.contains("bocchi")),
        "expected Bocchi artwork to decode on paint: {bocchi:?}"
    );
    assert!(
        bocchi.iter().all(|name| !name.contains("kita")),
        "unselected Kita artwork should not decode: {bocchi:?}"
    );

    // Switching to Kita Red releases Bocchi's decoded artwork and decodes Kita's on paint.
    choose(&mut a, "Kessoku · Kita Red (喜多红)", "theme");
    assert_eq!(scheme(&a).name, "Kessoku · Kita Red (喜多红)");
    a.scene();
    let kita = a.workspace.themes.ui.borrow().decoded_texture_names();
    assert!(
        kita.iter().all(|name| !name.contains("bocchi")),
        "Bocchi artwork should release after switching themes: {kita:?}"
    );
    assert!(
        kita.iter().any(|name| name.contains("kita")),
        "expected Kita artwork to decode on paint: {kita:?}"
    );

    // Cancelling back to the default theme releases Kita's artwork too.
    key(&mut a, "escape");
    let restored = a.workspace.themes.ui.borrow().decoded_texture_names();
    assert!(
        restored
            .iter()
            .all(|name| !name.starts_with("Theme - Kessoku Band/")),
        "Kessoku Band artwork should release when returning to default theme: {restored:?}"
    );
}
