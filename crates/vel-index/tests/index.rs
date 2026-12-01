use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use vel_index::{
    FileAnalysis, Index, IndexOptions, IndexedSymbol, ProjectIndex, SymbolKind, WordStatistics,
    analyze,
};
use vel_syntax::{MetadataSet, SyntaxDefinition, SyntaxSet, SyntaxSetBuilder};
use vel_text::Text;

/// Hang guard: stops a wait that would otherwise never end. It is not a latency
/// bound; the test checks the condition it waits for.
const HANG_GUARD: Duration = Duration::from_secs(120);

fn set() -> Arc<SyntaxSet> {
    let mut builder = SyntaxSetBuilder::new();
    builder.add_with_path(SyntaxDefinition::load_from_str("name: Fixture\nfile_extensions: [fix]\nscope: source.fixture\ncontexts:\n  main:\n    - match: '(?<=fn )[\\p{L}_]+'\n      scope: entity.name.function.fixture\n    - match: '[\\p{L}_]+(?=\\()'\n      scope: variable.function.fixture\n",true,None).unwrap(),"Fixture.sublime-syntax");
    Arc::new(builder.build())
}
#[test]
fn definitions_references_transforms_unicode_and_replace_statistics() {
    let set = set();
    let metadata = MetadataSet::new();
    let source = "fn café\ncafé()\nlet answer = print!(answer);\nlet answer = print!(answer);\n";
    let analysis = analyze(Path::new("a.fix"), source, &set, &metadata).unwrap();
    assert_eq!(analysis.symbols.len(), 2);
    let mut index = Index::new();
    index.replace_file("a.fix", analysis);
    assert_eq!(index.lookup_definition("café")[0].column, 3);
    assert_eq!(index.lookup_definition("café")[0].range, 3..8);
    assert_eq!(index.lookup_references("café").len(), 1);
    assert_eq!(index.fuzzy_symbols("cf", 5)[0].location.name, "café");
    assert_eq!(index.word_count("answer"), 4);
    assert_eq!(index.sequence_count(&["let", "answer"]), 2);
    let words = index
        .suggest_words("pr", &["let", "answer"], 5, || false)
        .unwrap();
    assert_eq!(words[0].word, "print");
    assert_eq!(words[0].trailing, "!(");
    index.replace_file(
        "a.fix",
        analyze(Path::new("a.fix"), "fn changed\n", &set, &metadata).unwrap(),
    );
    assert!(index.lookup_definition("café").is_empty());
    assert_eq!(index.word_count("answer"), 0);
    assert_eq!(index.sequence_count(&["let", "answer"]), 0);
    assert!(index.fuzzy_symbols_cancel("", 2, || true).is_none());
    index.remove_file(Path::new("a.fix"));
    assert_eq!(index.symbol_count(), 0);
}
fn options(cache: &Path) -> IndexOptions {
    IndexOptions {
        cache_dir: Some(cache.into()),
        index_workers: 2,
        watch: false,
        debounce: Duration::from_millis(5),
        ..IndexOptions::default()
    }
}

#[test]
fn a_long_line_anywhere_in_a_file_keeps_words_but_skips_all_symbols() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let minified = format!("fn omitted\r\n{}last_word", "word+".repeat(15_000));
    std::fs::write(root.path().join("minified.fix"), minified).unwrap();
    std::fs::write(root.path().join("regular.fix"), "fn kept\r\n").unwrap();
    let index = ProjectIndex::open(
        root.path(),
        set(),
        Arc::new(MetadataSet::new()),
        options(cache.path()),
    )
    .unwrap();
    index.flush().unwrap();
    let status = index.status();
    assert_eq!(status.indexed_files, 2);
    assert_eq!(status.skipped_symbols_minified, 1);
    assert!(index.lookup_definition("omitted").is_empty());
    assert_eq!(index.lookup_definition("kept").len(), 1);
    let shared = index.shared_index();
    let words = shared.read().unwrap();
    assert_eq!(words.word_count("word"), 15_000);
    assert_eq!(words.word_count("last_word"), 1);
    assert_eq!(words.word_count("omitted"), 1);
}

