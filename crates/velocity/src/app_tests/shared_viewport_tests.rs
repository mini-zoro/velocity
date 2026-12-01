//! Scroll anchoring for shared edits, reflow and folded text.
use super::build_commands_tests::{app, caret_visible, key, named, set};
use super::viewport_geometry_tests::{park, top};
use super::*;

fn numbered_app() -> App {
    let text = (0..6000)
        .map(|row| format!("ORIGINAL {row:05} {}\n", "words ".repeat(30)))
        .collect::<String>();
    let mut a = app(&text, None);
    a.options.mode = Mode::Interactive;
    set(&mut a, "word_wrap", json!(true));
    set(&mut a, "scroll_speed", json!(0));
    a.scene();
    a
}

fn top_text(a: &mut App) -> String {
    let row = top(a);
    a.workspace.editor().text.line(row).to_string()
}

fn input(a: &mut App, text: &str) {
    a.workspace.editor_mut().text_input(TextInput::Insert {
        text: text.into(),
        replacement: None,
    });
    a.changed_state(Instant::now(), true);
    a.scene();
}

fn work(a: &App) -> usize {
    a.view.anchor_queries.get()
        + a.sheet_views
            .values()
            .map(|v| v.anchor_queries.get())
            .sum::<usize>()
}

#[test]
fn typing_and_wheel_skip_anchor_visibility_work() {
    for panes in [1, 4] {
        let mut a = numbered_app();
        set(&mut a, "word_wrap", json!(false));
        if panes == 4 {
            named(&mut a, "set_layout", json!({"preset":"grid4"}));
            for group in 1..4 {
                named(&mut a, "clone_file", json!({}));
                named(&mut a, "move_to_group", json!({"group":group}));
            }
        }
        input(&mut a, "warm");
        a.scene();
        let before = work(&a);
        for _ in 0..20 {
            input(&mut a, "x");
        }
        for _ in 0..20 {
            a.handle_scroll_event(
                None,
                ScrollEvent {
                    position: Point {
                        x: a.content.x + 200.,
                        y: a.content.y + 100.,
                    },
                    delta_x: 0.,
                    delta_y: -1.,
                    precise: false,
                    phase: 0,
                    momentum_phase: 0,
                    modifiers: Modifiers(0),
                    timestamp: 0.,
                },
            );
            a.scene();
        }
        assert_eq!(
            work(&a),
            before,
            "{panes} panes: ordinary input/scroll must not capture or measure caret visibility"
        );
        a.resize_views(
            Size {
                width: 1000.,
                height: 800.,
            },
            1.,
        );
        a.scene();
        assert!(work(&a) > before);
    }
}

#[test]
fn shared_edits_anchor_parked_and_focused_receivers() {
    for focused in [false, true] {
        let mut a = numbered_app();
        named(&mut a, "set_layout", json!({"preset":"columns2"}));
        let receiver = a.workspace.active;
        let receiver_sheet = a.workspace.tabs[receiver].sheet;
        park(&mut a, 4000);
        let expected = top_text(&mut a);
        named(&mut a, "clone_file", json!({}));
        named(&mut a, "move_to_group", json!({"group":1}));
        a.scene();
        let writer = a.workspace.active;
        if focused {
            named(&mut a, "focus_group", json!({"group":0}));
            a.scene();
            // A previously revealed caret still must not follow a remote edit at BOF.
            named(&mut a, "show_at_center", json!({}));
            a.scene();
        }
        let expected = if focused { top_text(&mut a) } else { expected };
        a.workspace.tabs[writer].editor.set_caret(0, false);
        if focused {
            a.workspace.tabs[writer]
                .editor
                .run("insert", &json!({"characters":"INSERTED\n".repeat(1000)}))
                .unwrap();
            // Same shared post-event adapter as background buffer notifications.
            a.changed_state(Instant::now(), false);
        } else {
            named(&mut a, "move_to", json!({"to":"bof"}));
            input(&mut a, &"INSERTED\n".repeat(1000));
            assert!(caret_visible(&a));
        }
        a.scene();
        let (view, editor) = if focused {
            (&mut a.view, &a.workspace.tabs[receiver].editor)
        } else {
            (
                a.sheet_views.get_mut(&receiver_sheet).unwrap(),
                &a.workspace.tabs[receiver].editor,
            )
        };
        let at = view.text_scroll_anchor(editor).byte;
        let actual = editor.text.line(editor.text.byte_to_line(at)).to_string();
        assert_eq!(actual, expected, "focused={focused}");
        // A later wheel position becomes the new anchor, not the old reading mark.
        if focused {
            a.view
                .scroll(a.workspace.editor(), 0., a.view.line_height * 9.);
            a.scene();
            let now = top_text(&mut a);
            a.workspace.tabs[writer].editor.set_caret(0, false);
            a.workspace.tabs[writer]
                .editor
                .run("insert", &json!({"characters":"AGAIN\n".repeat(1000)}))
                .unwrap();
            a.changed_state(Instant::now(), false);
            a.scene();
            assert_eq!(top_text(&mut a), now);
        }
    }
}

