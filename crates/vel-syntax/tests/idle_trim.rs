use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use vel_regex::{MatcherBackend, MultiDfa, MultiDfaConfig, PatternSpec, SearchCache};
use vel_syntax::{ParseState, SyntaxDefinition, SyntaxSet, SyntaxSetBuilder};

static AFTER_CALLS: AtomicUsize = AtomicUsize::new(0);

fn on_after() {
    AFTER_CALLS.fetch_add(1, Ordering::SeqCst);
}

fn build_fixture() -> SyntaxSet {
    let mut builder = SyntaxSetBuilder::new();
    builder.add(
        SyntaxDefinition::load_from_str(
            "name: Fixture\nscope: source.fixture\ncontexts:\n  main:\n    - match: 'alpha[0-9]+'\n      scope: variable.fixture\n    - match: 'beta[0-9]+'\n      scope: keyword.fixture\n    - match: 'gamma[0-9]+'\n      scope: storage.fixture\n    - match: 'delta[0-9]+'\n      scope: constant.fixture\n",
            true,
            None,
        )
        .unwrap(),
    );
    builder.build()
}

#[test]
fn last_index_batch_reclaims_promptly_coalesces_back_to_back_batches_and_keeps_editor_machines() {
    vel_syntax::enable_syntax_idle_trim(Duration::from_secs(30), on_after);

    let editor_backend = MultiDfa::new(MultiDfaConfig {
        minimum_patterns: 2,
        ..MultiDfaConfig::default()
    });
    let editor_matcher = editor_backend.build(vec![
        PatternSpec {
            regex: vel_regex::Regex::new("editor_tok_[0-9]+".into()),
            allow_empty: false,
        },
        PatternSpec {
            regex: vel_regex::Regex::new("other_tok_[0-9]+".into()),
            allow_empty: false,
        },
    ]);
    assert!(
        editor_matcher
            .find_earliest("editor_tok_42", 0, &mut SearchCache::default())
            .is_some()
    );
    assert!(editor_backend.stats().resident_bytes > 0);

    let set = build_fixture();
    AFTER_CALLS.store(0, Ordering::SeqCst);

    // 1. Single batch finishes -> after() runs shortly after the ~250 ms settle, well under 30 s.
    {
        let activity = set.index_activity();
        let lease = set.index_runtime();
        ParseState::new(lease.clone(), &lease.syntaxes()[0])
            .parse_line("alpha123 beta456\n")
            .unwrap();
        drop(lease);
        drop(activity);
    }
    let start = Instant::now();
    while AFTER_CALLS.load(Ordering::SeqCst) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "expedited syntax idle trim did not fire promptly"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(AFTER_CALLS.load(Ordering::SeqCst), 1);
    // Live editor candidate machines must not be evicted by expedited index batch trims.
    assert!(editor_backend.stats().resident_bytes > 0);
    assert_eq!(editor_backend.stats().idle_evictions, 0);

    // 2. Back-to-back batch starting within the settle window suppresses mid-batch thrash.
    AFTER_CALLS.store(0, Ordering::SeqCst);
    let batch1 = set.index_activity();
    let lease1 = set.index_runtime();
    ParseState::new(lease1.clone(), &lease1.syntaxes()[0])
        .parse_line("gamma789\n")
        .unwrap();
    drop(lease1);
    drop(batch1);

    std::thread::sleep(Duration::from_millis(60));
    let batch2 = set.index_activity();
    let lease2 = set.index_runtime();
    std::thread::sleep(Duration::from_millis(320));
    assert_eq!(
        AFTER_CALLS.load(Ordering::SeqCst),
        0,
        "reclaim must not fire while a subsequent index batch is active"
    );

    // Also cover a worker lease outliving IndexActivity::drop briefly.
    drop(batch2);
    std::thread::sleep(Duration::from_millis(40));
    drop(lease2);

    let start = Instant::now();
    while AFTER_CALLS.load(Ordering::SeqCst) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "delayed-lease index batch did not reclaim promptly"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(AFTER_CALLS.load(Ordering::SeqCst), 1);
    assert!(editor_backend.stats().resident_bytes > 0);
    assert_eq!(editor_backend.stats().idle_evictions, 0);
}
