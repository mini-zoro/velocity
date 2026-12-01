//! Jump history across key dispatch, input and document changes.
#[path = "navigation_command_tests.rs"]
mod navigation_commands;
use super::editor_input_tests::{app, input, key, named, set};
use super::*;
use vel_buffer::{Region, Selection};

fn reset_history(a: &mut App) {
    *a.workspace.jump_history.borrow_mut() = Default::default();
    a.workspace.observe_navigation();
}
fn caret(a: &mut App, point: usize) {
    a.workspace.editor_mut().set_caret(point, false);
}
fn back(a: &mut App) {
    key(a, "ctrl+-");
}
fn forward(a: &mut App) {
    key(a, "ctrl+shift+-");
}
pub(super) fn drive_until(a: &mut App, condition: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    loop {
        a.workspace.poll();
        let viewport = a.viewport();
        a.panels.poll(&mut a.workspace, viewport);
        if condition(a) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{} / {:?}",
            a.panels.message,
            a.workspace.messages
        );
        std::thread::park_timeout(Duration::from_millis(1));
    }
}

#[test]
fn history_goto_find_click_and_command_runs() {
    let mut a = app("one\nneedle\nthree\nfour\n", "Rust", None);
    caret(&mut a, 0);
    reset_history(&mut a);
    named(&mut a, "goto_line", json!({}));
    input(&mut a, "3");
    key(&mut a, "enter");
    assert_eq!(a.workspace.editor().caret, 11);
    back(&mut a);
    assert_eq!(a.workspace.editor().caret, 0);
    forward(&mut a);
    assert_eq!(a.workspace.editor().caret, 11);

    named(&mut a, "show_panel", json!({"panel":"find"}));
    input(&mut a, "needle");
    drive_until(&mut a, |a| a.workspace.editor().selection() == (4..10));
    named(&mut a, "hide_panel", json!({}));
    back(&mut a);
    assert_eq!(a.workspace.editor().caret, 11);
    forward(&mut a);
    assert_eq!(a.workspace.editor().selection(), 4..10);

    a.content = a.panels.layout(a.window_size);
    a.view.size = Size {
        width: a.content.width,
        height: a.content.height,
    };
    a.view.scene(a.workspace.editor());
    let rect = a.view.rect_at(a.workspace.editor(), 16);
    a.handle_mouse_event(
        None,
        MouseEvent {
            button: 0,
            kind: MouseKind::Down,
            position: Point {
                x: a.content.x + rect.x + 1.,
                y: a.content.y + rect.y + a.view.line_height / 2.,
            },
            click_count: 1,
            modifiers: Modifiers(0),
            timestamp: 0.,
        },
    );
    assert_eq!(a.workspace.editor().caret, 16);
    back(&mut a);
    assert_eq!(a.workspace.editor().selection(), 4..10);

    caret(&mut a, 0);
    reset_history(&mut a);
    for _ in 0..3 {
        key(&mut a, "right");
    }
    assert_eq!(a.workspace.jump_history.borrow().back.len(), 1);
    back(&mut a);
    assert_eq!(a.workspace.editor().caret, 0);
    forward(&mut a);
    assert_eq!(a.workspace.editor().caret, 3);
}

