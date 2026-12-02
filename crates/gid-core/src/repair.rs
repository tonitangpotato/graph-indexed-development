//! Graph repair: turn validator findings into actionable fixes.
//!
//! `validator` only detects issues. `repair` plans and applies safe fixes:
//! - **Orphan edges** (edges referencing missing nodes) — always safe to remove.
//! - **Orphan nodes** (nodes with no edges) — opt-in, restricted to "safe" node types
//!   (code/file nodes from extraction); user-authored nodes (task/issue/feature) are
//!   never auto-removed because "no edges yet" often means "not yet linked".
//! - **Duplicate nodes** (same ID appears multiple times in `graph.nodes`) — keep first
//!   occurrence, drop the rest. No edge rewriting needed: duplicate IDs already collide
//!   in lookups, so existing edges still resolve to the kept node.
//! - **Duplicate edges** (same `from`/`to`/`relation` triple) — drop extras, keep first.
//! - **Self-edges** (`from == to`) — always safe to remove.
//! - **Case-mismatched endpoints** (`ISS-052` when the node is `iss-052`, ISS-061) —
//!   rewritten to the one existing id that matches ignoring case. Such edges are
//!   never treated as orphans; if several ids match, the edge is reported only.
//!
//! Cycles are NOT auto-repaired: breaking a cycle requires choosing which edge to
//! drop, which is a domain decision the user must make.
//!
//! ## Two-phase design
//!
//! 1. [`plan_repair`] — pure analysis, returns a [`RepairPlan`] describing what would
//!    change. Use this for `--dry-run` and confirmation prompts.
//! 2. [`apply_repair`] — mutates the graph according to the plan, returns a
//!    [`RepairReport`] with counts. The caller is responsible for persisting (and for
//!    backing up the DB beforehand).

use crate::graph::{Edge, Graph};
use crate::validator::case_fold_index;
use std::collections::{HashMap, HashSet};

/// How an edge's endpoints resolve against the node set.
enum EdgeRefs {
    /// Both endpoints are existing node ids.
    Ok,
    /// Every unresolved endpoint matches exactly one node ignoring case.
    /// Carries the corrected (from, to).
    CaseFixable { from: String, to: String },
    /// No endpoint is truly missing, but at least one matches several ids
    /// ignoring case.
    CaseAmbiguous,
    /// At least one endpoint matches no node at all, even ignoring case.
    Missing,
}

fn classify_edge(
    edge: &Edge,
    ids: &HashSet<&str>,
    folded: &HashMap<String, Vec<String>>,
) -> EdgeRefs {
    // Some(Some(id)) = fixable to id; Some(None) = ambiguous; None = missing.
    let resolve = |id: &str| -> Option<Option<String>> {
        if ids.contains(id) {
            return Some(Some(id.to_string()));
        }
        match folded.get(&id.to_ascii_lowercase()).map(Vec::as_slice) {
            Some([one]) => Some(Some(one.clone())),
            Some(many) if many.len() > 1 => Some(None),
            _ => None,
        }
    };
    if ids.contains(edge.from.as_str()) && ids.contains(edge.to.as_str()) {
        return EdgeRefs::Ok;
    }
    match (resolve(&edge.from), resolve(&edge.to)) {
        (None, _) | (_, None) => EdgeRefs::Missing,
        (Some(Some(from)), Some(Some(to))) => EdgeRefs::CaseFixable { from, to },
        _ => EdgeRefs::CaseAmbiguous,
    }
}

/// Node types that are SAFE to auto-remove when orphaned (no edges).
///
/// Anything outside this list is considered user-authored (tasks, issues, features,
/// components) and an "orphan" status more likely means "not yet linked" than
/// "stale data". Such nodes are never auto-removed by repair.
const SAFE_ORPHAN_NODE_TYPES: &[&str] = &[
    "code", "file", "function", "method", "class", "module", "trait", "struct", "enum",
];

