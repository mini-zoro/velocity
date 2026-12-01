//! Jump history through reloads, mouse gestures and named commands.
#[path = "navigation_input_tests.rs"]
mod keyboard_and_pointer;
use super::*;

fn goto(a: &mut App, line: usize) {
    named(a, "goto_line", json!({}));
    input(a, &line.to_string());
    key(a, "enter");
}
fn row(a: &App) -> usize {
    a.workspace
        .editor()
        .text
        .byte_to_line(a.workspace.editor().caret)
}
fn open(a: &mut App, path: &Path) {
    a.workspace
        .open(crate::cli::FileLocation {
            path: path.into(),
            line: 1,
            column: 1,
        })
        .unwrap();
    a.sync_active_view();
    drive_until(a, |a| a.workspace.tabs.iter().all(|t| t.loading.is_none()));
}
fn click(a: &mut App, at: usize, kind: MouseKind) {
    a.content = a.panels.layout(a.window_size);
    a.view.size = Size {
        width: a.content.width,
        height: a.content.height,
    };
    a.view.scene(a.workspace.editor());
    let rect = a.view.rect_at(a.workspace.editor(), at);
    a.handle_mouse_event(
        None,
        MouseEvent {
            button: 0,
            kind,
            position: Point {
                x: a.content.x + rect.x + 1.,
                y: a.content.y + rect.y + a.view.line_height / 2.,
            },
            click_count: 1,
            modifiers: Modifiers(0),
            timestamp: 0.,
        },
    );
}
#[test]
fn background_reload_preserves_history_and_forward() {
    let files = tempfile::tempdir().unwrap();
    let bg = files.path().canonicalize().unwrap().join("bg.txt");
    let fg = files.path().canonicalize().unwrap().join("fg.txt");
    std::fs::write(&bg, "background\noriginal\n").unwrap();
    std::fs::write(&fg, "foreground\n".repeat(30)).unwrap();
    let mut a = app("", "Plain Text", None);
    a.workspace.watcher = Some(vel_fileio::Watcher::new().unwrap());
    open(&mut a, &bg);
    open(&mut a, &fg);
    reset_history(&mut a);
    goto(&mut a, 13);
    goto(&mut a, 20);
    back(&mut a);
    let before = (
        a.workspace.jump_history.borrow().back.len(),
        a.workspace.jump_history.borrow().forward.len(),
    );
    std::fs::write(&bg, "formatter changed background\nnew\n").unwrap();
    drive_until(&mut a, |a| {
        a.workspace
            .tabs
            .iter()
            .find(|t| t.path.as_ref() == Some(&bg))
            .is_some_and(|t| t.editor.text.to_string().starts_with("formatter"))
    });
    assert_eq!(
        (
            a.workspace.jump_history.borrow().back.len(),
            a.workspace.jump_history.borrow().forward.len()
        ),
        before
    );
    key(&mut a, "right");
    back(&mut a);
    back(&mut a);
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&fg)
    );
}
#[test]
fn lazy_background_load_never_records_selection() {
    let files = tempfile::tempdir().unwrap();
    let bg = files.path().canonicalize().unwrap().join("bg.txt");
    let fg = files.path().canonicalize().unwrap().join("fg.txt");
    std::fs::write(&bg, "background\n".repeat(80)).unwrap();
    std::fs::write(&fg, "foreground\n".repeat(80)).unwrap();
    let mut a = app("", "Plain Text", None);
    open(&mut a, &bg);
    goto(&mut a, 12);
    open(&mut a, &fg);
    let (window, docs) = a.workspace.snapshot().unwrap();
    a.workspace.restore_window(&window, &docs).unwrap();
    let bg_index = a
        .workspace
        .tabs
        .iter()
        .position(|t| t.path.as_ref() == Some(&bg))
        .unwrap();
    assert!(a.workspace.tabs[bg_index].lazy.is_some());
    // Force the lazy disk loader rather than the serialized undo-history path.
    a.workspace.tabs[bg_index].lazy.as_mut().unwrap().0.history = None;
    a.workspace.tabs[bg_index]
        .editor
        .settings
        .set(Layer::View, "large_file.load_bytes", json!(1));
    a.workspace.select(bg_index);
    assert!(a.workspace.tabs[bg_index].loading.is_some());
    let fg_index = a
        .workspace
        .tabs
        .iter()
        .position(|t| t.path.as_ref() == Some(&fg))
        .unwrap();
    a.workspace.select(fg_index);
    reset_history(&mut a);
    goto(&mut a, 13);
    goto(&mut a, 20);
    back(&mut a);
    let before = (
        a.workspace.jump_history.borrow().back.len(),
        a.workspace.jump_history.borrow().forward.len(),
    );
    drive_until(&mut a, |a| a.workspace.tabs[bg_index].loading.is_none());
    assert_eq!(
        (
            a.workspace.jump_history.borrow().back.len(),
            a.workspace.jump_history.borrow().forward.len()
        ),
        before
    );
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&fg)
    );
    a.set_window_focused(false);
    caret(&mut a, 0);
    a.set_window_focused(true);
    assert_eq!(
        (
            a.workspace.jump_history.borrow().back.len(),
            a.workspace.jump_history.borrow().forward.len()
        ),
        before
    );
}
#[test]
fn mouse_clicks_are_distinct_and_drag_is_one_jump() {
    let mut a = app(&"abcdefghij\n".repeat(30), "Plain Text", None);
    caret(&mut a, 0);
    reset_history(&mut a);
    for (i, line) in [3, 8, 13, 18].into_iter().enumerate() {
        let at = a.workspace.editor().text.line_to_byte(line);
        click(&mut a, at, MouseKind::Down);
        click(&mut a, at, MouseKind::Up);
        assert_eq!(a.workspace.jump_history.borrow().back.len(), i + 1);
    }
    for expected in [13, 8, 3, 0] {
        back(&mut a);
        assert_eq!(row(&a), expected);
    }
    reset_history(&mut a);
    click(&mut a, 22, MouseKind::Down);
    for at in [33, 44, 55] {
        click(&mut a, at, MouseKind::Drag);
    }
    click(&mut a, 55, MouseKind::Up);
    assert_eq!(a.workspace.jump_history.borrow().back.len(), 1);
    back(&mut a);
    assert_eq!(row(&a), 0);
}
#[test]
fn vintage_parsed_motions_and_jump_origins() {
    let mut a = app(&"one two three\n".repeat(101), "Plain Text", None);
    set(&mut a, "vintage_enabled", json!(true));
    set(&mut a, "vintage_start_in_command_mode", json!(true));
    key(&mut a, "escape");
    caret(&mut a, 0);
    reset_history(&mut a);
    for _ in 0..3 {
        key(&mut a, "j");
    }
    assert_eq!(row(&a), 3);
    assert!(a.workspace.jump_history.borrow().back.is_empty());
    key(&mut a, "shift+g");
    assert!(row(&a) >= 100);
    assert_eq!(a.workspace.jump_history.borrow().back.len(), 1);
    back(&mut a);
    assert_eq!(row(&a), 3);
    key(&mut a, "shift+g");
    key(&mut a, "g");
    key(&mut a, "g");
    assert_eq!(row(&a), 0);
    back(&mut a);
    assert!(row(&a) >= 100);
}
#[test]
fn history_survives_change_log_eviction_and_editing_sessions() {
    let mut a = app(&"abcdefghijklmnop\n".repeat(40), "Plain Text", None);
    caret(&mut a, 0);
    reset_history(&mut a);
    goto(&mut a, 15);
    goto(&mut a, 30);
    for _ in 0..10_050 {
        input(&mut a, "x");
    }
    assert_eq!(a.workspace.jump_history.borrow().back.len(), 2);
    back(&mut a);
    assert_eq!(row(&a), 14);
    back(&mut a);
    assert_eq!(row(&a), 0);

    reset_history(&mut a);
    goto(&mut a, 25);
    for _ in 0..5 {
        input(&mut a, "x");
        key(&mut a, "right");
    }
    assert_eq!(a.workspace.jump_history.borrow().back.len(), 1);
    back(&mut a);
    assert_eq!(row(&a), 0);
}
#[test]
fn closed_file_reopens_at_saved_line_and_column() {
    let files = tempfile::tempdir().unwrap();
    let first = files.path().canonicalize().unwrap().join("first.txt");
    let second = files.path().canonicalize().unwrap().join("second.txt");
    std::fs::write(&first, "first line\nαsecond line\nthird line\n").unwrap();
    std::fs::write(&second, "elsewhere\n").unwrap();
    let mut a = app("", "Plain Text", None);
    open(&mut a, &first);
    caret(&mut a, 16);
    reset_history(&mut a);
    open(&mut a, &second);
    let at = a
        .workspace
        .tabs
        .iter()
        .position(|t| t.path.as_ref() == Some(&first))
        .unwrap();
    a.workspace.close(at).unwrap();
    back(&mut a);
    drive_until(&mut a, |a| {
        a.workspace.tabs[a.workspace.active].loading.is_none()
    });
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&first)
    );
    assert_eq!(a.workspace.editor().caret, 16);
    forward(&mut a);
    assert_eq!(
        a.workspace.tabs[a.workspace.active].path.as_ref(),
        Some(&second)
    );
}