#[test]
fn long_line_paint_anchors_remote_edits() {
    let text = (0..120)
        .map(|row| {
            format!(
                "ORIGINAL {row:04} {}\n",
                "x".repeat(crate::large::LONG_LINE + 100)
            )
        })
        .collect::<String>();
    let mut a = app(&text, None);
    a.options.mode = Mode::Interactive;
    set(&mut a, "word_wrap", json!(false));
    set(&mut a, "scroll_speed", json!(0));
    named(&mut a, "set_layout", json!({"preset":"columns2"}));
    let at = a.workspace.editor().text.line_to_byte(80);
    a.workspace.editor_mut().set_caret(at, false);
    named(&mut a, "show_at_center", json!({}));
    a.scene();
    let receiver = a.workspace.active;
    let sheet = a.workspace.tabs[receiver].sheet;
    let expected = top_text(&mut a);
    named(&mut a, "clone_file", json!({}));
    named(&mut a, "move_to_group", json!({"group":1}));
    named(&mut a, "move_to", json!({"to":"bof"}));
    input(&mut a, &"INSERTED\n".repeat(1000));
    let view = a.sheet_views.get_mut(&sheet).unwrap();
    let editor = &a.workspace.tabs[receiver].editor;
    let anchor = view.text_scroll_anchor(editor);
    assert_eq!(
        editor
            .text
            .line(editor.text.byte_to_line(anchor.byte))
            .to_string(),
        expected
    );
    assert!(caret_visible(&a));
}

