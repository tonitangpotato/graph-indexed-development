//! ISS-094: the Rust call graph — call-site positions sent to the LSP,
//! qualified `Type::method` resolution, and refinement that must never turn a
//! correct edge into a self-loop or delete every edge when the server is useless.
//!
//! The LSP-side tests drive `refine_with_lsp_client` with a scripted client, so
//! they check gid's handling of what a server returns without needing one.

use std::collections::{BTreeSet, HashMap};
use std::fs;

use gid_core::code_graph::types::{EdgeRelation, NodeKind};
use gid_core::CodeGraph;

fn write(dir: &std::path::Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// Two types with a method of the same name, called through a local variable,
/// through `Type::new`, and through `self`.
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "src/a.rs",
        "pub struct Alpha;\n\
         impl Alpha {\n\
         \x20   pub fn new() -> Self { Alpha }\n\
         \x20   pub fn run(&self) -> u32 { 1 }\n\
         }\n",
    );
    write(
        tmp.path(),
        "src/b.rs",
        "pub struct Beta;\n\
         impl Beta {\n\
         \x20   pub fn new() -> Self { Beta }\n\
         \x20   pub fn run(&self) -> u32 { 2 }\n\
         }\n",
    );
    write(
        tmp.path(),
        "src/main.rs",
        "mod a;\nmod b;\n\
         use crate::a::Alpha;\n\
         fn driver(thing: &Alpha) -> u32 {\n\
         \x20   let x = Alpha::new();\n\
         \x20   thing.run() + x.run()\n\
         }\n\
         fn main() { driver(&a::Alpha); }\n",
    );
    tmp
}

fn calls_from(g: &CodeGraph, from_suffix: &str) -> Vec<(String, f32, Option<u32>, Option<u32>)> {
    g.edges
        .iter()
        .filter(|e| e.relation == EdgeRelation::Calls && e.from.ends_with(from_suffix))
        .map(|e| (e.to.clone(), e.confidence, e.call_site_line, e.call_site_column))
        .collect()
}

/// `Alpha::new()` names its type; it must resolve to Alpha's `new` only, not
/// to every `new` in the package.
#[test]
fn qualified_call_resolves_only_to_the_named_type() {
    let tmp = fixture();
    let g = CodeGraph::extract_from_dir(tmp.path());
    let news: BTreeSet<String> = calls_from(&g, ":driver")
        .into_iter()
        .map(|(to, ..)| to)
        .filter(|to| to.ends_with(".new"))
        .collect();
    assert_eq!(
        news,
        BTreeSet::from(["method:src/a.rs:Alpha.new".to_string()]),
        "edges from driver: {:?}",
        calls_from(&g, ":driver")
    );
}

/// The call site recorded for `thing.run()` must be the position of `run`,
/// not of `thing`: the LSP resolves whatever identifier is at that position.
#[test]
fn method_call_site_points_at_the_method_name() {
    let tmp = fixture();
    let g = CodeGraph::extract_from_dir(tmp.path());
    let src = fs::read_to_string(tmp.path().join("src/main.rs")).unwrap();
    let lines: Vec<&str> = src.lines().collect();
    let runs: Vec<_> = calls_from(&g, ":driver")
        .into_iter()
        .filter(|(to, ..)| to.ends_with(".run"))
        .collect();
    assert!(!runs.is_empty(), "no run edges: {:?}", calls_from(&g, ":driver"));
    for (to, _, line, col) in runs {
        let (line, col) = (line.expect("call_site_line"), col.expect("call_site_column"));
        let text = &lines[line as usize][col as usize..];
        assert!(text.starts_with("run("), "edge to {to} points at {text:?}");
    }
}

// ── refinement against a scripted LSP ──────────────────────────────────────

use gid_core::lsp_client::{LspLocation, ScriptedDefinitions};

