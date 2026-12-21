//! Window chrome, view settings and caret reveal through App command dispatch.
use super::build_commands_tests::{app, caret_visible, key, named, set, set_syntax};
use super::*;
use crate::cli::FileLocation;

fn mouse(a: &mut App, position: Point, clicks: usize) {
    for kind in [MouseKind::Down, MouseKind::Up] {
        a.handle_mouse_event(
            None,
            MouseEvent {
                position,
                kind,
                button: 0,
                click_count: clicks,
                modifiers: Modifiers(0),
                timestamp: 0.,
            },
        );
    }
}

#[test]
fn command_reveal_table_preserves_parked_views_and_follows_real_changes() {
    let mut a = app(&"line text\n".repeat(6000), None);
    a.workspace
        .editor_mut()
        .keymap
        .append(r#"[{"keys":["ctrl+k","ctrl+x"],"command":"noop"}]"#)
        .unwrap();
    a.view.scroll_y = 5000. * a.view.line_height;
    let parked = a.view.scroll_y;
    assert!(key(&mut a, "ctrl+k"));
    assert_eq!(a.view.scroll_y, parked);
    let _ = key(&mut a, "escape");
    named(&mut a, "focus_side_bar", json!({}));
    assert!(key(&mut a, "down"));
    assert_eq!(a.view.scroll_y, parked);
    a.panels.side_focused = false;
    for (name, args) in [
        ("set_setting", json!({"setting":"tab_size","value":2})),
        ("toggle_setting", json!({"setting":"highlight_line"})),
        (
            "set_file_type",
            json!({"syntax":"Packages/Rust/Rust.sublime-syntax"}),
        ),
        ("show_overlay", json!({"overlay":"command_palette"})),
        ("toggle_minimap", json!({})),
        (
            "set_setting",
            json!({"setting":"theme","value":"Velocity Light.sublime-theme"}),
        ),
        ("copy", json!({})),
    ] {
        let _ = key(&mut a, "escape");
        a.workspace.editor_mut().set_caret(0, false);
        a.view.scroll_y = 5000. * a.view.line_height;
        let before = a.view.scroll_y;
        named(&mut a, name, args);
        assert_eq!(a.view.scroll_y, before, "{name}: {}", a.panels.message);
    }
    let _ = key(&mut a, "escape");
    set(&mut a, "scroll_speed", json!(0.));
    for (name, args) in [
        ("move", json!({"by":"characters","forward":true})),
        ("insert", json!({"characters":"x"})),
        ("undo", json!({})),
        ("redo", json!({})),
        ("show_at_center", json!({})),
    ] {
        a.workspace.editor_mut().set_caret(0, false);
        a.view.scroll_y = 5000. * a.view.line_height;
        named(&mut a, name, args);
        assert!(a.view.scroll_y < 1000., "{name}");
    }
    a.workspace.editor_mut().set_caret(0, false);
    a.view.scroll_y = 5000. * a.view.line_height;
    named(&mut a, "show_panel", json!({"panel":"find","text":"line"}));
    named(&mut a, "find_next", json!({}));
    assert!(a.view.scroll_y < 1000.);
    let _ = key(&mut a, "escape");
    named(&mut a, "goto_line", json!({}));
    a.panels.quick_input.set(":4000");
    let viewport = a.viewport();
    a.panels.edited(&mut a.workspace, viewport);
    assert_eq!(
        a.workspace
            .editor()
            .text
            .byte_to_line(a.workspace.editor().caret),
        3999
    );
    a.scene();
    assert!(a.view.scroll_y > 3000. * a.view.line_height);
}

#[test]
fn title_full_relative_basename_and_status_modes() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().canonicalize().unwrap().join("src");
    std::fs::create_dir(&source).unwrap();
    let path = source.join("main.rs");
    std::fs::write(&path, "fn main() {}\n").unwrap();
    let mut a = app("", None);
    a.workspace
        .open(FileLocation {
            path: path.clone(),
            line: 1,
            column: 1,
        })
        .unwrap();
    a.workspace.folders.push(vel_search::project::Folder {
        path: dir.path().canonicalize().unwrap(),
        name: "root".into(),
        rules: Default::default(),
        follow_links: true,
    });
    a.sync_active_view();
    for (full, relative, expected) in [
        (false, false, "main.rs".to_owned()),
        (true, false, path.to_string_lossy().into_owned()),
        (true, true, "src/main.rs".into()),
        (false, true, "src/main.rs".into()),
    ] {
        set(&mut a, "show_full_path", json!(full));
        set(&mut a, "show_rel_path", json!(relative));
        assert_eq!(a.workspace.window_title(), expected);
    }
    for (mode, expected) in [
        ("enabled", "Line 1, Column 1"),
        ("compact", "Ln 1, Col 1"),
        ("disabled", ""),
    ] {
        set(&mut a, "show_line_column", json!(mode));
        a.panels.layout(a.window_size);
        let mut scene = vel_render::scene::Scene::default();
        a.panels.paint(&a.workspace, &mut scene);
        let text = scene
            .layers
            .iter()
            .flat_map(|l| &l.text)
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>();
        if !expected.is_empty() {
            assert!(
                text.iter().any(|t| t.contains(expected)),
                "{mode}: {text:?}"
            );
        } else {
            assert!(
                !text
                    .iter()
                    .any(|t| t.contains("Ln 1") || t.contains("Line 1"))
            );
        }
    }
}