fn fold_above(a: &mut App) {
    // Even an explicit selection fold waits for the normal syntax publication.
    let deadline = Instant::now() + crate::test_timing::HANG_GUARD;
    loop {
        a.workspace.editor_mut().poll_language();
        if a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .is_some_and(|l| l.analysis.is_some())
        {
            break;
        }
        assert!(Instant::now() < deadline, "syntax publication timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    let start = a.workspace.editor().text.line_to_byte(50);
    let end = a.workspace.editor().text.line_to_byte(3000);
    a.workspace
        .editor_mut()
        .set_selection(vel_buffer::Selection::from_regions([
            vel_buffer::Region::new(start, end),
        ]));
    named(a, "fold", json!({}));
    assert!(!a.workspace.editor().folded().is_empty());
    a.scene();
}

#[test]
fn unfold_above_preserves_visible_text() {
    let mut a = numbered_app();
    fold_above(&mut a);
    park(&mut a, 4000);
    let expected = top_text(&mut a);
    let old = a.view.scroll_y;
    named(&mut a, "unfold_all", json!({}));
    a.scene();
    assert!(a.workspace.editor().folded().is_empty());
    assert_eq!(top_text(&mut a), expected);
    assert!(a.view.scroll_y > old);
    assert!(caret_visible(&a));
    named(&mut a, "unfold_all", json!({}));
    a.scene();
    assert_eq!(top_text(&mut a), expected);
}

#[test]
fn reflow_finishes_animation_at_text_destination() {
    for change in ["resize", "sidebar", "wrap", "font", "folds"] {
        let mut a = numbered_app();
        if change == "folds" {
            fold_above(&mut a);
        }
        park(&mut a, 4000);
        set(&mut a, "scroll_speed", json!(0.1));
        assert!(key(&mut a, "pagedown"));
        assert!(a.view.scrolling());
        a.view.advance_scroll(
            a.workspace.editor(),
            Instant::now() + Duration::from_millis(40),
        );
        let caret = a.workspace.editor().caret;
        match change {
            "resize" => a.resize_views(
                Size {
                    width: 700.,
                    height: 800.,
                },
                1.,
            ),
            "sidebar" => named(&mut a, "toggle_side_bar", json!({})),
            "wrap" => set(&mut a, "word_wrap", json!(false)),
            "font" => named(&mut a, "increase_font_size", json!({})),
            "folds" => named(&mut a, "unfold_all", json!({})),
            _ => unreachable!(),
        }
        a.scene();
        assert!(!a.view.scrolling(), "{change}");
        assert!(caret_visible(&a), "{change}");
        assert_eq!(a.workspace.editor().caret, caret);
        let settled = (a.view.scroll_x, a.view.scroll_y);
        a.view.advance_scroll(
            a.workspace.editor(),
            Instant::now() + Duration::from_secs(3),
        );
        assert_eq!((a.view.scroll_x, a.view.scroll_y), settled);
        let r = a.view.rect_at(a.workspace.editor(), caret);
        assert_eq!(
            a.view.hit_test(
                a.workspace.editor(),
                Point {
                    x: r.x + 0.1,
                    y: r.y + r.height / 2.
                }
            ),
            caret
        );
    }
}

fn receiver_top(a: &mut App, receiver: usize) -> (usize, usize) {
    let sheet = a.workspace.tabs[receiver].sheet;
    let e = &a.workspace.tabs[receiver].editor;
    let view = a.sheet_views.get_mut(&sheet).unwrap();
    // The frame already configured this pane under the shared document owner.
    // Read its public layout directly: applying a view to the inactive shadow
    // editor here would manufacture a new buffer identity outside the UI path.
    let layout = e.layout.borrow();
    let byte = layout.offset(
        &e.text,
        (view.scroll_y / view.line_height + 1e-8).floor() as usize,
        view.scroll_x / view.cell,
    );
    (e.text.byte_to_line(byte), byte)
}

fn two_panes(lines: usize, wrap: bool, hidden: bool) -> (App, usize, usize) {
    let text = (0..lines)
        .map(|row| {
            format!(
                "{row:05}#0 {}\n",
                (1..32)
                    .map(|n| format!("{row:05}#{n} "))
                    .collect::<String>()
            )
        })
        .collect::<String>();
    let mut a = app(&text, None);
    a.options.mode = Mode::Interactive;
    set(&mut a, "word_wrap", json!(wrap));
    set(&mut a, "scroll_speed", json!(0));
    named(&mut a, "set_layout", json!({"preset":"columns2"}));
    park(&mut a, if hidden { 4002 } else { 5000 });
    if hidden {
        let at = a.workspace.editor().text.line_to_byte(4001);
        a.workspace.editor_mut().set_caret(at, false);
        if wrap {
            a.view
                .scroll(a.workspace.editor(), 0., a.view.line_height * 3.);
        }
        a.scene();
        assert!(!caret_visible(&a));
    }
    let anchor = a.view.text_scroll_anchor(a.workspace.editor()).byte;
    let receiver = a.workspace.active;
    named(&mut a, "clone_file", json!({}));
    named(&mut a, "move_to_group", json!({"group":1}));
    a.scene();
    (a, receiver, anchor)
}

#[test]
fn remote_edit_and_geometry_use_pre_edit_coordinates() {
    for wrap in [false, true] {
        for change in ["gutter", "sidebar", "resize", "font"] {
            for hidden in [false, true] {
                let (mut a, receiver, anchor) = two_panes(9990, wrap, hidden);
                a.workspace.editor_mut().set_caret(0, false);
                let inserted = "INSERTED\n".repeat(100);
                // Actual editor input and shared-view notification, intentionally
                // no frame before the following geometry change.
                a.workspace.editor_mut().text_input(TextInput::Insert {
                    text: inserted.clone(),
                    replacement: None,
                });
                a.changed_state(Instant::now(), true);
                match change {
                    "sidebar" => named(&mut a, "toggle_side_bar", json!({})),
                    "resize" => a.resize_views(
                        Size {
                            width: 1100.,
                            height: 700.,
                        },
                        1.,
                    ),
                    "font" => {
                        assert!(key(&mut a, "super+="));
                    }
                    _ => {}
                }
                a.scene();
                let (_, actual) = receiver_top(&mut a, receiver);
                let e = &a.workspace.tabs[receiver].editor;
                let layout = e.layout.borrow();
                assert_eq!(
                    layout.visual_at(&e.text, actual).0,
                    layout.visual_at(&e.text, anchor + inserted.len()).0,
                    "wrap={wrap}, change={change}, hidden={hidden}: {}",
                    e.text.line(e.text.byte_to_line(actual))
                );
            }
        }
    }
}

#[test]
fn undo_swallowed_viewport_restores_exact_reading_position() {
    for wrap in [false, true] {
        for all in [false, true] {
            for resize in [false, true] {
                let (mut a, receiver, anchor) = two_panes(6000, wrap, false);
                let start = if all {
                    0
                } else {
                    a.workspace.editor().text.line_to_byte(10)
                };
                let end = a.workspace.editor().text.len_bytes();
                a.workspace
                    .editor_mut()
                    .set_selection(vel_buffer::Selection::from_regions([
                        vel_buffer::Region::new(start, end),
                    ]));
                named(&mut a, "right_delete", json!({}));
                a.scene();
                let collapsed = receiver_top(&mut a, receiver).0;
                assert!(collapsed <= 10);
                if resize {
                    // Repeated resize must not revive the unreachable canonical anchor.
                    a.resize_views(
                        Size {
                            width: 1050.,
                            height: 710.,
                        },
                        1.,
                    );
                    a.scene();
                }
                named(&mut a, "undo", json!({}));
                a.scene();
                let (row, actual) = receiver_top(&mut a, receiver);
                let expected = a.workspace.tabs[receiver].editor.text.byte_to_line(anchor);
                assert!(
                    row.abs_diff(expected) <= 1,
                    "wrap={wrap} all={all}: {row} expected {expected}, byte={actual}"
                );
                a.resize_views(
                    Size {
                        width: 1000.,
                        height: 700.,
                    },
                    1.,
                );
                a.scene();
                assert!(receiver_top(&mut a, receiver).0.abs_diff(expected) <= 1);
                named(&mut a, "redo", json!({}));
                a.scene();
                assert!(receiver_top(&mut a, receiver).0 <= 10);
                named(&mut a, "undo", json!({}));
                a.scene();
                assert!(receiver_top(&mut a, receiver).0.abs_diff(expected) <= 1);
            }
        }
    }
}

#[test]
fn deletion_bookmarks_do_not_capture_without_reflow() {
    let (mut a, receiver, anchor) = two_panes(6000, false, false);
    let before = work(&a);
    a.workspace
        .editor_mut()
        .set_selection(vel_buffer::Selection::from_regions([
            vel_buffer::Region::new(anchor, anchor + 5),
        ]));
    named(&mut a, "right_delete", json!({}));
    a.scene();
    assert_eq!(
        work(&a),
        before,
        "a parked pane's deletion bookmark must not capture visibility or shape an old layout"
    );
    assert_eq!(receiver_top(&mut a, receiver).0, 5000);
    named(&mut a, "undo", json!({}));
    a.scene();
    assert_eq!(receiver_top(&mut a, receiver).0, 5000);
    assert_eq!(work(&a), before);
}

#[test]
fn offscreen_reflow_uses_old_row_bounds() {
    for wrap in [false, true] {
        let (mut a, receiver, anchor) = two_panes(9990, wrap, false);
        named(&mut a, "focus_group", json!({"group":0}));
        let caret = a.workspace.editor().text.line_to_byte(9000);
        a.workspace.editor_mut().set_caret(caret, false);
        a.scene();
        assert!(!caret_visible(&a));
        named(&mut a, "focus_group", json!({"group":1}));
        a.scene();
        let sheet = a.workspace.tabs[receiver].sheet;
        let before = a.sheet_views[&sheet].anchor_queries.get();
        a.workspace.editor_mut().set_caret(0, false);
        let inserted = "INSERTED\n".repeat(100);
        a.workspace.editor_mut().text_input(TextInput::Insert {
            text: inserted.clone(),
            replacement: None,
        });
        a.changed_state(Instant::now(), true);
        a.scene();
        let (_, actual) = receiver_top(&mut a, receiver);
        let e = &a.workspace.tabs[receiver].editor;
        let layout = e.layout.borrow();
        assert_eq!(
            layout.visual_at(&e.text, actual).0,
            layout.visual_at(&e.text, anchor + inserted.len()).0
        );
        assert_eq!(
            a.sheet_views[&sheet].anchor_queries.get(),
            before,
            "offscreen carets need no old-layout capture, wrap={wrap}"
        );
    }
}