#[test]
fn repository_parent_ignores_and_index_directory_names_apply_in_root_and_subproject() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let package = repo.join("packages/app");
    std::fs::create_dir_all(repo.join(".git/info")).unwrap();
    std::fs::create_dir_all(package.join("generated")).unwrap();
    std::fs::create_dir_all(package.join("vendor")).unwrap();
    std::fs::create_dir_all(package.join("node_modules")).unwrap();
    std::fs::create_dir_all(package.join("target")).unwrap();
    std::fs::write(repo.join(".gitignore"), "generated/\n*.gen.fix\n").unwrap();
    std::fs::write(repo.join(".git/info/exclude"), "secret.fix\n").unwrap();
    let excluded = [
        ("generated/code.fix", "generated"),
        ("auto.gen.fix", "autogen"),
        ("secret.fix", "secret"),
        ("vendor/build.fix", "vendor"),
        ("target/build.fix", "target"),
        ("node_modules/pkg.fix", "node_modules"),
    ];
    for (path, symbol) in excluded {
        std::fs::write(package.join(path), format!("fn {symbol}")).unwrap();
    }
    std::fs::write(package.join("keep.fix"), "fn keep").unwrap();
    for root in [&package, &repo] {
        let cache = tempfile::tempdir().unwrap();
        let opts = IndexOptions {
            index_exclude_patterns: ["vendor", "node_modules", "target"]
                .map(str::to_owned)
                .into(),
            ..options(cache.path())
        };
        let index = ProjectIndex::open(root, set(), Arc::new(MetadataSet::new()), opts).unwrap();
        index.flush().unwrap();
        assert_eq!(index.lookup_definition("keep").len(), 1);
        for (path, symbol) in excluded {
            assert!(
                index.lookup_definition(symbol).is_empty(),
                "cold scan: {root:?} {path}"
            );
            let path = package.join(path);
            index.reindex_file(&path);
            index.update_buffer(&path, 1, Text::from(format!("fn {symbol}")));
        }
        index.flush().unwrap();
        for (_, symbol) in excluded {
            assert!(
                index.lookup_definition(symbol).is_empty(),
                "direct update: {root:?} {symbol}"
            );
        }
    }
}