#[test]
fn display_syntax_override_uses_the_resource_loader() {
    let profile = tempfile::tempdir().unwrap();
    let user = profile.path().join("Packages/User");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("Preferences.sublime-settings"),
        r#"{"caret_extra_top":1,"block_caret":false}"#,
    )
    .unwrap();
    std::fs::write(
        user.join("Rust.sublime-settings"),
        r#"{"caret_extra_top":4,"block_caret":true}"#,
    )
    .unwrap();
    let mut a = app("fn main() {}", Some(profile.path()));
    assert!(!a.workspace.editor().settings.bool("block_caret", true));
    a.workspace
        .set_file_type("Packages/Rust/Rust.sublime-syntax")
        .unwrap();
    assert!(a.workspace.editor().settings.bool("block_caret", false));
    assert_eq!(
        a.workspace.editor().settings.number("caret_extra_top", 0.),
        4.
    );
    let scene = a.view.scene(a.workspace.editor());
    assert!(
        scene.layers[0]
            .rects
            .iter()
            .any(|r| r.rect.width == a.view.cell)
    );
    assert!(
        scene.layers[1]
            .text
            .iter()
            .any(|run| run.clip.width == a.view.cell)
    );
}

#[test]
fn tabs_fit_scroll_dirty_colors_buttons_and_live_hiding() {
    let mut a = app("dirty", None);
    for _ in 0..12 {
        named(&mut a, "new_file", json!({}));
    }
    named(&mut a, "insert", json!({"characters":"x"}));
    // The dirty tab's label (its dirty dot is drawn by the close button, not the caption).
    let label_color = |a: &mut App| {
        let scene = a.scene();
        let (dirty, name) = a
            .workspace
            .tabs
            .iter()
            .find(|t| t.dirty())
            .map(|t| (t.sheet, t.name()))?;
        let rect = a.tab_hits.iter().find(|(sheet, _)| *sheet == dirty)?.1;
        scene
            .layers
            .iter()
            .flat_map(|l| &l.text)
            .find(|t| {
                t.text.starts_with(&name)
                    && f64::from(t.x) >= rect.x
                    && f64::from(t.x) < rect.x + rect.width
            })
            .map(|t| t.color)
    };
    set(&mut a, "enable_tab_scrolling", json!(false));
    let before = label_color(&mut a);
    assert_eq!(a.tab_hits.len(), a.workspace.tabs.len());
    assert_eq!(a.tab_bars[0].2, 0.);
    set(&mut a, "highlight_modified_tabs", json!(true));
    let after = label_color(&mut a);
    assert_ne!(before, after);
    set(&mut a, "highlight_modified_tabs", json!(false));
    assert_eq!(label_color(&mut a), before);
    set(&mut a, "enable_tab_scrolling", json!(true));
    a.scene();
    // 13 tabs shrink to ~88px (>= tab_min_width 72px) and fit without scrolling.
    assert_eq!(a.tab_bars[0].2, 0.);
    for _ in 0..6 {
        named(&mut a, "new_file", json!({}));
    }
    a.scene();
    assert!(a.tab_bars[0].2 > 0.);
    for key_name in ["hide_new_tab_button", "hide_tab_scrolling_buttons"] {
        set(&mut a, key_name, json!(false));
        a.scene();
        let class = if key_name == "hide_new_tab_button" {
            "new_tab_button"
        } else {
            "scroll_tabs_right_button"
        };
        assert!(
            a.tab_button_hits.iter().any(|(_, c, _)| *c == class),
            "{class}"
        );
        set(&mut a, key_name, json!(true));
        a.scene();
        assert!(!a.tab_button_hits.iter().any(|(_, c, _)| *c == class));
        set(&mut a, key_name, json!(false));
    }
    a.scene();
    let rect = a
        .tab_button_hits
        .iter()
        .find(|(_, c, _)| *c == "scroll_tabs_right_button")
        .unwrap()
        .2;
    for _ in 0..3 {
        mouse(
            &mut a,
            Point {
                x: rect.x + rect.width / 2.,
                y: rect.y + rect.height / 2.,
            },
            1,
        );
        a.scene();
    }
    assert!(a.workspace.workbench.groups[0].tab_scroll > 0.);
    for _ in 0..70 {
        named(&mut a, "new_file", json!({}));
    }
    set(&mut a, "enable_tab_scrolling", json!(false));
    a.scene();
    assert_eq!(a.tab_hits.len(), a.workspace.tabs.len());
    assert!(a.tab_hits.iter().all(|(_, r)| r.width > 0.));
    for (sheet, close) in &a.tab_close_hits {
        let tab = a.tab_hits.iter().find(|(id, _)| id == sheet).unwrap().1;
        assert!(close.x >= tab.x && close.x + close.width <= tab.x + tab.width);
    }
}