#[test]
fn randomized_navigation_sweep() {
    let mut a = app(&"αbcdefghijklmnop\n".repeat(80), "Plain Text", None);
    caret(&mut a, 0);
    reset_history(&mut a);
    let mut seed = 0xa871_bed9_7384_u64;
    let mut switched = 0;
    for step in 0..3000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        match seed % 10 {
            0 => goto(&mut a, (seed as usize % 80) + 1),
            1 => back(&mut a),
            2 => forward(&mut a),
            3 => input(&mut a, "x"),
            4 => key(&mut a, "left"),
            5 => key(&mut a, "right"),
            6 => key(&mut a, "up"),
            7 => key(&mut a, "down"),
            8 => named(&mut a, "left_delete", json!({})),
            _ => {
                if step % 100 == 0 {
                    named(&mut a, "new_file", json!({}));
                    input(&mut a, "fixture\n");
                } else {
                    let next = (a.workspace.active + 1) % a.workspace.tabs.len();
                    switched += usize::from(next != a.workspace.active);
                    a.workspace.select(next);
                    a.sync_active_view();
                }
            }
        }
        let e = a.workspace.editor();
        assert!(
            e.caret <= e.text.len_bytes() && e.text.is_char_boundary(e.caret),
            "step {step}"
        );
        assert!(a.workspace.jump_history.borrow().back.len() <= 128);
        assert!(a.workspace.jump_history.borrow().forward.len() <= 128);
        assert!(
            a.workspace
                .workbench
                .validate(&a.workspace.tabs.iter().map(|t| t.sheet).collect())
                .is_ok()
        );
    }
    assert!(switched > 0, "the sweep must switch real sheets");
    eprintln!(
        "3,000 navigation steps, {switched} real sheet switches; bounded stacks and Unicode/workbench invariants passed"
    );
}
