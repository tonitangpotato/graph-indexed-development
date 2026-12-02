//! ISS-096: an incremental extract must produce the same call graph as a full
//! one over the same sources.
//!
//! Incremental keeps unchanged files by not re-parsing them, so their call
//! edges are whatever the *previous* extract produced. When the call-edge
//! algorithm changes (ISS-094 rewrote Rust call sites and `Type::m`
//! resolution), every unchanged file keeps edges from the old algorithm until
//! it is touched; and an unchanged caller of a changed callee keeps edges that
//! the change made wrong. Found on gid-rs 2026-11-29: rustclaw's incremental
//! gid_extract found 4/5 of ISS-093's callers where a full extract found 5/5.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use gid_core::code_graph::types::EdgeRelation;
use gid_core::CodeGraph;

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn calls(g: &CodeGraph) -> BTreeSet<(String, String)> {
    g.edges
        .iter()
        .filter(|e| e.relation == EdgeRelation::Calls)
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect()
}

fn incremental(dir: &Path) -> CodeGraph {
    let gid = dir.join(".gid");
    fs::create_dir_all(&gid).unwrap();
    let (g, _) = CodeGraph::extract_incremental(dir, &gid, &gid.join("extract-meta.json"), false).unwrap();
    // persist like `gid extract` does, so the next incremental reads it back
    let (n, e) = gid_core::unify::codegraph_to_graph_nodes(&g, dir);
    let mut graph = gid_core::graph::Graph::default();
    gid_core::unify::merge_code_layer(&mut graph, n, e);
    gid_core::storage::save_graph_to_sqlite(&graph, &gid.join("graph.db")).unwrap();
    g
}

fn full(dir: &Path) -> CodeGraph {
    CodeGraph::extract_from_dir(dir)
}

/// The caller (`b.rs`) is unchanged and calls `Alpha::run()`, which does not
/// exist yet; then `a.rs` adds it. A full extract links the call; an
/// incremental one only re-parses `a.rs`, so before ISS-096 the call in the
/// untouched `b.rs` stayed unresolved. (Old code dropped edges *into* a changed
/// file as dangling but never re-resolved calls *from* unchanged ones.)
#[test]
fn unchanged_caller_of_a_changed_callee_matches_a_full_extract() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    write(d, "src/a.rs", "pub struct Alpha;\nimpl Alpha {\n    pub fn new() -> Self { Alpha }\n}\n");
    write(d, "src/b.rs", "use crate::a::Alpha;\npub fn go(x: &Alpha) -> u32 {\n    Alpha::run(x)\n}\n");
    write(d, "src/lib.rs", "pub mod a;\npub mod b;\n");
    let before = calls(&incremental(d));
    assert!(!before.iter().any(|(_, to)| to.ends_with("Alpha.run")), "{before:?}");

    // a.rs gains Alpha::run; b.rs is untouched
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(d, "src/a.rs", "pub struct Alpha;\nimpl Alpha {\n    pub fn new() -> Self { Alpha }\n    pub fn run(&self) -> u32 { 1 }\n}\n");

    let inc = calls(&incremental(d));
    let fresh = calls(&full(d));
    assert!(fresh.iter().any(|(f, to)| f.ends_with(":go") && to.ends_with("Alpha.run")), "full extract should link it: {fresh:?}");
    assert_eq!(inc, fresh, "incremental differs from full\n  only incremental: {:?}\n  only full: {:?}",
        inc.difference(&fresh).collect::<Vec<_>>(), fresh.difference(&inc).collect::<Vec<_>>());
}

/// A graph left by an older extractor (simulated: its call edges are wrong)
/// must not survive an incremental run of the current one on unchanged files.
#[test]
fn unchanged_files_do_not_keep_call_edges_from_an_older_extractor() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    write(d, "src/a.rs", "pub struct Alpha;\nimpl Alpha {\n    pub fn new() -> Self { Alpha }\n}\npub struct Beta;\nimpl Beta {\n    pub fn new() -> Self { Beta }\n}\n");
    write(d, "src/b.rs", "use crate::a::Alpha;\npub fn make() -> Alpha {\n    Alpha::new()\n}\n");
    write(d, "src/c.rs", "pub fn other() {}\n");
    write(d, "src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
    incremental(d);

    // Simulate the pre-ISS-094 extractor: `Alpha::new()` also linked to Beta.new.
    let db = d.join(".gid/graph.db");
    let mut stored = gid_core::storage::load_graph_from_sqlite(&db).unwrap();
    let mut bad = gid_core::graph::Edge::new("func:src/b.rs:make", "method:src/a.rs:Beta.new", "calls");
    bad.metadata = Some(serde_json::json!({"source": "extract"}));
    bad.confidence = Some(0.7);
    stored.edges.push(bad);
    gid_core::storage::save_graph_to_sqlite(&stored, &db).unwrap();

    // Touch an unrelated file so the run is incremental, not a no-op.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(d, "src/c.rs", "pub fn other() { }\n");

    let inc = calls(&incremental(d));
    let fresh = calls(&full(d));
    assert!(!inc.contains(&("func:src/b.rs:make".into(), "method:src/a.rs:Beta.new".into())),
        "stale edge from the older extractor survived: {inc:?}");
    assert_eq!(inc, fresh);
}

/// Call-site positions survive graph.db, so a graph read back can be refined
/// at the callee's name, as a freshly extracted one would be.
#[cfg(feature = "sqlite")]
#[test]
fn call_site_positions_survive_graph_db() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    write(d, "src/a.rs", "pub struct Alpha;\nimpl Alpha {\n    pub fn run(&self) -> u32 { 1 }\n}\n");
    write(d, "src/b.rs", "use crate::a::Alpha;\npub fn go(x: &Alpha) -> u32 {\n    x.run()\n}\n");
    write(d, "src/lib.rs", "pub mod a;\npub mod b;\n");
    let g = full(d);
    let site = |g: &CodeGraph| -> Vec<(String, Option<u32>, Option<u32>)> {
        let mut v: Vec<_> = g.edges.iter().filter(|e| e.relation == EdgeRelation::Calls)
            .map(|e| (format!("{}->{}", e.from, e.to), e.call_site_line, e.call_site_column)).collect();
        v.sort();
        v
    };
    let before = site(&g);
    assert!(before.iter().any(|(_, l, c)| l.is_some() && c.is_some()), "{before:?}");
    let (n, e) = gid_core::unify::codegraph_to_graph_nodes(&g, d);
    let mut graph = gid_core::graph::Graph::default();
    gid_core::unify::merge_code_layer(&mut graph, n, e);
    let db = d.join("graph.db");
    gid_core::storage::save_graph_to_sqlite(&graph, &db).unwrap();
    let back = gid_core::unify::graph_to_codegraph(&gid_core::storage::load_graph_from_sqlite(&db).unwrap());
    assert_eq!(site(&back), before);
}