/// A server that answers every definition query with the caller's own
/// definition line (what rust-analyzer does when asked about a parameter):
/// no edge may become a self-loop.
#[test]
fn refinement_never_turns_an_edge_into_a_self_loop() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let driver = g
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Function && n.id.ends_with(":driver"))
        .unwrap()
        .clone();
    let before: Vec<_> = calls_from(&g, ":driver");
    assert!(!before.is_empty());
    let def_line = driver.line.unwrap() as u32 - 1; // LSP lines are 0-based
    let mut client = ScriptedDefinitions::new(move |_path, _line, _col| {
        Some(LspLocation { file_path: "src/main.rs".into(), line: def_line, character: 3 })
    });
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    let after = calls_from(&g, ":driver");
    assert!(
        after.iter().all(|(to, ..)| !to.ends_with(":driver")),
        "self-loops after refinement: {after:?}"
    );
    assert_eq!(after.len(), before.len(), "edges were dropped: {before:?} -> {after:?}");
}

/// A server that resolves nothing (broken workspace, wrong root) must not be
/// read as "every call is a false positive".
#[test]
fn refinement_with_a_server_that_resolves_nothing_keeps_every_edge() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let before = g.edges.iter().filter(|e| e.relation == EdgeRelation::Calls).count();
    assert!(before > 0);
    let mut client = ScriptedDefinitions::new(|_, _, _| None);
    let stats = g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    let after = g.edges.iter().filter(|e| e.relation == EdgeRelation::Calls).count();
    assert_eq!(after, before, "stats: {stats:?}");
    assert_eq!(stats.removed, 0, "stats: {stats:?}");
    assert!(stats.unavailable.is_some(), "the run must say the server was unusable: {stats:?}");
}

/// A server that answers correctly still refines: the guard must not switch
/// refinement off.
#[test]
fn refinement_with_a_working_server_still_refines() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    // Map each position in main.rs to the definition rust-analyzer would give.
    let src = fs::read_to_string(tmp.path().join("src/main.rs")).unwrap();
    let mut answers: HashMap<(u32, u32), LspLocation> = HashMap::new();
    for (i, l) in src.lines().enumerate() {
        if let Some(c) = l.find("Alpha::new") {
            answers.insert((i as u32, (c + "Alpha::".len()) as u32),
                LspLocation { file_path: "src/a.rs".into(), line: 2, character: 11 });
        }
        for (c, _) in l.match_indices("run(") {
            answers.insert((i as u32, c as u32),
                LspLocation { file_path: "src/a.rs".into(), line: 3, character: 11 });
        }
    }
    let mut client = ScriptedDefinitions::new(move |_p, line, col| answers.get(&(line, col)).cloned());
    let stats = g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    assert!(stats.refined > 0, "stats: {stats:?}");
    assert!(stats.unavailable.is_none(), "stats: {stats:?}");
    let runs: BTreeSet<String> = calls_from(&g, ":driver").into_iter()
        .filter(|(to, c, ..)| to.ends_with(".run") && *c >= 0.99).map(|(to, ..)| to).collect();
    assert_eq!(runs, BTreeSet::from(["method:src/a.rs:Alpha.run".to_string()]));
}

/// Inside a macro the call is flat tokens; `vec![Alpha::new()]` must resolve
/// like `Alpha::new()` outside one.
#[test]
fn qualified_call_inside_a_macro_resolves_only_to_the_named_type() {
    let tmp = fixture();
    write(
        tmp.path(),
        "src/main.rs",
        "mod a;\nmod b;\n\
         fn make() -> Vec<a::Alpha> {\n\
         \x20   vec![Alpha::new(), Alpha::new()]\n\
         }\n\
         fn main() { make(); }\n",
    );
    let g = CodeGraph::extract_from_dir(tmp.path());
    let news: BTreeSet<String> = calls_from(&g, ":make")
        .into_iter()
        .map(|(to, ..)| to)
        .filter(|to| to.ends_with(".new"))
        .collect();
    assert_eq!(news, BTreeSet::from(["method:src/a.rs:Alpha.new".to_string()]), "{:?}", calls_from(&g, ":make"));
}