#[test]
#[cfg(unix)]
fn canonical_definitions_stay_unique_through_link_changes() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let real = root.join("source");
    let alias = root.join("before-source");
    let second = root.join("second");
    std::fs::create_dir(&real).unwrap();
    std::fs::write(real.join("symbol.fix"), "fn original").unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    std::os::unix::fs::symlink(&real, &second).unwrap();
    let index = ProjectIndex::open_folder(
        vel_search::project::Folder {
            path: root.clone(),
            name: "Project".into(),
            follow_links: true,
            rules: Default::default(),
        },
        set(),
        Arc::new(MetadataSet::new()),
        options(cache.path()),
    )
    .unwrap();
    index.flush().unwrap();
    let original = index.lookup_definition("original");
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].file.as_path(), real.join("symbol.fix"));
    for step in 0..16 {
        let symbol = format!("edit_{}", char::from(b'a' + step));
        let renamed = root.join(format!("link{step}"));
        std::fs::rename(&second, &renamed).unwrap();
        std::fs::write(alias.join("symbol.fix"), format!("fn {symbol}")).unwrap();
        index.reindex_file(&second);
        index.reindex_file(&renamed);
        index.reindex_file(alias.join("symbol.fix"));
        index.flush().unwrap();
        assert_eq!(index.lookup_definition(&symbol).len(), 1);
        assert!(index.lookup_definition("original").is_empty());
        std::fs::rename(&renamed, &second).unwrap();
        index.reindex_file(&renamed);
        index.reindex_file(&second);
    }
}
#[test]
fn project_filtered_index_and_updates_follow_allowed_symlinks() {
    use vel_search::project::{Folder, Rules};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(root.join("vendor")).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(root.join("vendor/no.fix"), "fn vendorSymbol").unwrap();
    std::fs::write(root.join("skip.fix"), "fn excludedSymbol").unwrap();
    std::fs::write(outside.join("yes.fix"), "fn includedSymbol").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
    #[cfg(not(unix))]
    {
        std::fs::create_dir(root.join("linked")).unwrap();
        std::fs::copy(outside.join("yes.fix"), root.join("linked/yes.fix")).unwrap();
    }
    let cache = tempfile::tempdir().unwrap();
    let opts = IndexOptions {
        index_exclude_patterns: vec!["//skip.fix".into()],
        index_include_patterns: vec!["*.fix".into()],
        index_exclude_gitignore: false,
        ..options(cache.path())
    };
    let folder = Folder {
        path: root,
        name: "Root".into(),
        follow_links: true,
        rules: Rules::new(&[], &["vendor".into()], &[]).unwrap(),
    };
    let index =
        ProjectIndex::open_folder(folder, set(), Arc::new(MetadataSet::new()), opts).unwrap();
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("includedSymbol").len(), 1);
    for (path, symbol) in [
        ("vendor/no.fix", "vendorSymbol"),
        ("skip.fix", "excludedSymbol"),
    ] {
        index.reindex_file(path);
        index.update_buffer(path, 1, Text::from(format!("fn {symbol}")));
        index.flush().unwrap();
        assert!(index.lookup_definition(symbol).is_empty());
    }
}
#[test]
fn background_ignore_size_binary_persistence_overlay_staleness_and_deletion() {
    let directory = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("main.fix"), "fn disk\n").unwrap();
    std::fs::write(root.join("hidden.fix"), "fn ignored\n").unwrap();
    std::fs::write(root.join("skip.log"), "fn excluded\n").unwrap();
    std::fs::write(root.join("binary.fix"), b"fn nope\0").unwrap();
    std::fs::write(root.join("huge.fix"), "fn huge\n".repeat(100)).unwrap();
    std::fs::write(root.join(".gitignore"), "hidden.fix\n").unwrap();
    let mut settings = options(cache.path());
    settings.max_file_size = 100;
    let index =
        ProjectIndex::open(root, set(), Arc::new(MetadataSet::new()), settings.clone()).unwrap();
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("disk").len(), 1);
    for excluded in ["ignored", "excluded", "nope", "huge"] {
        assert!(index.lookup_definition(excluded).is_empty(), "{excluded}");
    }
    index.update_buffer("main.fix", 2, Text::from("fn unsaved\n"));
    index.update_buffer("main.fix", 1, Text::from("fn stale\n"));
    index.flush().unwrap();
    assert!(index.lookup_definition("disk").is_empty());
    assert_eq!(index.lookup_definition("unsaved").len(), 1);
    assert!(index.lookup_definition("stale").is_empty());
    drop(index);
    // Cache stores disk snapshots, not the unsaved overlay. A restart restores it without parsing.
    let index = ProjectIndex::open(root, set(), Arc::new(MetadataSet::new()), settings).unwrap();
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("disk").len(), 1);
    assert!(index.lookup_definition("unsaved").is_empty());
    assert!(index.status().cached_files >= 1);
    std::fs::write(root.join("main.fix"), "fn update\n").unwrap();
    index.reindex_file("main.fix");
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("update").len(), 1);
    std::fs::remove_file(root.join("main.fix")).unwrap();
    index.reindex_file("main.fix");
    index.flush().unwrap();
    assert!(index.lookup_definition("update").is_empty());
    index.cancel();
    let deadline = Instant::now() + HANG_GUARD;
    while !index.status().cancelled {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}
