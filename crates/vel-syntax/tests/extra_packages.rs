//! The extra package root ships languages the upstream corpus does not cover.
use std::path::Path;
use vel_syntax::SyntaxSet;

#[test]
fn extra_packages_recognize_blockchain_sources() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sublime = repo.join("third_party/sublime-packages");
    let extra = repo.join("third_party/velocity-packages");
    assert!(extra.is_dir(), "third_party/velocity-packages is missing");
    let set = SyntaxSet::load_roots(&[&sublime, &extra], &[]).unwrap();
    let sol = set
        .find_syntax_by_extension("sol")
        .expect(".sol must resolve to Solidity");
    assert_eq!(sol.name, "Solidity");
    assert_eq!(
        sol.scope,
        vel_syntax::Scope::new("source.solidity").unwrap()
    );
}

#[test]
fn extra_packages_syntax_tests_pass() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sublime = repo.join("third_party/sublime-packages");
    let extra = repo.join("third_party/velocity-packages");
    let set = SyntaxSet::load_roots(&[&sublime, &extra], &[]).unwrap();
    let suite = vel_syntax::syntest::run(&set, &extra, None);
    assert!(
        suite.files.iter().all(|f| f.error.is_none()),
        "{:?}",
        suite.files
    );
    assert!(suite.overall.passed > 0, "no assertions ran");
    assert_eq!(
        suite.overall.failed,
        0,
        "{:?}",
        suite
            .files
            .iter()
            .flat_map(|f| &f.examples)
            .collect::<Vec<_>>()
    );
}