/// Which categories of issues should be repaired.
///
/// Each flag is independent — there is no implicit ordering or coupling. `--all` in
/// the CLI sets every flag.
#[derive(Debug, Clone, Default)]
pub struct RepairOptions {
    /// Remove edges that reference missing nodes (`missing_refs`).
    pub orphan_edges: bool,
    /// Remove nodes with no edges, restricted to [`SAFE_ORPHAN_NODE_TYPES`].
    pub orphan_nodes: bool,
    /// Drop duplicate node entries (same ID) — keep first occurrence.
    pub duplicate_nodes: bool,
    /// Drop duplicate edges (same from/to/relation triple) — keep first occurrence.
    pub duplicate_edges: bool,
    /// Remove self-referential edges (`from == to`).
    pub self_edges: bool,
    /// Rewrite edge endpoints that differ from exactly one existing node id
    /// only by case (`ISS-052` → `iss-052`, ISS-061). Ambiguous matches are
    /// reported, never rewritten.
    pub case_mismatch: bool,
}

impl RepairOptions {
    /// Enable all repair categories.
    pub fn all() -> Self {
        Self {
            orphan_edges: true,
            orphan_nodes: true,
            duplicate_nodes: true,
            duplicate_edges: true,
            self_edges: true,
            case_mismatch: true,
        }
    }

    /// True if at least one repair category is enabled.
    pub fn any(&self) -> bool {
        self.orphan_edges
            || self.orphan_nodes
            || self.duplicate_nodes
            || self.duplicate_edges
            || self.self_edges
            || self.case_mismatch
    }
}

/// What [`apply_repair`] would change. Generated by [`plan_repair`].
#[derive(Debug, Default, Clone)]
pub struct RepairPlan {
    /// Edges to remove because they reference a missing node. (from, to, relation)
    pub orphan_edges: Vec<(String, String, String)>,
    /// Node IDs to remove because they have no edges and are a safe type.
    pub orphan_nodes: Vec<String>,
    /// Node IDs that appear more than once; later occurrences will be dropped.
    pub duplicate_node_ids: Vec<String>,
    /// Edges that appear more than once; later occurrences will be dropped.
    /// (from, to, relation)
    pub duplicate_edges: Vec<(String, String, String)>,
    /// Self-edges to remove. (node, relation)
    pub self_edges: Vec<(String, String)>,
    /// Orphan nodes that were SKIPPED because their type is not in the safe list.
    /// Reported for transparency; not removed.
    pub skipped_unsafe_orphan_nodes: Vec<(String, String)>, // (id, node_type)
    /// Edges whose endpoint(s) will be rewritten to the existing node id that
    /// matches ignoring case. (from, to, relation, new_from, new_to)
    pub case_mismatch_edges: Vec<(String, String, String, String, String)>,
    /// Edges whose endpoint matches several existing ids ignoring case.
    /// Reported only: neither rewritten nor removed as orphans, because the
    /// relation is real and only its target is unclear. (from, to, relation)
    pub ambiguous_case_edges: Vec<(String, String, String)>,
}

impl RepairPlan {
    /// Total number of changes that would be applied.
    pub fn total_changes(&self) -> usize {
        self.orphan_edges.len()
            + self.orphan_nodes.len()
            + self.duplicate_node_ids.len()
            + self.duplicate_edges.len()
            + self.self_edges.len()
            + self.case_mismatch_edges.len()
    }

    /// True if the plan would not change the graph.
    pub fn is_empty(&self) -> bool {
        self.total_changes() == 0
    }
}