#[test]
fn complete_journal_prefix_survives_truncated_tail() {
    let directory = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.fix"), "fn preserved\n").unwrap();
    let settings = options(cache.path());
    {
        let index = ProjectIndex::open(
            directory.path(),
            set(),
            Arc::new(MetadataSet::new()),
            settings.clone(),
        )
        .unwrap();
        index.flush().unwrap();
    }
    let path = std::fs::read_dir(cache.path().join("velocity/index"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.path().extension().is_some_and(|ext| ext == "v6"))
        .unwrap()
        .path();
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[255, 255])
        .unwrap();
    let index = ProjectIndex::open(
        directory.path(),
        set(),
        Arc::new(MetadataSet::new()),
        settings,
    )
    .unwrap();
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("preserved").len(), 1);
}
#[test]
fn identical_names_in_many_files_survive_removal_and_slot_reuse() {
    let symbol = || IndexedSymbol {
        name: "same".into(),
        row: 0,
        column: 0,
        range: 0..4,
        kind: SymbolKind::Function,
        definition: true,
        reference: false,
    };
    let mut index = Index::new();
    for n in 0..100 {
        index.replace_file(
            format!("{n}.fix"),
            FileAnalysis {
                symbols: vec![symbol(); 10],
                words: WordStatistics::from_text("same same"),
            },
        );
    }
    index.remove_file(Path::new("50.fix"));
    assert_eq!(index.lookup_definition("same").len(), 990);
    assert_eq!(index.word_count("same"), 198);
    index.replace_file(
        "50.fix",
        FileAnalysis {
            symbols: vec![symbol()],
            words: WordStatistics::default(),
        },
    );
    assert_eq!(index.lookup_definition("same").len(), 991);
}

#[test]
fn ignored_files_stay_ignored_on_direct_updates_and_unsaved_edits() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".gitignore"), "ignored.fix\n").unwrap();
    std::fs::write(root.path().join("ignored.fix"), "fn hidden\n").unwrap();
    let index = ProjectIndex::open(
        root.path(),
        set(),
        Arc::new(MetadataSet::new()),
        options(cache.path()),
    )
    .unwrap();
    index.flush().unwrap();
    index.reindex_file("ignored.fix");
    index.update_buffer("ignored.fix", 1, Text::from("fn overlay\n"));
    index.flush().unwrap();
    assert!(index.lookup_definition("hidden").is_empty());
    assert!(index.lookup_definition("overlay").is_empty());
    let mut settings = options(cache.path());
    settings.index_exclude_gitignore = false;
    let included =
        ProjectIndex::open(root.path(), set(), Arc::new(MetadataSet::new()), settings).unwrap();
    included.flush().unwrap();
    assert_eq!(included.lookup_definition("hidden").len(), 1);
}

#[test]
fn replacement_index_matches_a_simple_file_model() {
    use std::collections::BTreeMap;
    let mut model: BTreeMap<String, FileAnalysis> = BTreeMap::new();
    let mut index = Index::new();
    let mut seed = 19u64;
    for turn in 0..400 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let file = format!("{}.fix", seed % 13);
        if turn % 9 == 0 {
            index.remove_file(Path::new(&file));
            model.remove(&file);
        } else {
            let mut analysis = FileAnalysis::default();
            for n in 0..(seed % 7 + 1) as u32 {
                let name = format!("name_{}", (seed + n as u64) % 23);
                analysis.symbols.push(IndexedSymbol {
                    name: name.clone(),
                    row: n,
                    column: n % 3,
                    range: n * 10..n * 10 + 4,
                    kind: SymbolKind::Variable,
                    definition: n % 2 == 0,
                    reference: n % 3 == 0,
                });
                *analysis.words.words.entry(name).or_default() += 1;
            }
            index.replace_file(file.clone(), analysis.clone());
            model.insert(file, analysis);
        }
        for n in 0..23 {
            let name = format!("name_{n}");
            let mut defs = 0;
            let mut refs = 0;
            let mut words = 0;
            for analysis in model.values() {
                defs += analysis
                    .symbols
                    .iter()
                    .filter(|s| s.name == name && s.definition)
                    .count();
                refs += analysis
                    .symbols
                    .iter()
                    .filter(|s| s.name == name && s.reference)
                    .count();
                words += analysis.words.words.get(&name).copied().unwrap_or(0);
            }
            assert_eq!(index.lookup_definition(&name).len(), defs);
            assert_eq!(index.lookup_references(&name).len(), refs);
            assert_eq!(index.word_count(&name), words);
        }
    }
}