#[test]
fn menu_palette_rows_resolve_against_the_command_contract() {
    let a = app("", None);
    // Resolve the actual merged appearance commands; no registry stubs.
    for command in ["select_color_scheme", "select_theme"] {
        assert_eq!(
            a.workspace.editor().registry.kind(command),
            Some(vel_commands::Kind::WindowCommand)
        );
    }
    fn rows<'a>(
        items: &'a [vel_config::ui::MenuItem],
        prefix: &str,
        out: &mut Vec<(String, &'a str, Value)>,
    ) {
        for item in items {
            let path = if prefix.is_empty() {
                item.caption.clone()
            } else {
                format!("{prefix}/{}", item.caption)
            };
            if let Some(command) = &item.command {
                out.push((path.clone(), command, item.args.clone()));
            }
            rows(&item.children, &path, out);
        }
    }
    let mut actual = vec![];
    rows(&a.workspace.menus, "", &mut actual);
    for (path, command, args) in [
        (
            "Goto/Goto Anything…",
            "show_overlay",
            json!({"overlay":"goto"}),
        ),
        (
            "Goto/Goto Symbol…",
            "show_overlay",
            json!({"overlay":"goto","text":"@"}),
        ),
        (
            "Goto/Goto Symbol in Project…",
            "goto_symbol_in_project",
            json!({}),
        ),
        ("Goto/Goto Definition", "goto_definition", json!({})),
        ("Goto/Goto Reference", "goto_reference", json!({})),
        ("Goto/Goto Line…", "goto_line", json!({})),
        ("Goto/Jump Back", "jump_back", json!({})),
        ("Goto/Jump Forward", "jump_forward", json!({})),
        ("Goto/Switch File/Next File", "next_view", json!({})),
        ("Goto/Switch File/Previous File", "prev_view", json!({})),
        ("Preferences/Theme…", "select_theme", json!({})),
        (
            "Preferences/Open Themes Folder",
            "open_dir",
            json!({"dir":"$themes"}),
        ),
        (
            "Tools/Build System/New Build System",
            "new_build_system",
            json!({}),
        ),
    ] {
        let (_, found, found_args) = actual
            .iter()
            .find(|r| r.0 == path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(*found, command);
        assert_eq!(found_args, &args);
        assert!(
            a.workspace.editor().registry.kind(command).is_some(),
            "{command}"
        );
    }
    for (caption, command) in [
        ("UI: Select Theme", "select_theme"),
        ("Preferences: Open Themes Folder", "open_dir"),
    ] {
        assert!(
            a.workspace
                .palette
                .iter()
                .any(|p| p.caption == caption && p.invocation.command == command)
        );
    }
}

#[test]
fn goto_line_keyboard_animation_keeps_the_final_center_and_selection() {
    let mut a = app(&"line\n".repeat(6000), None);
    set(&mut a, "scroll_speed", json!(1.));
    a.view.scroll_y = 0.;
    named(&mut a, "goto_line", json!({}));
    a.panels.quick_input.set(":4000");
    let viewport = a.viewport();
    a.panels.edited(&mut a.workspace, viewport);
    let caret = a.workspace.editor().caret;
    a.scene();
    assert!(a.view.scrolling());
    assert!(a.view.scroll_y < 1000.);
    a.view.advance_scroll(
        a.workspace.editor(),
        Instant::now() + Duration::from_secs(2),
    );
    assert!(a.view.scroll_y > 3900. * a.view.line_height);
    assert_eq!(a.workspace.editor().caret, caret);
}

#[test]
fn accepting_a_status_bar_syntax_row_preserves_the_parked_scroll() {
    let mut a = app(&"line\n".repeat(6000), None);
    a.view.scroll_y = 5000. * a.view.line_height;
    // Status items are hit where the last frame painted them.
    a.scene();
    let before = a.view.scroll_position();
    let item = a
        .panels
        .status_item(crate::panels::StatusItem::Syntax)
        .expect("syntax item painted");
    let status = Point {
        x: item.x + item.width / 2.,
        y: a.window_size.height - 1.,
    };
    mouse(&mut a, status, 1);
    assert_eq!(a.view.scroll_position(), before, "after opening");
    assert_eq!(a.panels.overlay, Some(crate::panels::Overlay::Syntax));
    a.panels.quick_input.set("Rust");
    let viewport = a.viewport();
    a.panels.edited(&mut a.workspace, viewport);
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.panels.quick.items.is_empty() {
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(a.view.scroll_position(), before, "after filtering");
    a.scene();
    assert_eq!(a.view.scroll_position(), before, "after scene");
    let row = a
        .panels
        .tree
        .nodes
        .values()
        .find(|n| n.class == "quick_panel_row" && n.visible)
        .map(|n| n.rect)
        .expect("syntax row");
    let position = Point {
        x: row.x + 20.,
        y: row.y + row.height / 2.,
    };
    for kind in [MouseKind::Down, MouseKind::Up] {
        a.handle_mouse_event(
            None,
            MouseEvent {
                position,
                kind,
                button: 0,
                click_count: 1,
                modifiers: Modifiers(0),
                timestamp: 0.,
            },
        );
        assert_eq!(a.view.scroll_position(), before, "after {kind:?}");
    }
    assert!(a.panels.overlay.is_none());
    assert_eq!(a.view.scroll_position(), before);
    assert_eq!(
        a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .unwrap()
            .name,
        "Rust"
    );
}

#[test]
fn keyboard_scroll_interruption_and_live_zero_speed_converge() {
    let mut a = app(&"line\n".repeat(6000), None);
    named(&mut a, "move", json!({"by":"pages","forward":true}));
    assert!(a.view.scrolling());
    named(&mut a, "move", json!({"by":"characters","forward":true}));
    assert!(!a.view.scrolling());
    let position = a.view.scroll_position();
    a.view.advance_scroll(
        a.workspace.editor(),
        Instant::now() + Duration::from_secs(2),
    );
    assert_eq!(a.view.scroll_position(), position);
    named(&mut a, "move", json!({"by":"pages","forward":true}));
    assert!(a.view.scrolling());
    set(&mut a, "scroll_speed", json!(0.));
    a.view.advance_scroll(a.workspace.editor(), Instant::now());
    assert!(!a.view.scrolling());
    let caret = a
        .view
        .rect_at(a.workspace.editor(), a.workspace.editor().caret);
    assert!(caret.y >= a.view.tab_height && caret.y + caret.height <= a.view.size.height);
}

#[test]
fn layout_settings_anchor_wrapped_text_and_keep_visible_caret() {
    let mut a = app(&format!("{}\n", "word ".repeat(50)).repeat(5000), None);
    set(&mut a, "scroll_speed", json!(0.));
    for (name, args) in [
        ("toggle_setting", json!({"setting":"word_wrap"})),
        ("set_setting", json!({"setting":"wrap_width","value":40})),
        ("set_setting", json!({"setting":"font_size","value":20})),
        (
            "set_setting",
            json!({"setting":"line_padding_top","value":5}),
        ),
        (
            "set_setting",
            json!({"setting":"line_padding_bottom","value":3}),
        ),
        ("toggle_setting", json!({"setting":"draw_centered"})),
        ("toggle_setting", json!({"setting":"gutter"})),
        ("set_setting", json!({"setting":"rulers","value":[40,80]})),
    ] {
        // The caret is near the top so both the text anchor and visibility can be kept.
        let at = a.workspace.editor().text.line_to_byte(3000);
        a.workspace.editor_mut().set_caret(at, false);
        a.view.center_caret(a.workspace.editor());
        let row = a
            .workspace
            .editor()
            .layout
            .borrow()
            .visual_at(&a.workspace.editor().text, at)
            .0;
        a.view.scroll_y =
            (row.saturating_sub(2)) as f64 * a.view.line_height + 0.25 * a.view.line_height;
        let before = a.view.text_scroll_anchor(a.workspace.editor());
        assert!(caret_visible(&a));
        named(&mut a, name, args.clone());
        a.scene();
        let after = a.view.text_scroll_anchor(a.workspace.editor());
        assert_eq!(
            a.workspace.editor().text.byte_to_line(after.byte),
            a.workspace.editor().text.byte_to_line(before.byte),
            "{name} {args}"
        );
        assert!(caret_visible(&a), "{name} {args}");
        // A parked caret remains parked; changing units must preserve the viewed text.
        a.workspace.editor_mut().set_caret(0, false);
        let before = a.view.text_scroll_anchor(a.workspace.editor());
        named(&mut a, "toggle_setting", json!({"setting":"word_wrap"}));
        a.scene();
        let after = a.view.text_scroll_anchor(a.workspace.editor());
        assert_eq!(
            a.workspace.editor().text.byte_to_line(after.byte),
            a.workspace.editor().text.byte_to_line(before.byte)
        );
        assert!(!caret_visible(&a));
    }
}

#[test]
fn find_enter_reveals_the_same_match_after_wheel_scroll() {
    let mut a = app(&format!("needle\n{}", "line\n".repeat(6000)), None);
    named(
        &mut a,
        "show_panel",
        json!({"panel":"find","text":"needle"}),
    );
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    loop {
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        assert!(key(&mut a, "enter"));
        if a.workspace.editor().selection() == (0..6) {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    for chord in ["enter", "shift+enter", "enter"] {
        a.view
            .scroll(a.workspace.editor(), 0., 5000. * a.view.line_height);
        assert!(!caret_visible(&a));
        assert!(key(&mut a, chord));
        assert!(caret_visible(&a), "{chord}");
        assert_eq!(a.workspace.editor().selection(), 0..6);
    }
}

#[test]
fn typing_and_ime_reveals_finish_page_animation() {
    for speed in [0., 1.] {
        let mut a = app(&"line\n".repeat(6000), None);
        set(&mut a, "scroll_speed", json!(speed));
        let at = a
            .workspace
            .editor()
            .text
            .line_to_byte(a.view.rows().saturating_sub(2));
        a.workspace.editor_mut().set_caret(at, false);
        assert!(key(&mut a, "pagedown"));
        // The headless route invokes the same text_input + changed_state adapter as input().
        for index in 0..6 {
            let input = if index % 2 == 0 {
                TextInput::Insert {
                    text: "\n".into(),
                    replacement: None,
                }
            } else {
                TextInput::Marked {
                    text: "\n".into(),
                    selected: Utf16Range {
                        location: 1,
                        length: 0,
                    },
                    replacement: None,
                }
            };
            a.workspace.editor_mut().text_input(input);
            a.changed_state(Instant::now(), true);
        }
        a.view.advance_scroll(
            a.workspace.editor(),
            Instant::now() + Duration::from_secs(3),
        );
        assert!(!a.view.scrolling());
        assert!(caret_visible(&a), "speed {speed}");
    }
}

#[test]
fn tab_and_group_commands_preserve_destination_viewports() {
    let mut a = app(&"line\n".repeat(6000), None);
    named(&mut a, "new_file", json!({}));
    named(
        &mut a,
        "insert",
        json!({"characters":"line\n".repeat(6000)}),
    );
    a.workspace.editor_mut().set_caret(0, false);
    a.view.scroll_y = 4000. * a.view.line_height;
    let parked = a.view.scroll_y;
    for (away, back) in [("prev_view", "next_view"), ("next_view", "prev_view")] {
        let sheet = a.workspace.tabs[a.workspace.active].sheet;
        named(&mut a, away, json!({}));
        assert_ne!(
            a.workspace.tabs[a.workspace.active].sheet, sheet,
            "{away} must switch"
        );
        named(&mut a, back, json!({}));
        assert_eq!(
            a.workspace.tabs[a.workspace.active].sheet, sheet,
            "{back} must switch back"
        );
        assert_eq!(a.view.scroll_y, parked, "{away}/{back}");
    }
    named(&mut a, "select_by_index", json!({"index":0}));
    assert_eq!(a.workspace.active, 0);
    named(&mut a, "select_by_index", json!({"index":1}));
    assert_eq!(a.workspace.active, 1);
    assert_eq!(a.view.scroll_y, parked);
    named(&mut a, "set_layout", json!({"preset":"columns2"}));
    named(&mut a, "move_to_group", json!({"group":1}));
    named(&mut a, "focus_group", json!({"group":0}));
    named(&mut a, "focus_group", json!({"group":1}));
    assert_eq!(a.view.scroll_y, parked);
}

#[test]
fn sidebar_preview_palette_cancel_does_not_commit_recent_or_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("a.txt");
    std::fs::write(&file, "preview").unwrap();
    std::fs::write(root.join("b.txt"), "b").unwrap();
    let mut a = app("", None);
    a.panels.add_folder(&mut a.workspace, root).unwrap();
    a.panels.side_visible = true;
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while a.panels.side_rows.len() < 3 {
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    // The file index can rebuild its rows while this test runs; lay out and read the
    // row order right before the click so the click lands on the row it looked up.
    let mut position = None;
    let mut previous = Vec::new();
    let mut stable = 0;
    // Hang guard only (a fixed iteration count was a ~2 s limit in disguise).
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    while Instant::now() < deadline {
        a.panels.layout(a.window_size);
        if let Some(i) = a.panels.side_rows.iter().position(|r| r.path == file) {
            let base = a.panels.folder_row_base(&a.workspace);
            position = Some(Point {
                x: 60.,
                y: 30. + (base + i) as f64 * 24. + 12.,
            });
        }
        // Click only once the rows have stopped changing: the click handler polls first,
        // and a row list still filling in on a slow machine shifted the click to b.txt.
        let rows: Vec<_> = a.panels.side_rows.iter().map(|r| r.path.clone()).collect();
        stable = if rows == previous { stable + 1 } else { 0 };
        previous = rows;
        if position.is_some() && a.panels.file_task.is_none() && stable >= 10 {
            break;
        }
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(position.is_some(), "the file row is listed");
    // Click the row the sidebar actually laid out (its widget rect), not a geometry
    // formula: the sidebar's sections and offsets change with its settings.
    a.scene();
    let index = a
        .panels
        .side_rows
        .iter()
        .position(|r| r.path == file)
        .expect("the file row is listed");
    let rect = a.panels.tree.nodes[&((3u64 << 40) + index as u64)].rect;
    let position = Point {
        x: rect.x + rect.width / 2.,
        y: rect.y + rect.height / 2.,
    };
    mouse(&mut a, position, 1);
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&file)
    );
    let preview = a.workspace.tabs[a.workspace.active].sheet;
    assert!(a.workspace.tabs[a.workspace.active].transient);
    named(&mut a, "show_overlay", json!({"overlay":"command_palette"}));
    assert!(!a.workspace.recent_files.contains(&file));
    let (session, _) = a.workspace.snapshot().unwrap();
    assert!(!session.sheets.iter().any(|s| s.id == preview));
    assert!(key(&mut a, "escape"));
    assert!(!a.workspace.recent_files.contains(&file));
    assert!(a.workspace.tabs[a.workspace.active].transient);
    // An actual Goto confirmation still promotes this preview.
    named(&mut a, "show_overlay", json!({"overlay":"goto"}));
    assert!(key(&mut a, "enter"));
    assert!(a.workspace.recent_files.contains(&file));
    let (session, _) = a.workspace.snapshot().unwrap();
    assert!(session.sheets.iter().any(|s| s.id == preview));
}

#[test]
fn sidebar_open_files_preserves_parked_scroll() {
    let mut a = app(&"line\n".repeat(6000), None);
    named(&mut a, "toggle_show_open_files", json!({}));
    named(&mut a, "new_file", json!({}));
    named(
        &mut a,
        "insert",
        json!({"characters":"line\n".repeat(6000)}),
    );
    a.workspace.editor_mut().set_caret(0, false);
    a.view.scroll_y = 4000. * a.view.line_height;
    let parked = a.view.scroll_y;
    a.panels.side_visible = true;
    a.panels.layout(a.window_size);
    mouse(
        &mut a,
        Point {
            x: 60.,
            y: 30. + 24. + 12.,
        },
        1,
    );
    mouse(
        &mut a,
        Point {
            x: 60.,
            y: 30. + 48. + 12.,
        },
        1,
    );
    assert_eq!(a.workspace.active, 1);
    assert_eq!(a.view.scroll_y, parked);
}

#[test]
fn headless_result_navigation_obeys_active_result_source() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().canonicalize().unwrap().join("results");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
    let mut a = app("", None);
    a.panels.result_view.push(vel_search::files::Line {
        path: file.clone().into(),
        number: 3,
        text: "three".into(),
        highlights: std::iter::once(0..5).collect(),
        column_offset: 0,
        match_count: 1,
    });
    a.panels.search_results_active = true;
    named(&mut a, "next_result", json!({}));
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&file)
    );
    assert_eq!(
        a.workspace
            .editor()
            .text
            .byte_to_line(a.workspace.editor().caret),
        2
    );
    a.builds.diagnostics.push(vel_build::Diagnostic {
        path: file.clone(),
        line: 2,
        column: 1,
        message: "fixture".into(),
        output_line: 0,
    });
    a.panels.search_results_active = false;
    named(&mut a, "next_result", json!({}));
    assert_eq!(
        a.workspace
            .editor()
            .text
            .byte_to_line(a.workspace.editor().caret),
        1
    );
}

#[test]
fn syntax_layout_override_preserves_reading_position() {
    let profile = tempfile::tempdir().unwrap();
    let user = profile.path().join("Packages/User");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("Rust.sublime-settings"),
        r#"{"word_wrap":false,"font_size":17,"line_padding_top":3}"#,
    )
    .unwrap();
    let mut a = app(
        &format!("{}\n", "word ".repeat(50)).repeat(5000),
        Some(profile.path()),
    );
    let at = a.workspace.editor().text.line_to_byte(3000);
    a.workspace.editor_mut().set_caret(at, false);
    a.view.center_caret(a.workspace.editor());
    let visual = a
        .workspace
        .editor()
        .layout
        .borrow()
        .visual_at(&a.workspace.editor().text, at)
        .0;
    a.view.scroll_y = visual.saturating_sub(2) as f64 * a.view.line_height;
    let before = a.view.text_scroll_anchor(a.workspace.editor());
    set_syntax(&mut a, "Rust/Rust");
    a.scene();
    let after = a.view.text_scroll_anchor(a.workspace.editor());
    assert_eq!(
        a.workspace.editor().text.byte_to_line(after.byte),
        a.workspace.editor().text.byte_to_line(before.byte)
    );
    assert!(caret_visible(&a));
}
