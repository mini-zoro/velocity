use super::editor_input_tests::{app, input};
use super::encoding_commands_tests::drive;
use super::*;

#[test]
fn pure_insert_minimap_width_is_refreshed_by_next_publication() {
    let mut a = app("let x = 1;\n", "Rust", None);
    drive(&mut a, |a| {
        a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .is_some_and(|language| !language.minimap.is_empty())
    });
    a.workspace.editor_mut().set_caret(10, false);
    input(&mut a, " addition");
    let revision = a.workspace.editor().buffer.change_id();
    let begin = Instant::now();
    drive(&mut a, |a| {
        a.workspace
            .editor()
            .language
            .borrow()
            .as_ref()
            .is_some_and(|language| {
                language
                    .analysis
                    .as_ref()
                    .is_some_and(|analysis| analysis.version == revision)
            })
    });
    let language = a.workspace.editor().language.borrow();
    let language = language.as_ref().unwrap();
    let (_, tokens) = language.minimap.line(0).unwrap();
    let width = tokens
        .iter()
        .map(|token| token.column() + token.width())
        .max()
        .unwrap_or(0);
    assert_eq!(width, 19);
    // Publication itself is checked by `drive` (bounded by its hang guard); promptness
    // is a timing-run contract.
    crate::test_timing::within(
        begin.elapsed(),
        Duration::from_secs(1),
        "fresh minimap geometry after an ordinary insertion",
    );
}
