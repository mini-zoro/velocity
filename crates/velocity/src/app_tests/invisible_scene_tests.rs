use super::sidebar_project_tests::{app, key, sessions};
use super::*;

#[test]
fn invisible_cells_and_caret() {
    let mut a = app("a\u{200b}b\u{202e}c\u{1}", None, sessions());
    a.view.apply_style(a.workspace.editor());
    let before = a.view.rect_at(a.workspace.editor(), 1);
    let normal = a.view.rect_at(a.workspace.editor(), 4).x;
    for (key, value) in [
        ("draw_unicode_white_space", json!("all")),
        ("draw_unicode_bidi", json!(true)),
        ("draw_control_characters", json!(true)),
    ] {
        a.workspace
            .editor_mut()
            .settings
            .set(Layer::View, key, value);
    }
    let scene = a.view.scene(a.workspace.editor());
    let after = a.view.rect_at(a.workspace.editor(), 4);
    assert!(after.x > normal + a.view.cell * 4.);
    let hit = |fraction| Point {
        x: before.x + (after.x - before.x) * fraction,
        y: after.y + 2.,
    };
    assert_eq!(a.view.hit_test(a.workspace.editor(), hit(0.49)), 1);
    assert_eq!(a.view.hit_test(a.workspace.editor(), hit(0.51)), 4);
    let runs: Vec<_> = scene
        .layers
        .iter()
        .flat_map(|layer| &layer.text)
        .map(|run| run.text.as_str())
        .collect();
    for label in ["<0x200b>", "<0x202e>", "<0x01>"] {
        assert!(runs.contains(&label), "{runs:?}");
    }
    for expected in [1, 4, 5, 8, 9, 10] {
        key(&mut a, "right");
        assert_eq!(a.workspace.editor().caret, expected);
    }
}

#[test]
fn multicaret_invisible_wrap_preserves_segments_and_gaps() {
    let line = "aa\u{200b} b\tcc ddd\u{a0}eee fff";
    let mut a = app(&format!("{line}\n").repeat(12), None, sessions());
    for (key, value) in [
        ("word_wrap", json!(true)),
        ("wrap_width", json!(13)),
        ("draw_unicode_white_space", json!("all")),
    ] {
        a.workspace
            .editor_mut()
            .settings
            .set(Layer::View, key, value);
    }
    let editor = a.workspace.editor_mut();
    let selection = vel_buffer::Selection::from_regions(
        (0..12).map(|row| vel_buffer::Region::caret(editor.text.line_to_byte(row) + line.len())),
    );
    editor.set_selection(selection);
    a.view.apply_style(a.workspace.editor());
    for characters in ["x", "y", "\u{200b}", "z ", "\u{202f}", "rst", "\u{301}"]
        .into_iter()
        .cycle()
        .take(49)
    {
        a.run_named(None, "insert", &json!({"characters":characters}));
        a.view.apply_style(a.workspace.editor());
        let editor = a.workspace.editor();
        let options = crate::view::motion_layout_options(editor);
        let mut reference = crate::layout::Layout::default();
        reference.set_invisibles(vel_render::invisibles::Invisible {
            whitespace: vel_render::invisibles::WhiteSpace::All,
            ..Default::default()
        });
        reference.configure(
            &editor.text,
            (editor.buffer.id(), editor.buffer.change_id()),
            options,
            &[],
        );
        let layout = editor.layout.borrow();
        assert!(layout.wrapped());
        assert_eq!(layout.total(), reference.total());
        for visual in 0..layout.total() {
            let (row, segment) = layout.locate(visual);
            assert_eq!((row, segment), reference.locate(visual));
            assert_eq!(
                layout.segment(&editor.text, row, segment),
                reference.segment(&editor.text, row, segment)
            );
            let text = editor.text.line(row).to_string();
            assert_eq!(
                layout.invisible_gaps(row, &text, 0, 0),
                reference.invisible_gaps(row, &text, 0, 0)
            );
            if row < 12 {
                assert!(layout.invisible_gaps(row, &text, 0, 0).is_some());
            }
        }
    }
}
