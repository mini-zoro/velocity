use std::{fs, path::Path, sync::Arc};
use vel_index::{FileAnalysis, IndexedSymbol, SymbolKind, WordStatistics, analyze};
use vel_syntax::{
    MetadataSet, ParseState, ScopeStack, ScopedSpan, SyntaxDefinition, SyntaxReference, SyntaxSet,
    SyntaxSetBuilder,
};

/// Pre-streaming implementation: all ops, then all materialized spans and a line table.
fn materialized(
    set: &Arc<SyntaxSet>,
    syntax: &SyntaxReference,
    metadata: &MetadataSet,
    source: &str,
) -> (FileAnalysis, usize) {
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut ops = vec![Vec::new(); lines.len()];
    let mut state = ParseState::new(set.clone(), syntax).with_line_cache_capacity(0);
    let mut replays = 0;
    for (row, line) in lines.iter().enumerate() {
        let output = state.parse_line(line).unwrap();
        ops[row] = output.ops;
        for (n, corrected) in output.corrections {
            if let Some(line) = ops.get_mut(n) {
                *line = corrected;
                replays += 1;
            }
        }
    }
    let mut stack = ScopeStack::new();
    let mut spans = Vec::new();
    let mut offset = 0;
    for (line, ops) in lines.iter().zip(ops) {
        let mut at = 0;
        for (byte, op) in ops {
            if byte > at {
                spans.push(ScopedSpan {
                    range: offset + at..offset + byte,
                    scopes: stack.as_slice().to_vec(),
                });
            }
            stack.apply(&op).unwrap();
            at = byte;
        }
        if at < line.len() {
            spans.push(ScopedSpan {
                range: offset + at..offset + line.len(),
                scopes: stack.as_slice().to_vec(),
            });
        }
        offset += line.len();
    }
    let mut line_starts = vec![0];
    line_starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
    let symbols = metadata
        .symbols(source, &spans)
        .unwrap()
        .into_iter()
        .filter(|s| s.indexed || s.reference)
        .map(|s| {
            let row = line_starts.partition_point(|&at| at <= s.range.start) - 1;
            let span = &spans[spans.partition_point(|span| span.range.end <= s.range.start)];
            IndexedSymbol {
                name: s.index_name,
                row: row as u32,
                column: (s.range.start - line_starts[row]) as u32,
                range: s.range.start as u32..s.range.end as u32,
                kind: SymbolKind::from_scopes(&span.scopes),
                definition: s.indexed,
                reference: s.reference,
            }
        })
        .collect();
    (
        FileAnalysis {
            symbols,
            words: materialized_words(source),
        },
        replays,
    )
}

fn materialized_words(source: &str) -> WordStatistics {
    let mut out = WordStatistics::default();
    for line in source.lines() {
        let mut words = Vec::new();
        let mut start = None;
        let word_char = |c: char| c.is_alphanumeric() || c == '_';
        for (at, c) in line
            .char_indices()
            .chain(std::iter::once((line.len(), ' ')))
        {
            if word_char(c) {
                start.get_or_insert(at);
            } else if let Some(start) = start.take() {
                words.push((&line[start..at], at));
            }
        }
        for (i, &(word, b)) in words.iter().enumerate() {
            *out.words.entry(word.into()).or_default() += 1;
            for n in [2, 3] {
                if i + 1 >= n {
                    let sequence = words[i + 1 - n..=i]
                        .iter()
                        .map(|&(w, _)| w.into())
                        .collect();
                    *out.sequences.entry(sequence).or_default() += 1;
                }
            }
            let end = line[b..]
                .find(|c: char| c.is_whitespace() || word_char(c))
                .map_or(line.len(), |at| b + at);
            if end > b {
                *out.trailing
                    .entry((word.into(), line[b..end].into()))
                    .or_default() += 1;
            }
        }
    }
    out
}

fn compare(
    set: &Arc<SyntaxSet>,
    metadata: &MetadataSet,
    path: &Path,
    source: &str,
) -> (usize, usize) {
    let syntax = vel_highlight::detect_syntax(
        set,
        &path.to_string_lossy(),
        source.lines().next().unwrap_or(""),
        None,
    )
    .unwrap();
    let runtime = set.index_runtime();
    let cold = analyze(path, source, &runtime, metadata).unwrap();
    let (old, replays) = materialized(set, syntax, metadata, source);
    let warm = analyze(path, source, &runtime, metadata).unwrap();
    for new in [cold, warm] {
        assert_eq!(new.symbols, old.symbols, "{}", path.display());
        assert_eq!(new.words.words, old.words.words, "{}", path.display());
        assert_eq!(
            new.words.sequences,
            old.words.sequences,
            "{}",
            path.display()
        );
        assert_eq!(new.words.trailing, old.words.trailing, "{}", path.display());
    }
    (old.symbols.len(), replays)
}

#[test]
fn streaming_matches_materialized_extraction_on_bundled_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/sublime-packages");
    let mut builder = SyntaxSetBuilder::new();
    builder.add_from_folder(&root, true).unwrap();
    let set = Arc::new(builder.build());
    let metadata = MetadataSet::load_directories(&[&root]).unwrap();
    let mut symbols = 0;
    for fixture in [
        "JavaScript/tests/syntax_test_js_class.js",
        "JavaScript/tests/syntax_test_typescript_declarations.d.ts",
        "JavaScript/tests/syntax_test_js_indent_embed.md",
        "Rust/tests/syntax_test_match.rs",
        "JSON/syntax_test_json.json",
        "HTML/tests/syntax_test_scope.html",
        "CSS/tests/syntax_test_merge.css",
        "Markdown/tests/syntax_test_symbols.md",
        "SQL/tests/symbols/syntax_test_symbols_tsql.sql",
        "ShellScript/Bash/tests/syntax_test_symbol.bash",
    ] {
        let path = root.join(fixture);
        symbols += compare(&set, &metadata, &path, &fs::read_to_string(&path).unwrap()).0;
    }
    assert!(symbols > 20, "fixtures should exercise actual definitions");
}

#[test]
fn a_late_replay_replaces_multiline_symbol_candidates_before_emission() {
    let mut builder = SyntaxSetBuilder::new();
    builder.add(
        SyntaxDefinition::load_from_str(
            r"name: Replay
scope: source.replay
file_extensions: [replay]
version: 2
contexts:
  main:
    - match: '<<'
      branch_point: reading
      branch: [first, second]
  first:
    - meta_scope: entity.name.function.replay
    - match: '>>'
      fail: reading
  second:
    - meta_scope: entity.name.type.replay
    - match: '>>'
      pop: true
",
            true,
            None,
        )
        .unwrap(),
    );
    let set = Arc::new(builder.build());
    let metadata = MetadataSet::new();
    let path = Path::new("late.replay");
    let source = format!(
        "prefix! <<caf\u{e9}\r\n{}>> suffix",
        "nested word\r\n".repeat(127)
    );
    let (symbols, corrected) = compare(&set, &metadata, path, &source);
    assert!(
        corrected >= 128 && symbols != 0,
        "the branch must really replay"
    );
    let analysis = analyze(path, &source, &set, &metadata).unwrap();
    assert_eq!(analysis.symbols[0].kind, SymbolKind::Type);
}