impl std::fmt::Display for RepairPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_empty()
            && self.skipped_unsafe_orphan_nodes.is_empty()
            && self.ambiguous_case_edges.is_empty()
        {
            return write!(f, "✓ Nothing to repair");
        }

        let mut lines = Vec::new();

        if !self.case_mismatch_edges.is_empty() {
            lines.push(format!(
                "• Rewrite {} edge(s) whose endpoint differs from an existing node only by case",
                self.case_mismatch_edges.len()
            ));
            for (from, to, rel, nf, nt) in self.case_mismatch_edges.iter().take(5) {
                lines.push(format!("    - {} → {} ({})  ⇒  {} → {}", from, to, rel, nf, nt));
            }
            if self.case_mismatch_edges.len() > 5 {
                lines.push(format!("    ... and {} more", self.case_mismatch_edges.len() - 5));
            }
        }
        if !self.ambiguous_case_edges.is_empty() {
            lines.push(format!(
                "ℹ Skipped {} edge(s) whose endpoint matches several node ids ignoring case (fix by hand):",
                self.ambiguous_case_edges.len()
            ));
            for (from, to, rel) in self.ambiguous_case_edges.iter().take(5) {
                lines.push(format!("    - {} → {} ({})", from, to, rel));
            }
        }
        if !self.orphan_edges.is_empty() {
            lines.push(format!(
                "• Remove {} orphan edge(s) (referencing missing nodes)",
                self.orphan_edges.len()
            ));
            for (from, to, rel) in self.orphan_edges.iter().take(5) {
                lines.push(format!("    - {} → {} ({})", from, to, rel));
            }
            if self.orphan_edges.len() > 5 {
                lines.push(format!("    ... and {} more", self.orphan_edges.len() - 5));
            }
        }
        if !self.orphan_nodes.is_empty() {
            lines.push(format!(
                "• Remove {} orphan node(s) (safe types only)",
                self.orphan_nodes.len()
            ));
            for id in self.orphan_nodes.iter().take(5) {
                lines.push(format!("    - {}", id));
            }
            if self.orphan_nodes.len() > 5 {
                lines.push(format!("    ... and {} more", self.orphan_nodes.len() - 5));
            }
        }
        if !self.duplicate_node_ids.is_empty() {
            lines.push(format!(
                "• Drop {} duplicate node entry/entries (keep first)",
                self.duplicate_node_ids.len()
            ));
            for id in self.duplicate_node_ids.iter().take(5) {
                lines.push(format!("    - {}", id));
            }
            if self.duplicate_node_ids.len() > 5 {
                lines.push(format!(
                    "    ... and {} more",
                    self.duplicate_node_ids.len() - 5
                ));
            }
        }
        if !self.duplicate_edges.is_empty() {
            lines.push(format!(
                "• Drop {} duplicate edge(s)",
                self.duplicate_edges.len()
            ));
            for (from, to, rel) in self.duplicate_edges.iter().take(5) {
                lines.push(format!("    - {} → {} ({})", from, to, rel));
            }
            if self.duplicate_edges.len() > 5 {
                lines.push(format!(
                    "    ... and {} more",
                    self.duplicate_edges.len() - 5
                ));
            }
        }
        if !self.self_edges.is_empty() {
            lines.push(format!("• Remove {} self-edge(s)", self.self_edges.len()));
            for (node, rel) in self.self_edges.iter().take(5) {
                lines.push(format!("    - {} → {} ({})", node, node, rel));
            }
            if self.self_edges.len() > 5 {
                lines.push(format!("    ... and {} more", self.self_edges.len() - 5));
            }
        }
        if !self.skipped_unsafe_orphan_nodes.is_empty() {
            lines.push(format!(
                "ℹ Skipped {} orphan node(s) (user-authored type, not auto-removable):",
                self.skipped_unsafe_orphan_nodes.len()
            ));
            for (id, ty) in self.skipped_unsafe_orphan_nodes.iter().take(5) {
                lines.push(format!("    - {} (type: {})", id, ty));
            }
            if self.skipped_unsafe_orphan_nodes.len() > 5 {
                lines.push(format!(
                    "    ... and {} more",
                    self.skipped_unsafe_orphan_nodes.len() - 5
                ));
            }
        }

        write!(
            f,
            "Repair plan ({} change(s)):\n{}",
            self.total_changes(),
            lines.join("\n")
        )
    }
}

/// What [`apply_repair`] actually changed.
#[derive(Debug, Default, Clone)]
pub struct RepairReport {
    pub orphan_edges_removed: usize,
    pub orphan_nodes_removed: usize,
    pub duplicate_nodes_merged: usize,
    pub duplicate_edges_removed: usize,
    pub self_edges_removed: usize,
    /// Edges whose mis-cased endpoint was rewritten to the real node id.
    /// Includes rewrites that turned out to duplicate an existing edge and
    /// were therefore dropped (counted in `case_mismatch_merged` too).
    pub case_mismatch_rewritten: usize,
    /// Subset of `case_mismatch_rewritten` that collapsed into an edge that
    /// already existed under the correct id.
    pub case_mismatch_merged: usize,
}

