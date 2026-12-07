//! The scene can paint more than once before a worker result is ready.
use super::worker;
use crate::{editor::Editor, view::View};
use vel_buffer::{Buffer, EditKind, Region, Selection};
use vel_color_scheme::ColorScheme;
use vel_config::{json, settings::Layer};
use vel_platform::{Command, Rect, Size, TextInput, Utf16Range};
use vel_text::Text;

fn fixture() -> (Editor, View, impl Fn()) {
    document_fixture("anchor\n")
}

fn document_fixture(text: &str) -> (Editor, View, impl Fn()) {
    let editor = Editor::new(Text::from(text));
    let view = View::new(
        Size {
            width: 640.,
            height: 400.,
        },
        8.,
        18.,
    );
    let (staged, jobs) = vel_mailbox::channel();
    let (forward, incoming) = vel_mailbox::channel();
    let (outgoing, results) = vel_mailbox::channel();
    let (deliver, published) = vel_mailbox::channel();
    editor.annotations.borrow_mut().tx = Some(staged);
    editor.annotations.borrow_mut().rx = Some(published);
    std::thread::spawn(move || worker(incoming, outgoing));
    // Forward jobs to the real worker only when the test allows a new publication.
    (editor, view, move || {
        forward.send(jobs.try_recv().expect("staged job")).unwrap();
        deliver
            .send(
                results
                    .recv_timeout(crate::test_timing::HANG_GUARD)
                    .unwrap(),
            )
            .unwrap();
    })
}

fn insert(e: &mut Editor, text: &str) {
    e.text_input(TextInput::Insert {
        text: text.into(),
        replacement: None,
    });
}

fn mark(e: &mut Editor, text: &str) {
    e.text_input(TextInput::Marked {
        text: text.into(),
        selected: Utf16Range::new(text.encode_utf16().count(), 0),
        replacement: None,
    });
}

fn markers(e: &Editor, v: &mut View) -> Vec<Rect> {
    let scene = v.scene(e);
    let scheme = ColorScheme::velocity_dark();
    let colors = ["line_diff_added", "line_diff_modified", "line_diff_deleted"]
        .map(|key| crate::view::color(&scheme, key));
    let gutter = v.gutter(e);
    scene.layers[0]
        .rects
        .iter()
        .filter(|r| r.rect.x < gutter && colors.contains(&r.color))
        .map(|r| r.rect)
        .collect()
}

fn added_rows(e: &mut Editor, v: &mut View, publish: &impl Fn()) -> Vec<Rect> {
    insert(e, "# memo\n\n");
    e.set_caret("# memo".len(), false);
    assert!(markers(e, v).is_empty());
    publish();
    let settled = markers(e, v);
    assert_eq!(settled.len(), 2);
    settled
}

#[test]
fn gutter_does_not_blink_while_same_line_edits_await_publication() {
    let (mut e, mut v, publish) = fixture();
    let added = added_rows(&mut e, &mut v, &publish);
    e.set_caret(2, false);
    for input in [
        None,
        None,
        Some(Command::DeleteBackward),
        Some(Command::DeleteForward),
    ] {
        match input {
            Some(command) => e.command(command),
            None => insert(&mut e, "x"),
        }
        assert_eq!(markers(&e, &mut v), added, "first pending scene");
        assert_eq!(markers(&e, &mut v), added, "another pending scene");
    }
    let annotations = e.annotations.borrow();
    assert!(
        annotations
            .exact(e.buffer.id(), e.buffer.change_id())
            .is_none()
    );
    drop(annotations);
    e.annotation_command("revert_hunk", &json!({})).unwrap();
    assert_eq!(e.actions.last().unwrap().0, "wait_for_diff_command");
    publish();
    assert_eq!(markers(&e, &mut v), added, "latest exact scene");
}

fn marked_rows(e: &Editor, v: &mut View) -> Vec<usize> {
    markers(e, v)
        .iter()
        .map(|marker| ((marker.y - v.tab_height - 4.) / v.line_height).round() as usize)
        .collect()
}

fn replace_document(e: &mut Editor, text: &str) {
    e.set_selection(Selection::from(Region::new(0, e.text.len_bytes())));
    insert(e, text);
}

#[test]
fn gutter_only_projects_surviving_rows_during_a_split_or_join() {
    const SAVED: &str = "top seed\nsplit target\njoin target\nanchor\nbottom seed\ntail\n";
    const MODIFIED: &str = "top marked\nsplit target\njoin target\nanchor\nbottom marked\ntail\n";
    let cases: [(Command, &str, &[usize], &[usize]); 7] = [
        (Command::Newline, " target", &[0, 5], &[0, 1, 2, 5]),
        (Command::DeleteBackward, "join target", &[0, 3], &[0, 1, 3]),
        (Command::DeleteForward, "\njoin target", &[0, 3], &[0, 1, 3]),
        (Command::Newline, " marked", &[5], &[0, 1, 5]),
        (Command::DeleteForward, "\nsplit target", &[3], &[0, 3]),
        (Command::Newline, "top marked", &[1, 5], &[0, 1, 5]),
        (Command::Newline, "\nsplit target", &[0, 5], &[0, 1, 5]),
    ];
    for (command, at, pending, exact) in cases {
        let (mut e, mut v, publish) = document_fixture(SAVED);
        replace_document(&mut e, MODIFIED);
        assert!(marked_rows(&e, &mut v).is_empty());
        publish();
        assert_eq!(marked_rows(&e, &mut v), [0, 4]);
        e.set_caret(MODIFIED.find(at).unwrap(), false);
        e.command(command);
        for _ in 0..2 {
            assert_eq!(marked_rows(&e, &mut v), pending, "{command:?} at {at:?}");
        }
        assert!(
            e.annotations
                .borrow()
                .exact(e.buffer.id(), e.buffer.change_id())
                .is_none()
        );
        publish();
        assert_eq!(marked_rows(&e, &mut v), exact, "{command:?} at {at:?}");
    }
}

