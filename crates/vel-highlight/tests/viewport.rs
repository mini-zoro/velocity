use std::{sync::Arc, time::Duration};
use vel_buffer::{Change, ChangeId, ChangeSet};
use vel_color_scheme::ColorScheme;
use vel_highlight::{
    DEFAULT_MAX_HIGHLIGHT_LINE_BYTES as CAP, DocumentHighlighter, StyleSpan, ViewportHighlighter,
    ViewportOptions,
};
use vel_syntax::{SyntaxDefinition, SyntaxSet, SyntaxSetBuilder};
use vel_text::Text;
fn set() -> Arc<SyntaxSet> {
    let mut b = SyntaxSetBuilder::new();
    b.add(SyntaxDefinition::load_from_str("name: Huge\nscope: source.huge\ncontexts:\n  main:\n    - match: '/\\*'\n      push:\n        - meta_scope: comment.block.huge\n        - match: '\\*/'\n          pop: true\n    - match: '\\b(let|fn)\\b'\n      scope: keyword.huge\n", true, None).unwrap());
    Arc::new(b.build())
}
fn sparse(set: Arc<SyntaxSet>, text: Text, options: ViewportOptions) -> ViewportHighlighter {
    let syntax = set.syntaxes()[0].clone();
    ViewportHighlighter::new(
        text,
        ChangeId(0),
        set,
        &syntax,
        Arc::new(ColorScheme::velocity_dark()),
        options,
    )
}
fn fresh(set: Arc<SyntaxSet>, text: Text) -> DocumentHighlighter {
    let syntax = set.syntaxes()[0].clone();
    let mut e = DocumentHighlighter::new(
        text,
        ChangeId(0),
        set,
        &syntax,
        Arc::new(ColorScheme::velocity_dark()),
    );
    e.finish().unwrap();
    e
}
#[test]
fn distant_view_does_not_parse_prefix_or_allocate_per_document_line() {
    let set = set();
    let text = Text::from("let x\n".repeat(2_000_000));
    let mut engine = sparse(set, text, ViewportOptions::default());
    assert_eq!(engine.retained_lines(), 0);
    let batch = engine
        .request_lines(ChangeId(0), 1_900_000..1_900_010, Duration::from_secs(1))
        .unwrap();
    assert_eq!(batch.highlighted.len(), 10);
    assert!(!batch.complete);
    assert_eq!(engine.stats().parsed_lines, 10);
    assert_eq!(engine.progress().parsed_lines, 0);
    assert!(batch.scopes.scope_at(1_900_000, 0).is_none());
    assert!(engine.retained_lines() < 100);
    assert_eq!(engine.checkpoint_count(), 1);
    let fallback = engine
        .request_lines(ChangeId(0), 1000..1010, Duration::ZERO)
        .unwrap();
    assert!(fallback.highlighted.iter().all(|line| !line.exact));
}
#[test]
fn deferred_line_under_cap_recovers_its_full_spans_and_following_state() {
    let set = set();
    let text = Text::from(format!("/*\n{}*/\nlet after\n", "x".repeat(900 * 1024)));
    let mut engine = sparse(set.clone(), text.clone(), ViewportOptions::default());
    let batch = engine
        .request_lines(ChangeId(0), 0..4, Duration::from_secs(1))
        .unwrap();
    assert!(batch.highlighted[0].exact);
    assert!(!batch.highlighted[1].exact);
    assert!(!batch.highlighted[2].exact);
    assert_eq!(engine.stats().parsed_lines, 3); // Does not copy/parse the deferred line.
    let p = engine.advance(Duration::from_secs(1)).unwrap();
    assert_eq!(p.long_line, Some(1));
    engine.repair_long_line().unwrap();
    assert!(engine.advance(Duration::from_secs(1)).unwrap().complete());
    let repaired = engine
        .request_lines(ChangeId(0), 0..4, Duration::ZERO)
        .unwrap();
    assert!(repaired.complete);
    let expected = fresh(set, text)
        .request_lines(ChangeId(0), 0..4, Duration::ZERO)
        .unwrap();
    for (a, b) in repaired.highlighted.iter().zip(expected.highlighted) {
        assert_eq!(a.spans, b.spans);
    }
    assert_eq!(repaired.highlighted[1].spans[0].range, 0..900 * 1024 + 2);
    assert_ne!(
        repaired.highlighted[1].spans[0].style,
        ColorScheme::velocity_dark().default_style(),
    );
    assert!(repaired.scopes.scope_at(2, 0).is_some());
}
#[test]
fn over_cap_suffix_is_plain_and_next_line_uses_the_prefix_state() {
    let set = set();
    // The cap falls inside é, and the comment closer is in the skipped tail.
    let text = Text::from(format!(
        "/*{}é{}*/\nlet after\n",
        "x".repeat(CAP - 3),
        "y".repeat(CAP)
    ));
    let line_len = text.line_to_byte(1);
    let plain_tail = StyleSpan {
        range: CAP - 1..line_len,
        style: ColorScheme::velocity_dark().default_style(),
    };
    let mut dense = fresh(set.clone(), text.clone());
    let exact = dense
        .request_lines(ChangeId(0), 0..2, Duration::ZERO)
        .unwrap();
    assert_eq!(exact.highlighted[0].spans[0].range, 0..CAP - 1);
    assert_ne!(exact.highlighted[0].spans[0].style, plain_tail.style);
    assert_eq!(exact.highlighted[0].spans.last(), Some(&plain_tail));
    assert_eq!(
        exact.highlighted[1].spans[0].style,
        exact.highlighted[0].spans[0].style
    );
    assert!(exact.scopes.scope_at(0, CAP - 1).is_none());

    // Raising the soft foreground budget cannot bypass the hard prefix limit.
    let mut foreground = sparse(
        set.clone(),
        text.clone(),
        ViewportOptions {
            max_line_bytes: 4 * CAP,
            ..ViewportOptions::default()
        },
    );
    let immediate = foreground
        .request_lines(ChangeId(0), 0..2, Duration::from_secs(1))
        .unwrap();
    assert!(immediate.complete);
    assert_eq!(immediate.highlighted[0].spans, exact.highlighted[0].spans);

    let mut sparse = sparse(
        set,
        text,
        ViewportOptions {
            checkpoint_interval: 1,
            ..ViewportOptions::default()
        },
    );
    let assert_output = |batch: vel_highlight::HighlightBatch| {
        assert!(batch.complete);
        for (a, b) in batch.highlighted.iter().zip(&exact.highlighted) {
            assert_eq!(a.spans, b.spans);
        }
    };
    assert!(
        sparse
            .advance(Duration::from_secs(1))
            .unwrap()
            .long_line
            .is_some()
    );
    assert!(sparse.repair_long_line().unwrap().long_line.is_none());
    assert!(sparse.advance(Duration::from_secs(1)).unwrap().complete());
    assert_output(
        sparse
            .request_lines(ChangeId(0), 0..2, Duration::from_secs(1))
            .unwrap(),
    );
    assert_output(sparse.repair_lines(ChangeId(0), 0..2).unwrap());
    assert_eq!(
        sparse.repair_lines(ChangeId(0), 1..2).unwrap().highlighted[0].spans,
        exact.highlighted[1].spans,
    );

    dense
        .set_color_scheme(Arc::new(ColorScheme::velocity_dark()))
        .unwrap();
    assert_output(
        dense
            .request_lines(ChangeId(0), 0..2, Duration::ZERO)
            .unwrap(),
    );
}