impl RepairReport {
    pub fn total(&self) -> usize {
        self.orphan_edges_removed
            + self.orphan_nodes_removed
            + self.duplicate_nodes_merged
            + self.duplicate_edges_removed
            + self.self_edges_removed
            + self.case_mismatch_rewritten
    }
}

impl std::fmt::Display for RepairReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.total() == 0 {
            return write!(f, "✓ No changes applied");
        }
        let parts = [
            ("orphan edges", self.orphan_edges_removed),
            ("orphan nodes", self.orphan_nodes_removed),
            ("duplicate nodes", self.duplicate_nodes_merged),
            ("duplicate edges", self.duplicate_edges_removed),
            ("self-edges", self.self_edges_removed),
        ];
        let mut lines = vec![format!("✓ Applied {} repair(s):", self.total())];
        if self.case_mismatch_rewritten > 0 {
            let merged = if self.case_mismatch_merged > 0 {
                format!(" ({} merged into an existing edge)", self.case_mismatch_merged)
            } else {
                String::new()
            };
            lines.push(format!(
                "  • {} case-mismatched edge endpoint(s) rewritten{}",
                self.case_mismatch_rewritten, merged
            ));
        }
        for (name, count) in parts {
            if count > 0 {
                lines.push(format!("  • {} {} removed", count, name));
            }
        }
        write!(f, "{}", lines.join("\n"))
    }
}

/// Build a repair plan from the current graph state.
///
/// This is read-only. The plan describes what [`apply_repair`] would do given the
/// same `opts`.
pub fn plan_repair(graph: &Graph, opts: &RepairOptions) -> RepairPlan {
    let mut plan = RepairPlan::default();

    // Index node IDs for lookups
    let node_ids: HashSet<&str> = graph.nodes.iter().map(|n| n.id.as_str()).collect();
    let folded = case_fold_index(graph);

    // ── Case-mismatched endpoints (ISS-061) ──
    // Planned whenever the category is on; ambiguous ones are always reported
    // because they also keep the edge out of the orphan list below.
    {
        let mut seen = HashSet::new();
        for edge in &graph.edges {
            match classify_edge(edge, &node_ids, &folded) {
                EdgeRefs::CaseFixable { from, to } if opts.case_mismatch => {
                    let key = (edge.from.clone(), edge.to.clone(), edge.relation.clone());
                    if seen.insert(key) {
                        plan.case_mismatch_edges.push((
                            edge.from.clone(),
                            edge.to.clone(),
                            edge.relation.clone(),
                            from,
                            to,
                        ));
                    }
                }
                EdgeRefs::CaseAmbiguous if opts.case_mismatch || opts.orphan_edges => {
                    let key = (edge.from.clone(), edge.to.clone(), edge.relation.clone());
                    if seen.insert(key.clone()) {
                        plan.ambiguous_case_edges.push(key);
                    }
                }
                _ => {}
            }
        }
    }

    // ── Orphan edges (edges with missing endpoints) ──
    // An endpoint that exists under a different case is NOT missing: deleting
    // that edge would destroy a real relation that `case_mismatch` can fix.
    if opts.orphan_edges {
        let mut seen = HashSet::new();
        for edge in &graph.edges {
            let missing = matches!(
                classify_edge(edge, &node_ids, &folded),
                EdgeRefs::Missing
            );
            if missing {
                let key = (edge.from.clone(), edge.to.clone(), edge.relation.clone());
                if seen.insert(key.clone()) {
                    plan.orphan_edges.push(key);
                }
            }
        }
    }

    // ── Orphan nodes (no edges) ──
    if opts.orphan_nodes {
        let connected: HashSet<&str> = graph
            .edges
            .iter()
            .flat_map(|e| [e.from.as_str(), e.to.as_str()])
            .collect();

        for node in &graph.nodes {
            if connected.contains(node.id.as_str()) {
                continue;
            }
            let ty = node.node_type.as_deref().unwrap_or("");
            if SAFE_ORPHAN_NODE_TYPES.contains(&ty) {
                plan.orphan_nodes.push(node.id.clone());
            } else {
                plan.skipped_unsafe_orphan_nodes
                    .push((node.id.clone(), ty.to_string()));
            }
        }
    }

    // ── Duplicate node IDs ──
    if opts.duplicate_nodes {
        let mut seen = HashSet::new();
        for node in &graph.nodes {
            if !seen.insert(node.id.as_str()) {
                plan.duplicate_node_ids.push(node.id.clone());
            }
        }
    }

    // ── Duplicate edges ──
    if opts.duplicate_edges {
        let mut seen = HashSet::new();
        for edge in &graph.edges {
            let key = (
                edge.from.as_str(),
                edge.to.as_str(),
                edge.relation.as_str(),
            );
            if !seen.insert(key) {
                plan.duplicate_edges.push((
                    edge.from.clone(),
                    edge.to.clone(),
                    edge.relation.clone(),
                ));
            }
        }
    }

    // ── Self-edges ──
    if opts.self_edges {
        for edge in &graph.edges {
            if edge.from == edge.to {
                plan.self_edges
                    .push((edge.from.clone(), edge.relation.clone()));
            }
        }
    }

    plan
}