#[test]
fn mixed_language_queries_match_a_file_based_reference_through_updates() {
    use std::collections::{BTreeMap, BTreeSet};
    use vel_index::SymbolLocation;
    use vel_search::fuzzy::LabelMatcher;

    let mut builder = SyntaxSetBuilder::new();
    for (ext, keyword) in [("rs", "fn"), ("py", "def"), ("js", "function")] {
        let syntax = format!(
            r#"name: {ext}
file_extensions: [{ext}]
scope: source.{ext}
contexts:
  main:
    - match: '(?<={keyword} )[\p{{L}}_]+'
      scope: entity.name.function.{ext}
    - match: '[\p{{L}}_]+(?=\()'
      scope: variable.function.{ext}
    - match: '[0-9]+'
      scope: constant.numeric.{ext}
    - match: '#.*$'
      scope: comment.line.{ext}
"#
        );
        builder.add(SyntaxDefinition::load_from_str(&syntax, true, None).unwrap());
    }
    let editor = Arc::new(builder.build());
    let index_syntax = editor.index_runtime();
    let metadata = MetadataSet::new();
    let mut index = Index::new();
    let mut model = BTreeMap::new();
    for (path, source) in [
        (
            "one.rs",
            Some("fn café() { other(); }\nlet slot render!(café);\n"),
        ),
        (
            "two.py",
            Some("def café():\n    return other()\nlet slot render(other)\n"),
        ),
        (
            "three.js",
            Some("function other() { return café(); }\nlet slot render[café];\n"),
        ),
        (
            "two.py",
            Some("def changed():\n    return café()\nlet slot render(other)\n"),
        ),
        ("three.js", None),
        ("four.js", Some("function other() { return changed(); }\n")),
    ] {
        if let Some(source) = source {
            let reference = analyze(Path::new(path), source, &editor, &metadata).unwrap();
            let actual = analyze(Path::new(path), source, &index_syntax, &metadata).unwrap();
            assert_eq!(actual.symbols, reference.symbols);
            index.replace_file(path, actual);
            model.insert(path, reference);
        } else {
            index.remove_file(Path::new(path));
            model.remove(path);
        }
        for name in ["café", "other", "changed", "missing"] {
            for definition in [false, true] {
                let mut expected: Vec<_> = model
                    .iter()
                    .flat_map(|(&path, file)| file.symbols.iter().map(move |s| (path, s)))
                    .filter(|(_, s)| {
                        s.name == name
                            && if definition {
                                s.definition
                            } else {
                                s.reference
                            }
                    })
                    .map(|(path, s)| SymbolLocation {
                        file: path.into(),
                        name: s.name.clone(),
                        row: s.row as usize,
                        column: s.column as usize,
                        range: s.range.start as usize..s.range.end as usize,
                        kind: s.kind,
                    })
                    .collect();
                expected
                    .sort_by(|a, b| a.file.cmp(&b.file).then(a.range.start.cmp(&b.range.start)));
                if definition {
                    assert_eq!(index.lookup_definition(name), expected);
                    let ranked = index.fuzzy_symbols(name, 10);
                    let score = LabelMatcher::new(name).score(name, None).unwrap();
                    assert_eq!(
                        ranked
                            .into_iter()
                            .map(|hit| (hit.location, hit.score))
                            .collect::<Vec<_>>(),
                        expected
                            .into_iter()
                            .map(|location| (location, score))
                            .collect::<Vec<_>>()
                    );
                } else {
                    assert_eq!(index.lookup_references(name), expected);
                }
            }
        }
        let mut words = BTreeMap::<&str, u32>::new();
        let mut sequences = BTreeMap::<&[String], u32>::new();
        let mut trailing = BTreeMap::<(&str, &str), u32>::new();
        let mut definitions = BTreeSet::new();
        for file in model.values() {
            for (word, count) in &file.words.words {
                *words.entry(word).or_default() += count;
            }
            for (sequence, count) in &file.words.sequences {
                *sequences.entry(sequence).or_default() += count;
            }
            for ((word, punct), count) in &file.words.trailing {
                *trailing.entry((word, punct)).or_default() += count;
            }
            definitions.extend(
                file.symbols
                    .iter()
                    .filter(|s| s.definition)
                    .map(|s| s.name.as_str()),
            );
        }
        for (word, count) in &words {
            assert_eq!(index.word_count(word), *count);
        }
        for (sequence, count) in &sequences {
            assert_eq!(
                index.sequence_count(&sequence.iter().map(String::as_str).collect::<Vec<_>>()),
                *count
            );
        }
        assert_eq!(index.sequence_count(&["slot", "missing"]), 0);
        for query in ["re", "cf", "oth", "ch"] {
            let mut expected = BTreeMap::new();
            let candidates: BTreeSet<_> = words
                .keys()
                .copied()
                .chain(definitions.iter().copied())
                .collect();
            for word in candidates {
                let Some(score) = vel_index::fuzzy_score(word, query) else {
                    continue;
                };
                let frequency = words.get(word).copied().unwrap_or(0);
                let context: u32 = sequences
                    .iter()
                    .filter_map(|(key, &count)| match *key {
                        [slot, tail] if slot == "slot" && tail == word => Some(count),
                        [let_, slot, tail] if let_ == "let" && slot == "slot" && tail == word => {
                            Some(count)
                        }
                        _ => None,
                    })
                    .sum();
                let punct = trailing
                    .iter()
                    .filter(|((w, _), _)| *w == word)
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.1.cmp(a.0.1)))
                    .map_or("", |((_, punct), _)| *punct);
                let kind = if definitions.contains(word) {
                    SymbolKind::Function
                } else {
                    SymbolKind::Other
                };
                expected.insert(
                    word.to_owned(),
                    (
                        frequency,
                        context,
                        punct.to_owned(),
                        kind,
                        score
                            + i64::from(frequency.max(1).ilog2()) * 3
                            + i64::from(context.min(50)) * 8,
                    ),
                );
            }
            let actual: BTreeMap<_, _> = index
                .suggest_words(query, &["let", "slot"], 50, || false)
                .unwrap()
                .into_iter()
                .map(|s| {
                    (
                        s.word,
                        (s.frequency, s.context_count, s.trailing, s.kind, s.score),
                    )
                })
                .collect();
            assert_eq!(actual, expected, "completion query {query}");
        }
    }
}