#[test]
fn long_token_loop_observes_cancellation_without_finishing_the_line() {
    use std::cell::Cell;
    let set = set();
    let mut state = vel_syntax::ParseState::new(set.clone(), &set.syntaxes()[0]);
    let line = "let fn ".repeat(100_000);
    let calls = Cell::new(0);
    // The third call is inside the token loop, after a nonzero batch of tokens.
    let cancelled = || {
        calls.set(calls.get() + 1);
        calls.get() == 3
    };
    assert!(matches!(
        state.parse_line_uncached_cancellable(&line, Some(&cancelled)),
        Err(vel_syntax::ParsingError::Cancelled)
    ));
    assert_eq!(calls.get(), 3);
}
#[test]
fn evicted_checkpoints_edits_and_palette_changes_have_an_exact_repair_path() {
    let set = set();
    let mut text = Text::from("let x\n".repeat(1500));
    let options = ViewportOptions {
        checkpoint_interval: 20,
        max_checkpoints: 3,
        max_lookback_lines: 4,
        ..ViewportOptions::default()
    };
    let mut engine = sparse(set.clone(), text.clone(), options);
    while !engine.advance(Duration::from_millis(5)).unwrap().complete() {}
    assert!(engine.checkpoint_count() <= 3);
    assert!(engine.retained_lines() <= 768);
    assert!(
        !engine
            .request_lines(ChangeId(0), 40..50, Duration::from_secs(1))
            .unwrap()
            .complete
    );
    assert!(engine.repair_lines(ChangeId(0), 40..50).unwrap().complete);
    let at = text.line_to_byte(5);
    text.insert(at, "/*\n");
    engine
        .apply_change(
            text.clone(),
            ChangeId(1),
            &ChangeSet::new(vec![Change {
                old_range: at..at,
                new_len: 3,
            }]),
        )
        .unwrap();
    assert!(
        engine
            .request_lines(ChangeId(0), 0..1, Duration::ZERO)
            .is_err()
    );
    let actual = engine.repair_lines(ChangeId(1), 50..60).unwrap();
    let expected = fresh(set.clone(), text.clone())
        .request_lines(ChangeId(0), 50..60, Duration::ZERO)
        .unwrap();
    for (a, b) in actual.highlighted.iter().zip(expected.highlighted) {
        assert_eq!(a.spans, b.spans);
    }
    engine.set_color_scheme(Arc::new(ColorScheme::velocity_dark()));
    let batch = engine.repair_lines(ChangeId(1), 50..60).unwrap();
    assert_eq!(batch.scheme_revision, 1);
    assert!(batch.complete);
    assert!(engine.checkpoint_count() <= 3);
}
#[test]
fn sparse_branch_repairs_match_the_dense_engine() {
    let mut b = SyntaxSetBuilder::new();
    b.add(SyntaxDefinition::load_from_str("name: Branch\nscope: source.branch\nversion: 2\ncontexts:\n  main:\n    - match: '(?=a)'\n      branch_point: pick\n      branch: [first, second]\n    - match: 'z'\n      scope: keyword.z\n  first:\n    - meta_scope: meta.first\n    - match: 'a'\n    - match: 'x'\n      fail: pick\n    - match: 'b'\n      pop: true\n  second:\n    - meta_scope: meta.second\n    - match: 'a'\n    - match: 'x'\n      pop: true\n", true, None).unwrap());
    let set = Arc::new(b.build());
    let text = Text::from("a\nx\nz\n".repeat(100));
    let mut engine = sparse(set.clone(), text.clone(), ViewportOptions::default());
    let actual = engine.repair_lines(ChangeId(0), 0..300).unwrap();
    let expected = fresh(set, text)
        .request_lines(ChangeId(0), 0..300, Duration::ZERO)
        .unwrap();
    assert!(engine.stats().rewinds > 0);
    for (a, b) in actual.highlighted.iter().zip(expected.highlighted) {
        assert_eq!(a.spans, b.spans, "line {}", a.line);
    }
}
