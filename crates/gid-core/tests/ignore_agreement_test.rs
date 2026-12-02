//! ISS-092: `gid ignore` (IgnoreList::should_ignore on one path) and `gid extract`
//! (a walk that prunes ignored directories) must give the same answer for every
//! file — ISS-091's intent I1. And a rule anchored with a leading `/` matches
//! only at the root, as in git.
//!
//! The check is exhaustive over a fixture tree and a grid of rule sets, not one
//! example: the bug was found by enumeration (research/enum-ignore/), and a
//! single-case test would not have caught the anchoring bug alongside it.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use gid_core::code_graph::types::NodeKind;
use gid_core::ignore::load_ignore_list;
use gid_core::CodeGraph;

const TREE: &[&str] = &[
    "app.py",
    "docs/example.py",
    "docs/other.py",
    "docs/api/ref.py",
    "pkg/p.py",
    "pkg/cache/c.py",
    "pkg/cache/keep.py",
    "pkg/sub/cache/deep.py",
    "gen/out.py",
    "src/gen/inner.py",
    "test_unit/t.py",
    "tests/test_a.py",
];

const EXCLUDES: &[&str] = &[
    "cache/", "cache", "docs/", "/gen/", "gen/", "test_*.py", "test_*/", "**/cache/deep.py",
];
const NEGATIONS: &[&str] = &["!docs/example.py", "!pkg/cache/keep.py", "!docs/api/"];

fn rule_sets() -> Vec<Vec<&'static str>> {
    let mut out: Vec<Vec<&str>> = EXCLUDES.iter().chain(NEGATIONS).map(|r| vec![*r]).collect();
    for e in EXCLUDES {
        for n in NEGATIONS {
            out.push(vec![*e, *n]);
        }
    }
    out
}

fn fixture(dir: &Path, rules: &[&str], rule_file: &str) {
    for f in TREE {
        let p = dir.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "x = 1\n").unwrap();
    }
    fs::write(dir.join(rule_file), rules.join("\n") + "\n").unwrap();
}

fn extracted(dir: &Path) -> BTreeSet<String> {
    CodeGraph::extract_from_dir(dir)
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::File)
        .map(|n| n.file_path.clone())
        .collect()
}

fn kept_by_query(dir: &Path) -> BTreeSet<String> {
    let list = load_ignore_list(dir);
    TREE.iter()
        .filter(|f| !list.should_ignore(f, false))
        .map(|f| f.to_string())
        .collect()
}

#[test]
fn gid_ignore_and_extract_agree_on_every_file_for_every_rule_set() {
    let mut disagreements = Vec::new();
    for rule_file in [".gidignore", ".gitignore"] {
        for rules in rule_sets() {
            let tmp = tempfile::tempdir().unwrap();
            fixture(tmp.path(), &rules, rule_file);
            let (e, q) = (extracted(tmp.path()), kept_by_query(tmp.path()));
            if e != q {
                let only_e: Vec<_> = e.difference(&q).collect();
                let only_q: Vec<_> = q.difference(&e).collect();
                disagreements.push(format!(
                    "{rule_file} {rules:?}: extract-only {only_e:?}, query-only {only_q:?}"
                ));
            }
        }
    }
    assert!(
        disagreements.is_empty(),
        "{} rule sets disagree:\n{}",
        disagreements.len(),
        disagreements.join("\n")
    );
}

/// git: a file under an excluded directory cannot be re-included by `!`.
#[test]
fn negation_cannot_reinclude_a_file_under_an_excluded_directory() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &["docs/", "!docs/example.py"], ".gidignore");
    let list = load_ignore_list(tmp.path());
    assert!(list.should_ignore("docs/example.py", false));
    assert!(list.should_ignore("docs/other.py", false));
    assert!(!extracted(tmp.path()).contains("docs/example.py"));
}

/// Negation still works when the parent directory is not excluded.
#[test]
fn negation_reincludes_a_file_whose_parent_is_not_excluded() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &["test_*.py", "!tests/test_a.py"], ".gidignore");
    let list = load_ignore_list(tmp.path());
    assert!(!list.should_ignore("tests/test_a.py", false));
    assert!(extracted(tmp.path()).contains("tests/test_a.py"));
}

/// git: a leading `/` anchors the rule to the root; `/gen/` does not match `src/gen/`.
#[test]
fn anchored_rule_matches_only_at_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &["/gen/"], ".gidignore");
    let list = load_ignore_list(tmp.path());
    assert!(list.should_ignore("gen/out.py", false));
    assert!(!list.should_ignore("src/gen/inner.py", false));
    let e = extracted(tmp.path());
    assert!(!e.contains("gen/out.py"));
    assert!(e.contains("src/gen/inner.py"));
}

/// A rule with a slash in the middle is relative to the root too (git), so it
/// is not matched against a bare file name either.
#[test]
fn rule_with_inner_slash_does_not_match_by_file_name() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &["docs/api"], ".gidignore");
    let list = load_ignore_list(tmp.path());
    assert!(list.should_ignore("docs/api/ref.py", false));
    assert!(!list.should_ignore("pkg/p.py", false));
}

/// git: a `.gitignore` in a subdirectory applies to that subtree, relative to it.
#[test]
fn nested_gitignore_applies_to_its_own_subtree() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &[], ".gidignore");
    fs::write(tmp.path().join("pkg/.gitignore"), "cache/\n/sub/\n").unwrap();
    let list = load_ignore_list(tmp.path());
    assert!(list.should_ignore("pkg/cache/c.py", false));
    assert!(list.should_ignore("pkg/sub/cache/deep.py", false));
    assert!(!list.should_ignore("pkg/p.py", false));
    // `cache/` from pkg/.gitignore does not reach outside pkg/, and `/sub/` is
    // anchored to pkg/, not to the project root.
    assert!(!list.should_ignore("docs/example.py", false));
    let e = extracted(tmp.path());
    assert!(!e.contains("pkg/cache/c.py"));
    assert!(e.contains("pkg/p.py"));
}

/// A deeper `.gitignore` overrides a shallower one (its patterns come later).
#[test]
fn deeper_gitignore_negation_overrides_root() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path(), &["*.py"], ".gitignore");
    fs::write(tmp.path().join("pkg/.gitignore"), "!p.py\n").unwrap();
    let list = load_ignore_list(tmp.path());
    assert!(!list.should_ignore("pkg/p.py", false));
    assert!(list.should_ignore("app.py", false));
}

/// The ritual file snapshot walks with the same IgnoreList; an anchored rule
/// must hold there too, and a project under a directory whose name is an
/// ignore pattern (`build`) must not lose its files.
#[test]
fn file_snapshot_honours_anchored_rules_and_ignores_names_above_the_root() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("build").join("proj");
    fs::create_dir_all(&root).unwrap();
    fixture(&root, &["/gen/"], ".gidignore");
    let snap = gid_core::ritual::file_snapshot::snapshot_dir(&root);
    let files: BTreeSet<String> = snap.files.keys().map(|p| p.to_string_lossy().to_string()).collect();
    assert!(!files.contains("gen/out.py"), "{files:?}");
    assert!(files.contains("src/gen/inner.py"), "{files:?}");
    assert!(files.contains("app.py"), "{files:?}");
}