/// Apply a repair plan to the graph in-place.
///
/// Order of operations is chosen to keep intermediate state coherent:
/// 1. Remove duplicate node entries (keep first occurrence of each ID).
/// 2. Remove duplicate edges (keep first occurrence of each triple).
/// 3. Remove self-edges.
/// 4. Remove orphan edges (must be after duplicate-edge dedup so we don't
///    double-count).
/// 5. Remove orphan nodes (last, since removing a node also cascades its edges
///    via `Graph::remove_node` — but by this point those edges are already gone).
///
/// Note: this re-derives the actual mutations from the *current* graph state rather
/// than blindly trusting the plan's IDs. This makes the operation idempotent and
/// safe even if the graph has changed slightly since planning. The plan's flags
/// determine WHICH categories to apply; the per-item lists are advisory.
pub fn apply_repair(graph: &mut Graph, plan: &RepairPlan) -> RepairReport {
    let mut report = RepairReport::default();

    // 0. Case-mismatched endpoints → rewrite to the real id. Runs first so the
    //    later steps see corrected endpoints. A rewrite that lands on an edge
    //    that already exists is dropped instead of creating a duplicate.
    if !plan.case_mismatch_edges.is_empty() {
        let node_ids: HashSet<String> = graph.nodes.iter().map(|n| n.id.clone()).collect();
        let ids: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        let folded = case_fold_index(graph);
        let mut existing: HashSet<(String, String, String)> = graph
            .edges
            .iter()
            .filter(|e| ids.contains(e.from.as_str()) && ids.contains(e.to.as_str()))
            .map(|e| (e.from.clone(), e.to.clone(), e.relation.clone()))
            .collect();
        let mut keep = Vec::with_capacity(graph.edges.len());
        for mut edge in std::mem::take(&mut graph.edges) {
            if let EdgeRefs::CaseFixable { from, to } = classify_edge(&edge, &ids, &folded) {
                report.case_mismatch_rewritten += 1;
                edge.from = from;
                edge.to = to;
                let key = (edge.from.clone(), edge.to.clone(), edge.relation.clone());
                if !existing.insert(key) {
                    report.case_mismatch_merged += 1;
                    continue;
                }
            }
            keep.push(edge);
        }
        graph.edges = keep;
    }

    // 1. Duplicate nodes — keep first, drop the rest.
    if !plan.duplicate_node_ids.is_empty() {
        let mut seen: HashSet<String> = HashSet::new();
        let before = graph.nodes.len();
        graph.nodes.retain(|n| seen.insert(n.id.clone()));
        report.duplicate_nodes_merged = before - graph.nodes.len();
    }

    // 2. Duplicate edges — keep first.
    if !plan.duplicate_edges.is_empty() {
        let mut seen: HashSet<(String, String, String)> = HashSet::new();
        let before = graph.edges.len();
        graph
            .edges
            .retain(|e| seen.insert((e.from.clone(), e.to.clone(), e.relation.clone())));
        report.duplicate_edges_removed = before - graph.edges.len();
    }

    // 3. Self-edges.
    if !plan.self_edges.is_empty() {
        let before = graph.edges.len();
        graph.edges.retain(|e| e.from != e.to);
        report.self_edges_removed = before - graph.edges.len();
    }

    // 4. Orphan edges (referencing missing nodes).
    if !plan.orphan_edges.is_empty() {
        let node_ids: HashSet<String> = graph.nodes.iter().map(|n| n.id.clone()).collect();
        let ids: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        let folded = case_fold_index(graph);
        let before = graph.edges.len();
        let keep: Vec<bool> = graph
            .edges
            .iter()
            .map(|e| !matches!(classify_edge(e, &ids, &folded), EdgeRefs::Missing))
            .collect();
        let mut it = keep.into_iter();
        graph.edges.retain(|_| it.next().unwrap_or(true));
        report.orphan_edges_removed = before - graph.edges.len();
    }

    // 5. Orphan nodes (safe types only — already filtered in the plan).
    for id in &plan.orphan_nodes {
        if graph.remove_node(id).is_some() {
            report.orphan_nodes_removed += 1;
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Edge, Node};

    fn code_node(id: &str) -> Node {
        let mut n = Node::new(id, id);
        n.node_type = Some("code".to_string());
        n
    }

    fn task_node(id: &str) -> Node {
        let mut n = Node::new(id, id);
        n.node_type = Some("task".to_string());
        n
    }

    #[test]
    fn plan_orphan_edges_finds_missing_endpoints() {
        let mut g = Graph::new();
        g.add_node(Node::new("a", "A"));
        // Edge to missing 'b'
        g.edges.push(Edge::depends_on("a", "b"));

        let opts = RepairOptions { orphan_edges: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        assert_eq!(plan.orphan_edges.len(), 1);
        assert_eq!(
            plan.orphan_edges[0],
            ("a".into(), "b".into(), "depends_on".into())
        );
    }

    #[test]
    fn apply_orphan_edges_removes_them() {
        let mut g = Graph::new();
        g.add_node(Node::new("a", "A"));
        g.edges.push(Edge::depends_on("a", "missing"));
        g.edges.push(Edge::depends_on("missing2", "a"));
        assert_eq!(g.edges.len(), 2);

        let opts = RepairOptions { orphan_edges: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.orphan_edges_removed, 2);
        assert_eq!(g.edges.len(), 0);
    }

    #[test]
    fn orphan_nodes_only_removes_safe_types() {
        let mut g = Graph::new();
        g.add_node(code_node("file:foo.rs")); // safe — orphan
        g.add_node(task_node("iss-001")); // unsafe — orphan but skipped
        g.add_node(code_node("file:bar.rs")); // connected
        g.add_node(code_node("file:baz.rs")); // connected target
        g.add_edge(Edge::depends_on("file:bar.rs", "file:baz.rs"));

        let opts = RepairOptions { orphan_nodes: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        assert_eq!(plan.orphan_nodes, vec!["file:foo.rs".to_string()]);
        assert_eq!(plan.skipped_unsafe_orphan_nodes.len(), 1);
        assert_eq!(plan.skipped_unsafe_orphan_nodes[0].0, "iss-001");

        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.orphan_nodes_removed, 1);
        // Task node MUST still exist
        assert!(g.nodes.iter().any(|n| n.id == "iss-001"));
        assert!(!g.nodes.iter().any(|n| n.id == "file:foo.rs"));
    }

    #[test]
    fn duplicate_nodes_keep_first() {
        let mut g = Graph::new();
        g.nodes.push(Node::new("a", "First"));
        g.nodes.push(Node::new("a", "Second"));
        g.nodes.push(Node::new("a", "Third"));
        g.add_node(Node::new("b", "B"));

        let opts = RepairOptions { duplicate_nodes: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        assert_eq!(plan.duplicate_node_ids.len(), 2); // "a" duplicated twice

        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.duplicate_nodes_merged, 2);
        assert_eq!(g.nodes.iter().filter(|n| n.id == "a").count(), 1);
        // First occurrence kept
        assert_eq!(g.nodes.iter().find(|n| n.id == "a").unwrap().title, "First");
    }

    #[test]
    fn duplicate_edges_keep_first() {
        let mut g = Graph::new();
        g.add_node(Node::new("a", "A"));
        g.add_node(Node::new("b", "B"));
        // Bypass add_edge dedup by pushing directly
        g.edges.push(Edge::depends_on("a", "b"));
        g.edges.push(Edge::depends_on("a", "b"));
        g.edges.push(Edge::depends_on("a", "b"));

        let opts = RepairOptions { duplicate_edges: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        assert_eq!(plan.duplicate_edges.len(), 2);

        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.duplicate_edges_removed, 2);
        assert_eq!(g.edges.len(), 1);
    }

    #[test]
    fn self_edges_removed() {
        let mut g = Graph::new();
        g.add_node(Node::new("a", "A"));
        g.add_node(Node::new("b", "B"));
        g.edges.push(Edge::depends_on("a", "a"));
        g.add_edge(Edge::depends_on("a", "b"));

        let opts = RepairOptions { self_edges: true, ..Default::default() };
        let plan = plan_repair(&g, &opts);
        assert_eq!(plan.self_edges.len(), 1);

        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.self_edges_removed, 1);
        assert_eq!(g.edges.len(), 1);
    }

    #[test]
    fn empty_plan_is_noop() {
        let mut g = Graph::new();
        g.add_node(Node::new("a", "A"));
        g.add_node(Node::new("b", "B"));
        g.add_edge(Edge::depends_on("a", "b"));

        let opts = RepairOptions::all();
        let plan = plan_repair(&g, &opts);
        assert!(plan.is_empty());

        let report = apply_repair(&mut g, &plan);
        assert_eq!(report.total(), 0);
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
    }

    #[test]
    fn all_options_combined() {
        let mut g = Graph::new();
        g.add_node(code_node("file:a.rs"));
        g.add_node(code_node("file:b.rs"));
        g.add_node(code_node("file:orphan.rs"));
        g.nodes.push(code_node("file:a.rs")); // duplicate
        g.add_edge(Edge::depends_on("file:a.rs", "file:b.rs"));
        g.edges.push(Edge::depends_on("file:a.rs", "file:b.rs")); // duplicate edge
        g.edges.push(Edge::depends_on("file:b.rs", "missing")); // orphan edge
        g.edges.push(Edge::depends_on("file:a.rs", "file:a.rs")); // self-edge

        let opts = RepairOptions::all();
        let plan = plan_repair(&g, &opts);
        let report = apply_repair(&mut g, &plan);

        assert_eq!(report.duplicate_nodes_merged, 1);
        assert_eq!(report.duplicate_edges_removed, 1);
        assert_eq!(report.self_edges_removed, 1);
        assert_eq!(report.orphan_edges_removed, 1);
        assert_eq!(report.orphan_nodes_removed, 1);

        // After repair: 2 nodes (a, b), 1 edge (a -> b)
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);

        // Re-validate: should be clean now
        let opts = RepairOptions::all();
        let replan = plan_repair(&g, &opts);
        assert!(
            replan.is_empty(),
            "graph should be clean after repair, got: {}",
            replan
        );
    }

    #[test]
    fn plan_display_when_empty() {
        let plan = RepairPlan::default();
        assert!(plan.is_empty());
        assert_eq!(plan.to_string(), "✓ Nothing to repair");
    }

    #[test]
    fn plan_display_truncates_long_lists() {
        let mut plan = RepairPlan::default();
        for i in 0..10 {
            plan.orphan_edges.push((
                format!("a{}", i),
                format!("b{}", i),
                "depends_on".into(),
            ));
        }
        let s = plan.to_string();
        assert!(s.contains("Remove 10 orphan edge"));
        assert!(s.contains("and 5 more"));
    }

    #[test]
    fn report_display_zero() {
        let r = RepairReport::default();
        assert_eq!(r.to_string(), "✓ No changes applied");
    }

    #[test]
    fn options_any_and_all() {
        assert!(!RepairOptions::default().any());
        assert!(RepairOptions::all().any());
        let opts = RepairOptions { orphan_edges: true, ..Default::default() };
        assert!(opts.any());
    }
}
