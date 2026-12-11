//! One query for "what is this and what touches it" (frictionless-graph §4).
//!
//! `resolve_node` finds the target from a loose reference (id, title, path,
//! name segment); then one answer: the node's own fields, its direct edges
//! grouped by relation in both directions, and how much depends on it
//! transitively. Ambiguous references list the candidates instead of guessing.
//!
//! Shared by `gid understand` and RustClaw's `gid_understand` tool, so both
//! say the same thing.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::graph::{Graph, Node};
use crate::query::QueryEngine;

/// Edges shown per relation and direction; the count is always exact.
pub const PER_RELATION: usize = 20;
/// Candidates listed when the reference is ambiguous.
pub const CANDIDATES: usize = 10;

pub enum Understanding<'a> {
    NotFound,
    Ambiguous(Vec<&'a Node>),
    Found {
        node: &'a Node,
        /// relation → targets of this node's outgoing edges
        outgoing: BTreeMap<String, Vec<&'a Node>>,
        /// relation → sources of edges pointing at this node
        incoming: BTreeMap<String, Vec<&'a Node>>,
        /// nodes that depend on this one, transitively
        impact: usize,
    },
}

pub fn understand<'a>(g: &'a Graph, reference: &str) -> Understanding<'a> {
    let hits = g.resolve_node(reference);
    let node = match hits.len() {
        0 => return Understanding::NotFound,
        1 => hits[0],
        _ => {
            // An exact id among the hits wins over the fuzzy ones.
            match hits.iter().find(|n| n.id == reference) {
                Some(n) => *n,
                None => return Understanding::Ambiguous(hits),
            }
        }
    };
    let mut outgoing: BTreeMap<String, Vec<&Node>> = BTreeMap::new();
    for e in g.edges_from(&node.id) {
        if let Some(t) = g.get_node(&e.to) { outgoing.entry(e.relation.clone()).or_default().push(t); }
    }
    let mut incoming: BTreeMap<String, Vec<&Node>> = BTreeMap::new();
    for e in g.edges_to(&node.id) {
        if let Some(f) = g.get_node(&e.from) { incoming.entry(e.relation.clone()).or_default().push(f); }
    }
    let impact = QueryEngine::new(g).impact(&node.id).len();
    Understanding::Found { node, outgoing, incoming, impact }
}

fn label(n: &Node) -> String {
    let kind = n.node_kind.as_deref().or(n.node_type.as_deref()).unwrap_or("node");
    let loc = match (&n.file_path, n.start_line) {
        (Some(f), Some(l)) => format!(" · {f}:{l}"),
        (Some(f), None) => format!(" · {f}"),
        _ => String::new(),
    };
    format!("{} [{kind}]{loc}", n.id)
}

/// Text for a person or an agent.
pub fn render_text(u: &Understanding, reference: &str) -> String {
    match u {
        Understanding::NotFound => format!("Nothing in the graph matches '{reference}'. Try a shorter name, a file path, or gid_code_search."),
        Understanding::Ambiguous(c) => {
            let mut s = format!("'{reference}' matches {} nodes — pass one of these ids:\n", c.len());
            for n in c.iter().take(CANDIDATES) { s.push_str(&format!("  {}\n", label(n))); }
            if c.len() > CANDIDATES { s.push_str(&format!("  … and {} more\n", c.len() - CANDIDATES)); }
            s
        }
        Understanding::Found { node, outgoing, incoming, impact } => {
            let mut s = format!("{}\n  title: {}\n", label(node), node.title);
            if node.node_type.as_deref() != Some("code") { s.push_str(&format!("  status: {:?}\n", node.status)); }
            if let Some(sig) = &node.signature { s.push_str(&format!("  signature: {sig}\n")); }
            if let Some(d) = node.description.as_deref().filter(|d| !d.is_empty()) {
                let d: String = d.chars().take(400).collect();
                s.push_str(&format!("  description: {d}\n"));
            }
            s.push_str(&format!("  depended on by {impact} node(s) transitively\n"));
            for (title, groups) in [("uses / points to", outgoing), ("used by / pointed to from", incoming)] {
                if groups.is_empty() { continue; }
                s.push_str(&format!("{title}:\n"));
                for (rel, ns) in groups {
                    s.push_str(&format!("  {rel} ({}):\n", ns.len()));
                    for n in ns.iter().take(PER_RELATION) { s.push_str(&format!("    {}\n", label(n))); }
                    if ns.len() > PER_RELATION { s.push_str(&format!("    … and {} more\n", ns.len() - PER_RELATION)); }
                }
            }
            s
        }
    }
}

pub fn render_json(u: &Understanding) -> Value {
    let brief = |n: &Node| json!({"id": n.id, "title": n.title, "type": n.node_type, "kind": n.node_kind, "file": n.file_path, "line": n.start_line});
    let groups = |m: &BTreeMap<String, Vec<&Node>>| -> Value {
        m.iter().map(|(r, ns)| (r.clone(), json!({"count": ns.len(), "nodes": ns.iter().take(PER_RELATION).map(|n| brief(n)).collect::<Vec<_>>()}))).collect::<serde_json::Map<_, _>>().into()
    };
    match u {
        Understanding::NotFound => json!({"found": false}),
        Understanding::Ambiguous(c) => json!({"found": false, "candidates": c.iter().take(CANDIDATES).map(|n| brief(n)).collect::<Vec<_>>(), "total": c.len()}),
        Understanding::Found { node, outgoing, incoming, impact } => json!({
            "found": true, "node": brief(node), "status": format!("{:?}", node.status),
            "signature": node.signature, "description": node.description,
            "impact": impact, "outgoing": groups(outgoing), "incoming": groups(incoming),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Edge, Node};

    fn code(id: &str, title: &str, file: &str) -> Node {
        let mut n = Node::new(id, title);
        n.node_type = Some("code".into());
        n.node_kind = Some("Function".into());
        n.file_path = Some(file.into());
        n
    }

    fn g() -> Graph {
        let mut g = Graph::default();
        g.add_node(code("func:src/a.rs:alpha", "alpha", "src/a.rs"));
        g.add_node(code("func:src/b.rs:beta", "beta", "src/b.rs"));
        g.add_node(code("func:src/c.rs:gamma", "gamma", "src/c.rs"));
        g.add_node(code("func:src/d.rs:alpha_two", "alpha_two", "src/d.rs"));
        g.add_edge(Edge::new("func:src/b.rs:beta", "func:src/a.rs:alpha", "calls"));
        g.add_edge(Edge::new("func:src/c.rs:gamma", "func:src/b.rs:beta", "calls"));
        g
    }

    #[test]
    fn found_shows_both_directions_and_transitive_impact() {
        let g = g();
        let u = understand(&g, "beta");
        let Understanding::Found { node, outgoing, incoming, impact } = &u else { panic!("not found") };
        assert_eq!(node.id, "func:src/b.rs:beta");
        assert_eq!(outgoing["calls"][0].id, "func:src/a.rs:alpha");
        assert_eq!(incoming["calls"][0].id, "func:src/c.rs:gamma");
        assert_eq!(*impact, 1);
        let t = render_text(&u, "beta");
        assert!(t.contains("src/b.rs") && t.contains("uses / points to") && t.contains("used by"), "{t}");
        assert_eq!(render_json(&u)["impact"], 1);
    }

    #[test]
    fn not_found_and_exact_id_beats_fuzzy() {
        let g = g();
        assert!(matches!(understand(&g, "nothing-like-this"), Understanding::NotFound));
        assert!(matches!(understand(&g, "func:src/a.rs:alpha"), Understanding::Found { .. }));
    }
}