#[test]
fn notify_changes_or_reported_watcher_fallback_update_the_index() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("hot.fix"), "fn original\n").unwrap();
    let mut settings = options(cache.path());
    settings.watch = true;
    let index =
        ProjectIndex::open(root.path(), set(), Arc::new(MetadataSet::new()), settings).unwrap();
    index.flush().unwrap();
    std::fs::write(root.path().join("hot.fix"), "fn notified\n").unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    while index.lookup_definition("notified").is_empty() {
        assert!(
            Instant::now() < deadline,
            "watcher update timed out: {:?}",
            index.status()
        );
        std::thread::park_timeout(Duration::from_millis(10));
    }
    assert!(index.lookup_definition("original").is_empty());
}

#[test]
fn subtree_rescans_keep_the_project_file_total() {
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let left = root.path().join("left");
    let right = root.path().join("right");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(right.join("kept.fix"), "fn kept\n").unwrap();
    std::fs::write(left.join("unknown.no_such_extension"), b"unknown").unwrap();
    let index = ProjectIndex::open(
        root.path(),
        set(),
        Arc::new(MetadataSet::new()),
        options(cache.path()),
    )
    .unwrap();
    index.flush().unwrap();
    assert_eq!(index.status().total_files, 2);
    assert_eq!(index.lookup_definition("kept").len(), 1);
    let mut present = [false; 7];
    let mut random = 1493u64;
    for step in 0..49 {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        let i = (random >> 32) as usize % present.len();
        let file = left.join(format!("{i}.fix"));
        let name = format!("left_{}", char::from(b'a' + i as u8));
        if present[i] {
            std::fs::remove_file(&file).unwrap();
        } else {
            std::fs::write(&file, format!("fn {name}\n")).unwrap();
        }
        present[i] = !present[i];
        // This is the same request sent for a notify event on the directory.
        // With native watching off, a full rescan cannot mask the partial count.
        index.reindex_file("left");
        index.flush().unwrap();
        assert_eq!(
            index.status().total_files,
            2 + present.iter().filter(|&&p| p).count(),
            "step {step}"
        );
        assert_eq!(index.lookup_definition("kept").len(), 1);
        assert_eq!(!index.lookup_definition(&name).is_empty(), present[i]);
    }
}

