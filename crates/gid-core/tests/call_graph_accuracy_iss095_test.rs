//! ISS-095: call-graph accuracy is guaranteed or reported.
//!
//! - refinement records, per language, whether call edges were LSP-refined
//! - the record is stored with the graph and read back by `load_code_graph_for`
//! - the `code-*` loader reads the stored graph instead of re-extracting
//! - impact analysis on an unrefined graph cannot say Low/Medium, and says why;
//!   on an exact graph it is unchanged

use std::fs;

use gid_core::code_graph::types::EdgeRelation;
use gid_core::lsp_client::{LspLocation, ScriptedDefinitions};
use gid_core::{apply_coverage, CallGraphProvenance, CallResolution, CodeGraph, Coverage, RiskLevel};

fn write(dir: &std::path::Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    write(tmp.path(), "src/a.rs", "pub struct Alpha;\nimpl Alpha {\n    pub fn new() -> Self { Alpha }\n    pub fn run(&self) -> u32 { 1 }\n}\n");
    write(tmp.path(), "src/main.rs", "mod a;\nuse crate::a::Alpha;\nfn driver(t: &Alpha) -> u32 {\n    let x = Alpha::new();\n    t.run() + x.run()\n}\nfn main() { driver(&a::Alpha); }\n");
    tmp
}

fn rust(p: &CallGraphProvenance) -> Option<&CallResolution> {
    p.languages.get("rust")
}

/// A refinement whose server answers records rust as LSP-refined.
#[test]
fn refinement_with_a_working_server_records_rust_as_refined() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let mut client = ScriptedDefinitions::new(|_, line, _| {
        Some(LspLocation { file_path: "src/a.rs".into(), line: if line == 3 { 2 } else { 3 }, character: 11 })
    });
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    assert_eq!(rust(&g.provenance), Some(&CallResolution::Lsp), "{:?}", g.provenance);
    assert!(g.provenance.is_exact());
}

/// A server that resolves nothing leaves rust recorded as tree-sitter, with why.
#[test]
fn refinement_with_an_unusable_server_records_rust_as_tree_sitter() {
    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let mut client = ScriptedDefinitions::new(|_, _, _| None);
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    match rust(&g.provenance) {
        Some(CallResolution::TreeSitter { reason }) => assert!(reason.contains("none resolved"), "{reason}"),
        other => panic!("expected tree-sitter, got {other:?}"),
    }
    assert!(!g.provenance.is_exact());
}

/// An extract that never ran refinement has no record — and that counts as unrefined.
#[test]
fn a_graph_with_no_record_is_not_exact() {
    let tmp = fixture();
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert!(g.provenance.is_unknown());
    assert!(!g.provenance.is_exact());
    let p = CallGraphProvenance::tree_sitter_only(&g, "--no-lsp");
    assert!(matches!(rust(&p), Some(CallResolution::TreeSitter { reason }) if reason == "--no-lsp"));
}

/// Provenance round-trips through graph.db, and the code-* loader reads the
/// stored graph (with its provenance) instead of re-extracting.
#[cfg(feature = "sqlite")]
#[test]
fn stored_graph_and_provenance_are_what_the_code_commands_load() {
    use gid_core::graph::Graph;
    use gid_core::unify::{codegraph_to_graph_nodes, load_code_graph_for, merge_code_layer};

    let tmp = fixture();
    let mut g = CodeGraph::extract_from_dir(tmp.path());
    let mut client = ScriptedDefinitions::new(|_, line, _| {
        Some(LspLocation { file_path: "src/a.rs".into(), line: if line == 3 { 2 } else { 3 }, character: 11 })
    });
    g.refine_with_lsp_client(tmp.path(), &mut client).unwrap();
    // Mark the stored graph so a re-extract would be visible: drop one call edge.
    let dropped = g.edges.iter().position(|e| e.relation == EdgeRelation::Calls).unwrap();
    g.edges.remove(dropped);
    let stored_calls = g.edges.iter().filter(|e| e.relation == EdgeRelation::Calls).count();

    let gid = tmp.path().join(".gid");
    fs::create_dir_all(&gid).unwrap();
    let db = gid.join("graph.db");
    let (n, e) = codegraph_to_graph_nodes(&g, tmp.path());
    let mut graph = Graph::default();
    merge_code_layer(&mut graph, n, e);
    gid_core::storage::save_graph_to_sqlite(&graph, &db).unwrap();
    gid_core::storage::save_call_graph_provenance(&db, &g.provenance).unwrap();

    let loaded = load_code_graph_for(tmp.path());
    assert_eq!(loaded.provenance, g.provenance);
    let loaded_calls = loaded.edges.iter().filter(|e| e.relation == EdgeRelation::Calls).count();
    assert_eq!(loaded_calls, stored_calls, "loader re-extracted instead of reading graph.db");
}