#[test]
fn gutter_drops_a_removed_row_and_keeps_the_shifted_survivor() {
    let (mut e, mut v, publish) = fixture();
    added_rows(&mut e, &mut v, &publish);
    e.set_selection(Selection::from(Region::new(0, "# memo\n".len())));
    e.command(Command::DeleteForward);
    assert_eq!(e.text.to_string(), "\nanchor\n");
    assert_eq!(marked_rows(&e, &mut v), [0]);
    // Remove that survivor while the previous deletion is still pending.
    e.command(Command::DeleteForward);
    assert!(marked_rows(&e, &mut v).is_empty());
    publish();
    assert!(marked_rows(&e, &mut v).is_empty());
    assert!(
        e.annotations
            .borrow()
            .exact(e.buffer.id(), e.buffer.change_id())
            .unwrap()
            .hunks
            .is_empty()
    );
}

#[test]
fn gutter_projects_deletion_marks_only_at_surviving_boundaries() {
    let (mut e, mut v, publish) = document_fixture("top\nremoved\nleft\nremoved too\nright\nend\n");
    let modified = "top\nleft\nright\nend\n";
    replace_document(&mut e, modified);
    assert!(markers(&e, &mut v).is_empty());
    publish();
    assert_eq!(marked_rows(&e, &mut v), [1, 2]);
    e.set_caret(modified.find("left").unwrap(), false);
    e.command(Command::Newline);
    // Both lines still exist, but only the left/right boundary survives the split.
    assert_eq!(marked_rows(&e, &mut v), [3]);
    assert_eq!(markers(&e, &mut v)[0].height, 2.);
    publish();
    assert!(!markers(&e, &mut v).is_empty());
}

#[test]
fn gutter_remains_during_same_line_preedit_and_commit() {
    let (mut e, mut v, publish) = fixture();
    let added = added_rows(&mut e, &mut v, &publish);
    let before = e.buffer.change_id();
    for text in ["n", "ni"] {
        mark(&mut e, text);
        assert_eq!(markers(&e, &mut v), added, "preedit {text}");
        assert_eq!(e.buffer.change_id(), before);
    }
    e.text_input(TextInput::Discard);
    assert_eq!(markers(&e, &mut v), added);

    mark(&mut e, "ni");
    insert(&mut e, "\u{4f60}");
    assert!(e.marked.is_none());
    assert_ne!(e.buffer.change_id(), before);
    assert_eq!(markers(&e, &mut v), added, "pending IME commit");
    publish();
    assert_eq!(markers(&e, &mut v), added, "settled IME commit");
}

#[test]
fn gutter_hides_during_unsafe_committed_edits() {
    for edits in [
        vec![(0..0, "\n\n".into())],
        // Move a separator: total line count does not change.
        vec![(0..0, "\n".into()), (6..7, String::new())],
    ] {
        let (mut e, mut v, publish) = fixture();
        added_rows(&mut e, &mut v, &publish);
        e.apply_edits(edits, None, EditKind::Other);
        e.sync();
        assert!(markers(&e, &mut v).is_empty());
        insert(&mut e, "x");
        assert!(markers(&e, &mut v).is_empty(), "unmapped rows stay invalid");
    }
}

#[test]
fn gutter_hides_during_unsafe_preedit_even_when_line_count_matches() {
    let (mut e, mut v, publish) = fixture();
    let added = added_rows(&mut e, &mut v, &publish);
    e.set_selection(Selection::from(Region::new(0, 7)));
    mark(&mut e, "m\noved");
    assert_eq!(e.text.len_lines(), e.buffer.text().len_lines());
    assert!(markers(&e, &mut v).is_empty());
    e.text_input(TextInput::Discard);
    assert_eq!(markers(&e, &mut v), added);
}

#[test]
fn gutter_invalidates_on_disable_reference_change_and_buffer_reset() {
    let resets: [fn(&mut Editor); 3] = [
        |e| e.settings.set(Layer::View, "mini_diff", json!(false)),
        |e| e.annotations.borrow_mut().refresh_reference(),
        |e| {
            e.buffer = Buffer::new(e.text.clone());
            e.id = e.buffer.new_view();
            e.sync();
        },
    ];
    for reset in resets {
        let (mut e, mut v, publish) = fixture();
        let added = added_rows(&mut e, &mut v, &publish);
        insert(&mut e, "x");
        assert_eq!(markers(&e, &mut v), added);
        reset(&mut e);
        assert!(markers(&e, &mut v).is_empty());
    }
}

#[test]
fn gutter_pending_projection_is_replaced_by_an_authoritative_empty_diff() {
    let (mut e, mut v, publish) = fixture();
    insert(&mut e, "x");
    assert!(markers(&e, &mut v).is_empty());
    publish();
    let modified = markers(&e, &mut v);
    assert_eq!(modified.len(), 1);

    e.set_selection(Selection::from(Region::new(0, 1)));
    e.run("left_delete", &json!({})).unwrap();
    assert_eq!(e.text, "anchor\n");
    assert_eq!(markers(&e, &mut v), modified, "pending clean result");
    publish();
    assert!(markers(&e, &mut v).is_empty(), "clean publication");
    insert(&mut e, "y");
    assert!(markers(&e, &mut v).is_empty(), "old marker must not return");
}
