//! ISS-100: refinement that resolves several name-matched candidates of ONE
//! call to the same definition must leave one edge, not one per candidate.
//!
//! Found 2026-11-30 on scraparr: `connectors.scrape()` (one call site) became
//! 10 identical `main → Connectors.scrape` edges, because tree-sitter emitted a
//! candidate edge to each of the 10 methods named `scrape` and LSP rewrote
//! every one of them to the same target.

use std::collections::HashMap;
use std::fs;

use gid_core::code_graph::types::{EdgeRelation, NodeKind};
use gid_core::lsp_client::{LspLocation, ScriptedDefinitions};
use gid_core::CodeGraph;

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("Cargo.toml"), "[package]\nname=\"fx\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
    fs::write(
        tmp.path().join("src/main.rs"),
        "struct A;\nstruct B;\nstruct C;\n\
         impl A { fn go(&self) -> u32 { 1 } }\n\
         impl B { fn go(&self) -> u32 { 2 } }\n\
         impl C { fn go(&self) -> u32 { 3 } }\n\
         fn main() {\n    let x = A;\n    x.go();\n}\n",
    )
    .unwrap();
    tmp
}

fn calls_from_main(g: &CodeGraph) -> Vec<String> {
    let mut v: Vec<String> = g
        .edges
        .iter()
        .filter(|e| e.relation == EdgeRelation::Calls && e.from.ends_with(":main"))
        .map(|e| e.to.clone())
        .collect();
    v.sort();
    v
}

#[test]
fn candidates_resolved_to_one_definition_collapse_to_one_edge() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let before = calls_from_main(&g);
    assert!(before.len() >= 2, "precondition: name matching yields several candidates: {before:?}");

    // the server resolves `x.go()` to A::go
    let a_go = g
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Function && n.id.ends_with("A.go"))
        .unwrap_or_else(|| panic!("A.go node: {:?}", g.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()))
        .clone();
    let a_line = a_go.line.unwrap() as u32 - 1;
    let mut answers: HashMap<u32, LspLocation> = HashMap::new();
    answers.insert(8, LspLocation { file_path: "src/main.rs".into(), line: a_line, character: 14 });
    let mut client = ScriptedDefinitions::new(move |_p, line, _c| answers.get(&line).cloned());
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();

    let after = calls_from_main(&g);
    assert_eq!(after.len(), 1, "one call site, one resolved target: {after:?}");
    assert!(after[0].ends_with("A.go"), "{after:?}");
}

/// Two distinct call sites to the same target are two calls; dedupe must not
/// merge them (it keys on the call site, not only on from/to).
#[test]
fn distinct_call_sites_to_the_same_target_stay_distinct() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("Cargo.toml"), "[package]\nname=\"fx\"\nversion=\"0.1.0\"\nedition=\"2021\"\n").unwrap();
    fs::write(
        tmp.path().join("src/main.rs"),
        "fn f() -> u32 { 1 }\nfn main() {\n    f();\n    f();\n}\n",
    )
    .unwrap();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let f_line = g.nodes.iter().find(|n| n.id.ends_with(":f")).unwrap().line.unwrap() as u32 - 1;
    let mut client = ScriptedDefinitions::new(move |_p, _l, _c| {
        Some(LspLocation { file_path: "src/main.rs".into(), line: f_line, character: 3 })
    });
    let before = calls_from_main(&g).len();
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    assert_eq!(calls_from_main(&g).len(), before, "both call sites must survive");
}