#[test]
fn history_tab_switch_edit_mapping_closed_view_and_primary() {
    let mut a = app("αbcd\n", "Rust", None);
    caret(&mut a, 4);
    let first = a.workspace.tabs[a.workspace.active].sheet;
    named(&mut a, "new_file", json!({}));
    input(&mut a, "second");
    let second = a.workspace.tabs[a.workspace.active].sheet;
    a.workspace.select(a.workspace.sheet_index(first).unwrap());
    caret(&mut a, 4);
    reset_history(&mut a);
    a.content = a.panels.layout(a.window_size);
    a.tab_hits = vec![(
        second,
        vel_platform::Rect {
            x: 100.,
            y: 0.,
            width: 100.,
            height: 24.,
        },
    )];
    a.handle_mouse_event(
        None,
        MouseEvent {
            button: 0,
            kind: MouseKind::Down,
            position: Point { x: 120., y: 10. },
            click_count: 1,
            modifiers: Modifiers(0),
            timestamp: 0.,
        },
    );
    assert_eq!(a.workspace.tabs[a.workspace.active].sheet, second);
    back(&mut a);
    assert_eq!(a.workspace.tabs[a.workspace.active].sheet, first);
    assert_eq!(a.workspace.editor().caret, 4);

    caret(&mut a, 0);
    input(&mut a, "XYZ");
    let records = a.workspace.jump_history.borrow().back.len();
    back(&mut a);
    assert_eq!(
        a.workspace.jump_history.borrow().back.len() + 1,
        records,
        "typing adds no consumable origin"
    );
    assert_eq!(a.workspace.editor().caret, 7);
    forward(&mut a);
    assert_eq!(a.workspace.editor().caret, 3);

    caret(&mut a, 0);
    reset_history(&mut a);
    caret(&mut a, 8);
    named(&mut a, "left_delete", json!({}));
    back(&mut a);
    assert!(
        a.workspace
            .editor()
            .text
            .is_char_boundary(a.workspace.editor().caret)
    );
    assert!(a.workspace.editor().caret <= a.workspace.editor().text.len_bytes());

    a.workspace.select(a.workspace.sheet_index(second).unwrap());
    named(&mut a, "close_file", json!({"force":true}));
    back(&mut a);
    assert_eq!(a.workspace.tabs[a.workspace.active].sheet, first);
    assert!(a.workspace.tabs.iter().all(|t| t.sheet != second));

    let selection = Selection::from_regions([Region::caret(7), Region::new(3, 1)]);
    a.workspace.editor_mut().set_selection(selection.clone());
    reset_history(&mut a);
    key(&mut a, "right");
    back(&mut a);
    assert_eq!(
        a.workspace
            .editor()
            .buffer
            .view(a.workspace.editor().id)
            .sel(),
        &selection,
        "jump history preserves bounded multi-caret selections"
    );
}

#[test]
fn cancel_goto_and_focused_input_do_not_add_document_jumps() {
    let mut a = app("first\nsecond\nthird\n", "Rust", None);
    caret(&mut a, 0);
    reset_history(&mut a);
    named(&mut a, "goto_line", json!({}));
    input(&mut a, "3");
    a.workspace.editor_mut().sync(); // Native idle/paint adapter access must not record a preview.
    let viewport = a.viewport();
    a.panels.poll(&mut a.workspace, viewport);
    assert!(a.workspace.jump_history.borrow().back.is_empty());
    key(&mut a, "escape");
    assert_eq!(a.workspace.editor().caret, 0);
    assert!(a.workspace.jump_history.borrow().back.is_empty());
    named(
        &mut a,
        "show_input_panel",
        json!({"caption":"Fixture", "initial_text":""}),
    );
    input(&mut a, "a long input");
    key(&mut a, "left");
    key(&mut a, "escape");
    assert_eq!(a.workspace.editor().caret, 0);
    assert!(a.workspace.jump_history.borrow().back.is_empty());
}

#[test]
#[ignore = "headless timing; run explicitly with --ignored --nocapture"]
fn jump_history_10000_caret_timing() {
    let mut a = app(&"x\n".repeat(10000), "Plain text", None);
    let selection = Selection::from_regions((0..10000).map(|row| Region::caret(row * 2)));
    a.workspace.editor_mut().set_selection(selection);
    reset_history(&mut a);
    let mut samples = Vec::new();
    for _ in 0..21 {
        let start = Instant::now();
        for _ in 0..1000 {
            a.workspace.editor().observe_navigation("insert");
        }
        samples.push(start.elapsed().as_nanos() as f64 / 1000.);
    }
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "10,000-caret jump observer median {:.1} ns/hook (no caret scan)",
        samples[10]
    );
    let start = Instant::now();
    input(&mut a, "y");
    eprintln!(
        "10,000-caret insert with history {:.3} ms",
        start.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(
        a.workspace
            .editor()
            .buffer
            .view(a.workspace.editor().id)
            .sel()
            .len(),
        10000
    );
}