/// A graph.db written without a provenance record loads as not exact.
#[cfg(feature = "sqlite")]
#[test]
fn a_stored_graph_without_a_record_loads_as_not_exact() {
    use gid_core::graph::Graph;
    use gid_core::unify::{codegraph_to_graph_nodes, load_code_graph_for, merge_code_layer};
    let tmp = fixture();
    let g = CodeGraph::extract_from_dir(tmp.path());
    let gid = tmp.path().join(".gid");
    fs::create_dir_all(&gid).unwrap();
    let (n, e) = codegraph_to_graph_nodes(&g, tmp.path());
    let mut graph = Graph::default();
    merge_code_layer(&mut graph, n, e);
    gid_core::storage::save_graph_to_sqlite(&graph, &gid.join("graph.db")).unwrap();
    let loaded = load_code_graph_for(tmp.path());
    assert!(!loaded.provenance.is_exact(), "{:?}", loaded.provenance);
    assert!(!loaded.provenance.is_unknown(), "unknown must be made explicit");
}

fn analysis(risk: RiskLevel) -> gid_core::ImpactAnalysis {
    gid_core::ImpactAnalysis {
        affected_source: vec![],
        affected_tests: vec![],
        risk_level: risk,
        summary: "Changing 1 file(s) affects 1 source nodes and 0 test nodes. Risk: low (max 1 callers, blast radius 1).".into(),
        hidden_low_confidence: 0,
        coverage: Coverage::Exact,
    }
}

fn unrefined() -> CallGraphProvenance {
    let mut p = CallGraphProvenance::default();
    p.languages.insert("rust".into(), CallResolution::TreeSitter { reason: "no rust language server found".into() });
    p
}

/// On an unrefined graph a counted Low/Medium becomes Unknown and the summary leads with why.
#[test]
fn low_risk_on_an_unrefined_graph_is_unknown_and_says_why() {
    for r in [RiskLevel::Low, RiskLevel::Medium] {
        let a = apply_coverage(analysis(r), &unrefined());
        assert_eq!(a.risk_level, RiskLevel::Unknown);
        assert!(a.summary.starts_with("⚠️ INCOMPLETE CALL GRAPH"), "{}", a.summary);
        assert!(a.summary.contains("rust"), "{}", a.summary);
        assert!(!a.summary.contains("Risk: low") || a.summary.find("Risk: unknown") < a.summary.find("Risk: low"));
        assert!(matches!(a.coverage, Coverage::Partial { .. }));
    }
}

/// High and Critical stand on an unrefined graph: missing callers only raise risk.
#[test]
fn high_risk_on_an_unrefined_graph_stays_high() {
    for r in [RiskLevel::High, RiskLevel::Critical] {
        let a = apply_coverage(analysis(r.clone()), &unrefined());
        assert_eq!(a.risk_level, r);
        assert!(a.summary.starts_with("⚠️ INCOMPLETE CALL GRAPH"));
    }
}

/// On an exact graph nothing changes.
#[test]
fn an_exact_graph_leaves_the_analysis_unchanged() {
    let mut p = CallGraphProvenance::default();
    p.languages.insert("rust".into(), CallResolution::Lsp);
    let before = analysis(RiskLevel::Low);
    let after = apply_coverage(before.clone(), &p);
    assert_eq!(after.risk_level, RiskLevel::Low);
    assert_eq!(after.summary, before.summary);
    assert_eq!(after.coverage, Coverage::Exact);
}

// ── LSP on by default for every extract path (decided 2026-11-29) ────────

/// `extract_code_graph` is what the ritual `extract` step, infer's
/// auto-extract and post-layer extract use. Before, they called
/// `extract_from_dir` and never attempted LSP, so provenance stayed unknown —
/// indistinguishable from "nobody asked". Now refinement is always attempted
/// and the record says what happened, with or without a server installed.
#[test]
fn every_in_process_extract_attempts_lsp_and_records_the_result() {
    let tmp = fixture();
    let cg = gid_core::unify::extract_code_graph(tmp.path());
    assert!(
        !cg.provenance.is_unknown(),
        "provenance must record whether LSP refined the graph: {:?}",
        cg.provenance
    );
    assert!(rust(&cg.provenance).is_some(), "{:?}", cg.provenance);
}

/// What a step records is what the stored graph then reports.
#[test]
fn record_provenance_writes_it_next_to_the_saved_graph() {
    let tmp = fixture();
    let gid = tmp.path().join(".gid");
    fs::create_dir_all(&gid).unwrap();
    gid_core::storage::save_graph_auto(&gid_core::Graph::default(), &gid, Some(gid_core::storage::StorageBackend::Sqlite)).unwrap();
    let mut cg = CodeGraph::default();
    cg.provenance.languages.insert("rust".into(), CallResolution::Lsp);
    gid_core::unify::record_provenance(&gid, &cg).unwrap();
    let back = gid_core::storage::load_call_graph_provenance(&gid.join("graph.db"));
    assert_eq!(back, cg.provenance);
}
