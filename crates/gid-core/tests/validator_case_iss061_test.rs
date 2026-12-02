//! ISS-061: an edge endpoint that differs from an existing node id only by
//! case (`ISS-052` vs node `iss-052`) is not a missing node — it is a
//! mis-cased reference to a node that exists. Validate must say so and name
//! the real id; repair must rewrite the endpoint instead of deleting the edge.

use gid_core::graph::{Edge, Graph, Node};
use gid_core::validator::Validator;
use gid_core::{apply_repair, plan_repair, RepairOptions};

fn issue(id: &str) -> Node {
    let mut n = Node::new(id, id);
    n.node_type = Some("issue".to_string());
    n
}

fn graph_with_miscased_edge() -> Graph {
    let mut g = Graph::new();
    g.add_node(issue("ISS-056"));
    g.add_node(issue("iss-052"));
    g.edges.push(Edge::new("ISS-056", "ISS-052", "relates_to"));
    g
}

#[test]
fn validate_reports_case_mismatch_with_actual_id() {
    let g = graph_with_miscased_edge();
    let r = Validator::new(&g).validate();

    assert_eq!(r.missing_refs.len(), 1);
    let mr = &r.missing_refs[0];
    assert_eq!(mr.missing_node, "ISS-052");
    assert_eq!(mr.case_matches, vec!["iss-052".to_string()]);

    let text = r.to_string();
    assert!(text.contains("iss-052"), "report must name the real id: {text}");
    assert!(text.contains("case"), "report must say it is a case mismatch: {text}");
}

#[test]
fn truly_missing_node_has_no_case_matches() {
    let mut g = Graph::new();
    g.add_node(issue("ISS-056"));
    g.edges.push(Edge::new("ISS-056", "ISS-999", "relates_to"));
    let r = Validator::new(&g).validate();
    assert_eq!(r.missing_refs.len(), 1);
    assert!(r.missing_refs[0].case_matches.is_empty());
    assert!(!r.to_string().contains("case"));
}

#[test]
fn ambiguous_case_match_lists_all_candidates_and_is_not_rewritten() {
    let mut g = Graph::new();
    g.add_node(issue("ISS-056"));
    g.add_node(issue("iss-052"));
    g.add_node(issue("Iss-052"));
    g.edges.push(Edge::new("ISS-056", "ISS-052", "relates_to"));

    let r = Validator::new(&g).validate();
    let mut c = r.missing_refs[0].case_matches.clone();
    c.sort();
    assert_eq!(c, vec!["Iss-052".to_string(), "iss-052".to_string()]);

    let plan = plan_repair(&g, &RepairOptions::all());
    assert!(plan.case_mismatch_edges.is_empty(), "ambiguous → no rewrite");
    // Not silently deleted either: it is a real relation with an unclear target.
    assert!(plan.orphan_edges.is_empty());
    assert_eq!(plan.ambiguous_case_edges.len(), 1);
}

#[test]
fn repair_rewrites_endpoint_to_actual_id() {
    let mut g = graph_with_miscased_edge();
    let opts = RepairOptions { case_mismatch: true, ..Default::default() };
    let plan = plan_repair(&g, &opts);
    assert_eq!(plan.case_mismatch_edges.len(), 1);

    let report = apply_repair(&mut g, &plan);
    assert_eq!(report.case_mismatch_rewritten, 1);
    assert_eq!(g.edges.len(), 1);
    assert_eq!(g.edges[0].from, "ISS-056");
    assert_eq!(g.edges[0].to, "iss-052");
    assert!(Validator::new(&g).validate().missing_refs.is_empty());
}

#[test]
fn repair_all_keeps_the_edge_instead_of_deleting_it() {
    let mut g = graph_with_miscased_edge();
    g.edges.push(Edge::new("ISS-056", "ISS-404", "relates_to")); // truly missing
    let plan = plan_repair(&g, &RepairOptions::all());
    assert_eq!(plan.orphan_edges.len(), 1, "only the truly-missing edge is orphan");
    let report = apply_repair(&mut g, &plan);
    assert_eq!(report.case_mismatch_rewritten, 1);
    assert_eq!(report.orphan_edges_removed, 1);
    assert_eq!(g.edges.len(), 1);
    assert_eq!(g.edges[0].to, "iss-052");
}

#[test]
fn orphan_edges_alone_does_not_delete_a_case_resolvable_edge() {
    let mut g = graph_with_miscased_edge();
    let opts = RepairOptions { orphan_edges: true, ..Default::default() };
    let plan = plan_repair(&g, &opts);
    assert!(plan.orphan_edges.is_empty());
    apply_repair(&mut g, &plan);
    assert_eq!(g.edges.len(), 1, "fixable relation must not be destroyed");
}

#[test]
fn rewrite_that_creates_a_duplicate_is_deduped() {
    let mut g = graph_with_miscased_edge();
    g.edges.push(Edge::new("ISS-056", "iss-052", "relates_to")); // already correct
    let plan = plan_repair(&g, &RepairOptions::all());
    apply_repair(&mut g, &plan);
    assert_eq!(g.edges.len(), 1);
    assert_eq!(g.edges[0].to, "iss-052");
}
