//! ISS-093: code-impact must not report "0 affected, Risk: low" because the
//! changed path is written differently from the graph's paths.
//!
//! Graph `file_path`s are relative to the extract directory; a user (or agent)
//! passes paths relative to the cwd, to `-d`, or absolute. An exact string
//! compare matched none of them unless they happened to coincide, and the
//! empty result was indistinguishable from "nothing depends on this".

use std::fs;
use std::path::Path;

use gid_core::code_graph::types::EdgeRelation;
use gid_core::{resolve_changed_files, CodeGraph};

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// project/
///   crates/core/src/{a.rs,b.rs,lonely.rs}   (extract dir = project/crates)
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write(&root, "crates/core/src/a.rs", "pub fn callee() -> u32 { 1 }\n");
    write(&root, "crates/core/src/b.rs", "pub fn caller() -> u32 { crate::a::callee() }\n");
    write(&root, "crates/core/src/lonely.rs", "pub fn nobody_calls_me() {}\n");
    write(&root, "crates/core/src/lib.rs", "pub mod a;\npub mod b;\npub mod lonely;\n");
    (tmp, root)
}

fn graph(extract_dir: &Path) -> gid_core::graph::Graph {
    let cg = CodeGraph::extract_from_dir(extract_dir);
    assert!(cg.edges.iter().any(|e| e.relation == EdgeRelation::Calls), "fixture has no call edge");
    let (n, e) = gid_core::unify::codegraph_to_graph_nodes(&cg, extract_dir);
    let mut g = gid_core::graph::Graph::new();
    g.nodes = n;
    g.edges = e;
    g
}

fn affected(g: &gid_core::graph::Graph, files: &[String]) -> std::collections::BTreeSet<String> {
    gid_core::analyze_impact_with_filters(files, g, None, Some(0.0))
        .affected_source
        .into_iter()
        .map(|n| n.id)
        .collect()
}

/// Relative to the extract dir, relative to a cwd above it, and absolute —
/// all name the same file and must give the same answer.
#[test]
fn every_way_of_naming_the_file_gives_the_same_impact() {
    let (_t, root) = fixture();
    let ex = root.join("crates");
    let g = graph(&ex);
    let forms = [
        "core/src/a.rs".to_string(),                                // relative to -d
        "crates/core/src/a.rs".to_string(),                         // relative to cwd = root
        root.join("crates/core/src/a.rs").display().to_string(),    // absolute
        "./core/src/a.rs".to_string(),
    ];
    let mut answers = Vec::new();
    for f in &forms {
        let r = resolve_changed_files(std::slice::from_ref(f), &g, &ex, &root).unwrap();
        assert_eq!(r.resolved, vec!["core/src/a.rs".to_string()], "{f}");
        answers.push(affected(&g, &r.resolved));
    }
    assert!(!answers[0].is_empty(), "the caller of a.rs must be affected");
    for (f, a) in forms.iter().zip(&answers) {
        assert_eq!(a, &answers[0], "{f}");
    }
}

/// A file the graph has no node for is an error naming it, not an empty result.
#[test]
fn a_file_the_graph_does_not_know_is_an_error_not_zero_affected() {
    let (_t, root) = fixture();
    let ex = root.join("crates");
    let g = graph(&ex);
    let e = resolve_changed_files(&["core/src/nope.rs".into()], &g, &ex, &root).unwrap_err();
    assert!(e.contains("core/src/nope.rs"), "{e}");
    assert!(e.contains("matched no node"), "{e}");
    // one good, one bad: still an error — a partial answer would look complete
    assert!(resolve_changed_files(&["core/src/a.rs".into(), "nope.rs".into()], &g, &ex, &root).is_err());
}

/// A known file nobody calls resolves fine and reports how many nodes it has,
/// so "0 affected" is distinguishable from "matched nothing".
#[test]
fn a_known_file_with_no_callers_resolves_with_its_node_count() {
    let (_t, root) = fixture();
    let ex = root.join("crates");
    let g = graph(&ex);
    let r = resolve_changed_files(&["core/src/lonely.rs".into()], &g, &ex, &root).unwrap();
    assert!(r.matched_nodes >= 1, "{r:?}");
    // the analysis lists the file's own nodes too; nothing *outside* it is hit
    let outside: Vec<_> = affected(&g, &r.resolved).into_iter().filter(|id| !id.contains("core/src/lonely.rs")).collect();
    assert!(outside.is_empty(), "{outside:?}");
}


/// What callers did before ISS-093: pass the paths straight to the analysis.
/// Two of the forms the resolver accepts matched nothing and came back as an
/// empty, error-free "0 affected" — the bug. (Keeps the failing-before
/// evidence in the suite, since the resolver did not exist then.)
#[test]
fn passing_paths_unresolved_is_the_bug_this_fixes() {
    let (_t, root) = fixture();
    let ex = root.join("crates");
    let g = graph(&ex);
    assert!(!affected(&g, &["core/src/a.rs".into()]).is_empty());
    assert!(affected(&g, &["crates/core/src/a.rs".into()]).is_empty(), "cwd-relative silently matched nothing");
    assert!(affected(&g, &[root.join("crates/core/src/a.rs").display().to_string()]).is_empty(), "absolute silently matched nothing");
    assert!(affected(&g, &["core/src/nope.rs".into()]).is_empty(), "unknown silently matched nothing");
}