#[test]
fn a_project_local_cache_is_excluded_from_its_own_watcher_and_walker() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("main.fix"), "fn safe\n").unwrap();
    let mut settings = options(&root.path().join("cache"));
    settings.watch = true;
    let index =
        ProjectIndex::open(root.path(), set(), Arc::new(MetadataSet::new()), settings).unwrap();
    index.flush().unwrap();
    assert_eq!(index.status().total_files, 1);
    assert_eq!(index.lookup_definition("safe").len(), 1);
    index.update_buffer(root.path().join("main.fix"), 1, Text::from("fn overlay\n"));
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("overlay").len(), 1);
}

#[test]
fn shared_highlighter_analysis_matches_disk_extraction_and_keeps_unsaved_precedence() {
    use vel_index::analyze_scopes;
    let set = set();
    let text = Text::from("fn shared\nshared()\n");
    let metadata = Arc::new(MetadataSet::new());
    let mut highlighter = vel_highlight::DocumentHighlighter::new(
        text.clone(),
        Default::default(),
        set.clone(),
        &set.syntaxes()[0],
        Arc::new(vel_color_scheme::ColorScheme::velocity_dark()),
    )
    .with_metadata(metadata.clone());
    highlighter.finish().unwrap();
    let scopes = highlighter.scope_snapshot(0..text.len_lines());
    let symbols = highlighter.symbols().unwrap();
    let shared = analyze_scopes(&scopes, &symbols).unwrap();
    let disk = analyze(Path::new("main.fix"), &text.to_string(), &set, &metadata).unwrap();
    assert_eq!(
        bincode::serialize(&shared).unwrap(),
        bincode::serialize(&disk).unwrap()
    );
    assert!(analyze_scopes(&highlighter.scope_snapshot(0..1), &symbols).is_err());
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("main.fix"), "fn disk\n").unwrap();
    let index = ProjectIndex::open(root.path(), set, metadata, options(cache.path())).unwrap();
    index.flush().unwrap();
    index.update_buffer_analysis("main.fix", 1, text, shared);
    index.reindex_file("main.fix");
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("shared").len(), 1);
    assert_eq!(index.lookup_references("shared").len(), 1);
    assert!(index.lookup_definition("disk").is_empty());
}

#[test]
fn publishing_prepared_analysis_does_not_start_a_second_parser() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vel_regex::{MatcherBackend, OnigBackend, PatternSet, PatternSpec};
    #[derive(Debug)]
    struct Counting(Arc<AtomicUsize>);
    impl MatcherBackend for Counting {
        fn build(&self, patterns: Vec<PatternSpec>) -> PatternSet {
            self.0.fetch_add(1, Ordering::SeqCst);
            OnigBackend::default().build(patterns)
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let syntax = Arc::new(
        Arc::try_unwrap(set())
            .unwrap()
            .with_matcher_backend(Arc::new(Counting(calls.clone()))),
    );
    let root = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let index = ProjectIndex::open(
        root.path(),
        syntax,
        Arc::new(MetadataSet::new()),
        options(cache.path()),
    )
    .unwrap();
    index.flush().unwrap();
    let analysis = FileAnalysis {
        symbols: vec![IndexedSymbol {
            name: "shared".into(),
            row: 0,
            column: 3,
            range: 3..9,
            kind: SymbolKind::Function,
            definition: true,
            reference: false,
        }],
        words: WordStatistics::from_text("fn shared"),
    };
    index.update_buffer_analysis("main.fix", 1, Text::from("fn shared\n"), analysis);
    index.flush().unwrap();
    assert_eq!(index.lookup_definition("shared").len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
