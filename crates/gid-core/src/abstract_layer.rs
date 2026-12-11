//! The abstract layer (docs/DESIGN-abstract-layer.md §2, §4.1, §5.2): what
//! the repository *is*, above the code — components with a responsibility
//! and a boundary, guards (what must / must not be done, and why), decisions
//! (why A and not B), goals. All are graph nodes in `graph.db`; this module
//! gives them a schema, drafts components from the code layer, validates
//! them against it, and renders the one-page brief a new agent reads first.
//!
//! Node ids: `comp:<slug>`, `guard:<slug>`, `dec:<slug>`, `goal:<slug>`.
//! `node_type` = component | guard | decision | goal. Structured fields live
//! in `metadata` (serde_json), the prose in `description`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::graph::{Edge, Graph, Node, NodeStatus};

pub const COMPONENT: &str = "component";
pub const GUARD: &str = "guard";
pub const DECISION: &str = "decision";
pub const GOAL: &str = "goal";

/// Authored abstract nodes. Infomap's `infer:component:*` clusters are also
/// typed `component` but are machine output (input to drafting), not the layer.
pub fn is_abstract(n: &Node) -> bool {
    matches!(n.node_type.as_deref(), Some(COMPONENT | GUARD | DECISION | GOAL)) && !n.id.starts_with("infer:")
}

fn meta<'a, T: serde::de::DeserializeOwned>(n: &'a Node, k: &str) -> Option<T> {
    n.metadata.get(k).and_then(|v| serde_json::from_value(v.clone()).ok())
}
fn strs(n: &Node, k: &str) -> Vec<String> { meta::<Vec<String>>(n, k).unwrap_or_default() }

// ── Component ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Component {
    pub id: String,
    pub title: String,
    pub responsibility: String,
    /// Files (relative to the extract root) this component owns.
    #[serde(default)] pub owns: Vec<String>,
    /// What it deliberately does not do.
    #[serde(default)] pub not: Vec<String>,
    /// Symbols others are meant to call (checked against the code layer).
    #[serde(default)] pub interface: Vec<String>,
    #[serde(default)] pub depends_on: Vec<String>,
    /// Drafted by a model and not yet confirmed by a person: shown in the UI,
    /// never injected into an agent's context.
    #[serde(default)] pub draft: bool,
}

impl Component {
    pub fn from_node(n: &Node) -> Option<Component> {
        if n.node_type.as_deref() != Some(COMPONENT) || n.id.starts_with("infer:") { return None; }
        Some(Component {
            id: n.id.clone(), title: n.title.clone(), responsibility: n.description.clone().unwrap_or_default(),
            owns: strs(n, "owns"), not: strs(n, "not"), interface: strs(n, "interface"), depends_on: strs(n, "depends_on"),
            draft: meta(n, "draft").unwrap_or(false),
        })
    }
    pub fn to_node(&self) -> Node {
        let mut n = Node::new(&self.id, &self.title);
        n.node_type = Some(COMPONENT.into());
        n.status = NodeStatus::Done;
        n.description = Some(self.responsibility.clone());
        n.source = Some("abstract".into());
        n.metadata.insert("owns".into(), json!(self.owns));
        if !self.not.is_empty() { n.metadata.insert("not".into(), json!(self.not)); }
        if !self.interface.is_empty() { n.metadata.insert("interface".into(), json!(self.interface)); }
        if !self.depends_on.is_empty() { n.metadata.insert("depends_on".into(), json!(self.depends_on)); }
        if self.draft { n.metadata.insert("draft".into(), json!(true)); }
        n
    }
    /// Edges the component implies: `owns` to files, `depends_on` to components.
    pub fn edges(&self) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.owns.iter().map(|f| Edge::new(&self.id, &format!("file:{f}"), "owns")).collect();
        v.extend(self.depends_on.iter().map(|d| Edge::new(&self.id, d, "depends_on")));
        v
    }
}

// ── Guard ────────────────────────────────────────────────────────────────

/// A machine-checkable form of a guard. Optional; prose-only guards are fine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GuardCheck {
    /// Fully-qualified function names that must not be called…
    #[serde(default)] pub forbid_call: Vec<String>,
    /// …except from these files / symbols.
    #[serde(default)] pub allow_in: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Guard {
    pub id: String,
    pub text: String,
    pub why: String,
    /// Components it applies to; empty = whole project.
    #[serde(default)] pub scope: Vec<String>,
    #[serde(default)] pub check: Option<GuardCheck>,
    #[serde(default)] pub source: Option<String>,
    #[serde(default)] pub since: Option<String>,
}

impl Guard {
    pub fn from_node(n: &Node) -> Option<Guard> {
        if n.node_type.as_deref() != Some(GUARD) { return None; }
        Some(Guard {
            id: n.id.clone(), text: n.title.clone(), why: n.description.clone().unwrap_or_default(),
            scope: strs(n, "scope"), check: meta(n, "check"),
            source: meta(n, "source"), since: meta(n, "since"),
        })
    }
    pub fn to_node(&self) -> Node {
        let mut n = Node::new(&self.id, &self.text);
        n.node_type = Some(GUARD.into());
        n.status = NodeStatus::Done;
        n.description = Some(self.why.clone());
        n.source = Some("abstract".into());
        if !self.scope.is_empty() { n.metadata.insert("scope".into(), json!(self.scope)); }
        if let Some(c) = &self.check { n.metadata.insert("check".into(), json!(c)); }
        if let Some(s) = &self.source { n.metadata.insert("source".into(), json!(s)); }
        if let Some(s) = &self.since { n.metadata.insert("since".into(), json!(s)); }
        n
    }
    pub fn edges(&self) -> Vec<Edge> { self.scope.iter().map(|c| Edge::new(&self.id, c, "scopes")).collect() }
}

// ── Decision ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    pub id: String,
    pub title: String,
    pub chosen: String,
    #[serde(default)] pub rejected: Vec<String>,
    pub why: String,
    #[serde(default)] pub affects: Vec<String>,
    #[serde(default)] pub source: Option<String>,
    #[serde(default)] pub date: Option<String>,
    #[serde(default)] pub supersedes: Option<String>,
}

impl Decision {
    pub fn from_node(n: &Node) -> Option<Decision> {
        if n.node_type.as_deref() != Some(DECISION) { return None; }
        Some(Decision {
            id: n.id.clone(), title: n.title.clone(), why: n.description.clone().unwrap_or_default(),
            chosen: meta(n, "chosen").unwrap_or_default(), rejected: strs(n, "rejected"), affects: strs(n, "affects"),
            source: meta(n, "source"), date: meta(n, "date"), supersedes: meta(n, "supersedes"),
        })
    }
    pub fn to_node(&self) -> Node {
        let mut n = Node::new(&self.id, &self.title);
        n.node_type = Some(DECISION.into());
        n.status = NodeStatus::Done;
        n.description = Some(self.why.clone());
        n.source = Some("abstract".into());
        n.metadata.insert("chosen".into(), json!(self.chosen));
        if !self.rejected.is_empty() { n.metadata.insert("rejected".into(), json!(self.rejected)); }
        if !self.affects.is_empty() { n.metadata.insert("affects".into(), json!(self.affects)); }
        for (k, v) in [("source", &self.source), ("date", &self.date), ("supersedes", &self.supersedes)] {
            if let Some(v) = v { n.metadata.insert(k.into(), json!(v)); }
        }
        n
    }
    pub fn edges(&self) -> Vec<Edge> {
        let mut v: Vec<Edge> = self.affects.iter().map(|c| Edge::new(&self.id, c, "affects")).collect();
        if let Some(s) = &self.supersedes { v.push(Edge::new(&self.id, s, "supersedes")); }
        v
    }
}

// ── Goal ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Goal {
    pub id: String,
    pub text: String,
    #[serde(default)] pub acceptance: Option<String>,
    #[serde(default)] pub status: Option<String>,
    #[serde(default)] pub source: Option<String>,
    /// Test names / e2e check names that guard this goal.
    #[serde(default)] pub verified_by: Vec<String>,
}

impl Goal {
    pub fn from_node(n: &Node) -> Option<Goal> {
        if n.node_type.as_deref() != Some(GOAL) { return None; }
        Some(Goal {
            id: n.id.clone(), text: n.title.clone(), acceptance: n.description.clone().filter(|d| !d.is_empty()),
            status: Some(n.status.to_string()), source: meta(n, "source"), verified_by: strs(n, "verified_by"),
        })
    }
    pub fn to_node(&self) -> Node {
        let mut n = Node::new(&self.id, &self.text);
        n.node_type = Some(GOAL.into());
        n.status = self.status.as_deref().and_then(|s| s.parse().ok()).unwrap_or(NodeStatus::Todo);
        n.description = self.acceptance.clone();
        n.source = Some("abstract".into());
        if let Some(s) = &self.source { n.metadata.insert("source".into(), json!(s)); }
        if !self.verified_by.is_empty() { n.metadata.insert("verified_by".into(), json!(self.verified_by)); }
        n
    }
    pub fn edges(&self) -> Vec<Edge> { self.verified_by.iter().map(|t| Edge::new(&self.id, t, "verified_by")).collect() }
}

/// Put a node and its implied edges into the graph (replacing an existing
/// node of the same id; edges deduplicated).
pub fn upsert(g: &mut Graph, node: Node, edges: Vec<Edge>) {
    let id = node.id.clone();
    if let Some(existing) = g.get_node_mut(&id) { *existing = node; } else { g.add_node(node); }
    // Drop this node's old outgoing abstract edges, then add the new set.
    g.edges.retain(|e| !(e.from == id && matches!(e.relation.as_str(), "owns" | "depends_on" | "scopes" | "affects" | "supersedes" | "verified_by")));
    for e in edges { g.add_edge_dedup(e); }
}

// ── Reading ──────────────────────────────────────────────────────────────

#[derive(Debug, Default, Serialize)]
pub struct Layer {
    pub components: Vec<Component>,
    pub guards: Vec<Guard>,
    pub decisions: Vec<Decision>,
    pub goals: Vec<Goal>,
}

pub fn read(g: &Graph) -> Layer {
    let mut l = Layer::default();
    for n in &g.nodes {
        if let Some(c) = Component::from_node(n) { l.components.push(c); }
        else if let Some(x) = Guard::from_node(n) { l.guards.push(x); }
        else if let Some(x) = Decision::from_node(n) { l.decisions.push(x); }
        else if let Some(x) = Goal::from_node(n) { l.goals.push(x); }
    }
    l.components.sort_by(|a, b| a.id.cmp(&b.id));
    l.guards.sort_by(|a, b| a.id.cmp(&b.id));
    l.decisions.sort_by(|a, b| b.date.cmp(&a.date).then(a.id.cmp(&b.id)));
    l.goals.sort_by(|a, b| a.id.cmp(&b.id));
    l
}

/// Component owning `file` (relative to the extract root), if any.
pub fn component_of<'a>(l: &'a Layer, file: &str) -> Option<&'a Component> {
    l.components.iter().find(|c| c.owns.iter().any(|f| f == file))
}

/// Guards that apply when touching these components (empty scope = always).
pub fn guards_in_scope<'a>(l: &'a Layer, comps: &BTreeSet<String>) -> Vec<&'a Guard> {
    l.guards.iter().filter(|g| g.scope.is_empty() || g.scope.iter().any(|c| comps.contains(c))).collect()
}

/// "Library::open(path) -> X" → "open"; "a / b / c" → "a"; `fn x` → "x".
fn bare_symbol(sym: &str) -> &str {
    let bare = sym.split('(').next().unwrap_or(sym).trim().trim_start_matches("fn ").trim_start_matches("pub ");
    bare.rsplit("::").next().unwrap_or(bare).split(" / ").next().unwrap_or(bare).rsplit('.').next().unwrap_or(bare).trim()
}

/// Names a code node answers to (title and last id segment).
fn code_names(g: &Graph) -> BTreeSet<String> {
    g.nodes.iter().filter(|n| n.node_type.as_deref() == Some("code"))
        .flat_map(|n| { let mut v = vec![n.title.clone()]; if let Some(l) = n.id.rsplit(':').next() { v.push(l.to_string()); } v })
        .collect()
}

// ── Promoting drafts by rule (potato 2026-12-07) ──────────────────────────

/// A component owning more files than this is a cluster, not a component.
pub const PROMOTE_MAX_FILES: usize = 40;

/// Why a draft is not promoted; empty = it passes.
pub fn promotion_blockers(c: &Component, files: &BTreeSet<&str>, names: &BTreeSet<String>, taken: &BTreeMap<String, String>) -> Vec<String> {
    let mut b = Vec::new();
    if c.responsibility.trim().len() < 10 { b.push("no responsibility written".into()); }
    if c.owns.is_empty() { b.push("owns no files".into()); }
    if c.owns.len() > PROMOTE_MAX_FILES { b.push(format!("owns {} files (max {PROMOTE_MAX_FILES})", c.owns.len())); }
    let missing: Vec<&String> = c.owns.iter().filter(|f| !files.contains(f.as_str())).collect();
    if !missing.is_empty() { b.push(format!("{} owned file(s) not in the code graph, e.g. {}", missing.len(), missing[0])); }
    if c.interface.is_empty() { b.push("no interface listed".into()); }
    let gone: Vec<&String> = c.interface.iter().filter(|s| !names.contains(bare_symbol(s))).collect();
    if !gone.is_empty() { b.push(format!("{} interface symbol(s) not found, e.g. {}", gone.len(), gone[0])); }
    let clash: Vec<String> = c.owns.iter().filter_map(|f| taken.get(f).map(|o| format!("{f} ({o})"))).take(3).collect();
    if !clash.is_empty() { b.push(format!("files already owned by a confirmed component: {}", clash.join(", "))); }
    b
}

#[derive(Debug, Default, Serialize)]
pub struct Promotion { pub promoted: Vec<String>, pub kept: Vec<(String, Vec<String>)> }

/// Promote every draft that passes [`promotion_blockers`], smallest first so
/// a focused component claims its files before a broad one. Needs a code
/// layer (no code graph = nothing can be checked = nothing promoted).
pub fn promote_drafts(g: &mut Graph) -> Promotion {
    let mut out = Promotion::default();
    let files_owned: BTreeSet<String> = g.nodes.iter().filter(|n| n.id.starts_with("file:")).map(|n| n.id[5..].to_string()).collect();
    if files_owned.is_empty() { return out; }
    let files: BTreeSet<&str> = files_owned.iter().map(String::as_str).collect();
    let names = code_names(g);
    let l = read(g);
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    for c in l.components.iter().filter(|c| !c.draft) { for f in &c.owns { taken.insert(f.clone(), c.id.clone()); } }
    let mut drafts: Vec<Component> = l.components.into_iter().filter(|c| c.draft).collect();
    drafts.sort_by_key(|c| (c.owns.len(), c.id.clone()));
    for c in drafts {
        let b = promotion_blockers(&c, &files, &names, &taken);
        if b.is_empty() {
            for f in &c.owns { taken.insert(f.clone(), c.id.clone()); }
            if confirm(g, &c.id, None).is_ok() { out.promoted.push(c.id); }
        } else {
            out.kept.push((c.id, b));
        }
    }
    out
}

// ── Confirming a draft (§4.1) ─────────────────────────────────────────────

/// Confirm a drafted component: drop `draft`, optionally give it a person's
/// id (`comp:` prefix added when missing; edges re-pointed). Returns the
/// final id. Shared by `gid abstract confirm` and the Workbench.
pub fn confirm(g: &mut Graph, id: &str, new_id: Option<&str>) -> Result<String, String> {
    let mut c = g.get_node(id).and_then(Component::from_node).ok_or_else(|| format!("no component {id}"))?;
    c.draft = false;
    if let Some(nid) = new_id.map(str::trim).filter(|s| !s.is_empty()) {
        let nid = if nid.starts_with("comp:") { nid.to_string() } else { format!("comp:{nid}") };
        if nid != id {
            if g.get_node(&nid).is_some() { return Err(format!("{nid} already exists")); }
            for e in g.edges.iter_mut() { if e.from == id { e.from = nid.clone(); } if e.to == id { e.to = nid.clone(); } }
            g.nodes.retain(|n| n.id != id);
            c.id = nid;
        }
    }
    let out = c.id.clone();
    upsert(g, c.to_node(), c.edges());
    Ok(out)
}

// ── Why (§5.3): component, decisions and guards behind a file or symbol ──

pub struct Why<'a> {
    /// What the reference resolved to: (file, symbol id if a symbol was given).
    pub file: String,
    pub symbol: Option<String>,
    pub component: Option<&'a Component>,
    pub guards: Vec<&'a Guard>,
    pub decisions: Vec<&'a Decision>,
}

/// Resolve a file path (relative to the extract root, or ending in one) or a
/// symbol to its component, then the guards in scope and the decisions that
/// affect it. Project-wide guards / decisions (empty scope / affects) are
/// included. `None` when the reference matches neither a file nor a code node.
pub fn why<'a>(g: &Graph, l: &'a Layer, reference: &str) -> Option<Why<'a>> {
    let r = reference.trim().trim_start_matches("./").trim_start_matches("file:");
    let owned = |f: &str| l.components.iter().flat_map(|c| c.owns.iter()).find(|o| o.as_str() == f || f.ends_with(&format!("/{o}")) || o.ends_with(&format!("/{f}"))).cloned();
    let (file, symbol) = if let Some(f) = owned(r) {
        (f, None)
    } else if let Some(n) = g.get_node(&format!("file:{r}")) {
        (n.file_path.clone().unwrap_or_else(|| r.to_string()), None)
    } else {
        let n = g.resolve_node(reference).into_iter().find(|n| n.file_path.is_some() && n.node_type.as_deref() == Some("code"))?;
        let f = n.file_path.clone()?;
        (owned(&f).unwrap_or(f), (!n.id.starts_with("file:")).then(|| n.id.clone()))
    };
    let component = component_of(l, &file).filter(|c| !c.draft);
    let comps: BTreeSet<String> = component.iter().map(|c| c.id.clone()).collect();
    let guards = guards_in_scope(l, &comps);
    let decisions = l.decisions.iter().filter(|d| d.affects.is_empty() || d.affects.iter().any(|a| comps.contains(a))).collect();
    Some(Why { file, symbol, component, guards, decisions })
}

pub fn render_why(w: &Why) -> String {
    let mut s = match &w.symbol { Some(sym) => format!("{sym}\n  in {}\n", w.file), None => format!("{}\n", w.file) };
    match w.component {
        Some(c) => {
            s.push_str(&format!("component: {} `{}` — {}\n", c.title, c.id, c.responsibility));
            if !c.not.is_empty() { s.push_str(&format!("  not: {}\n", c.not.join("; "))); }
            if !c.interface.is_empty() { s.push_str(&format!("  interface: {}\n", c.interface.join(" · "))); }
        }
        None => s.push_str("component: none confirmed (gid abstract list shows drafts; gid abstract confirm <id>)\n"),
    }
    if w.guards.is_empty() { s.push_str("guards: none\n"); } else {
        s.push_str("guards:\n");
        for gd in &w.guards { s.push_str(&format!("  - {} — {}{}\n", gd.text, gd.why, if gd.scope.is_empty() { " (project-wide)" } else { "" })); }
    }
    if w.decisions.is_empty() { s.push_str("decisions: none\n"); } else {
        s.push_str("decisions:\n");
        for d in &w.decisions {
            s.push_str(&format!("  - {}{}: chose {}. Why: {}", d.title, d.date.as_deref().map(|x| format!(" ({x})")).unwrap_or_default(), d.chosen, d.why));
            if !d.rejected.is_empty() { s.push_str(&format!(" Rejected: {}.", d.rejected.join("; "))); }
            s.push('\n');
        }
    }
    s
}

// ── Validation against the code layer (§4.2) ─────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Problem { pub node: String, pub kind: String, pub detail: String }

pub fn validate(g: &Graph) -> Vec<Problem> {
    let l = read(g);
    let files: BTreeSet<&str> = g.nodes.iter().filter(|n| n.id.starts_with("file:")).map(|n| &n.id[5..]).collect();
    let code_names: BTreeSet<String> = g.nodes.iter()
        .filter(|n| n.node_type.as_deref() == Some("code"))
        .flat_map(|n| {
            // `func:a.rs:name` → name, `a.rs::name`; class/method likewise
            let mut v = vec![n.title.clone()];
            if let Some(last) = n.id.rsplit(':').next() { v.push(last.to_string()); }
            v
        }).collect();
    let comp_ids: BTreeSet<&str> = l.components.iter().map(|c| c.id.as_str()).collect();
    let mut out = Vec::new();
    let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
    // Drafts are proposals: they may overlap confirmed components without
    // that being a problem (the person picks one when confirming).
    for c in l.components.iter().filter(|c| !c.draft) {
        for f in &c.owns {
            if !files.is_empty() && !files.contains(f.as_str()) {
                out.push(Problem { node: c.id.clone(), kind: "owns-missing".into(), detail: format!("{f} is not in the code graph") });
            }
            if let Some(prev) = owner.insert(f, &c.id) {
                out.push(Problem { node: c.id.clone(), kind: "owns-twice".into(), detail: format!("{f} also owned by {prev}") });
            }
        }
        if c.draft { continue; }
        for sym in &c.interface {
            // "Library::open(path) -> X" → "open"; "a / b / c" → first; `fn x` → x
            let last = bare_symbol(sym);
            if !code_names.is_empty() && !code_names.contains(last) {
                out.push(Problem { node: c.id.clone(), kind: "interface-missing".into(), detail: format!("{sym} not found in the code graph") });
            }
        }
        for d in &c.depends_on {
            if !comp_ids.contains(d.as_str()) { out.push(Problem { node: c.id.clone(), kind: "depends-unknown".into(), detail: format!("{d} is not a component") }); }
        }
    }
    // Files in the code layer nobody owns (only when confirmed components exist).
    if l.components.iter().any(|c| !c.draft) {
        let unowned: Vec<&str> = files.iter().copied().filter(|f| !owner.contains_key(f) && !is_support_path(f)).collect();
        if !unowned.is_empty() {
            out.push(Problem { node: "(components)".into(), kind: "unowned-files".into(), detail: format!("{} files belong to no component: {}{}", unowned.len(), unowned.iter().take(8).cloned().collect::<Vec<_>>().join(", "), if unowned.len() > 8 { ", …" } else { "" }) });
        }
    }
    for gd in &l.guards {
        for s in &gd.scope { if !comp_ids.contains(s.as_str()) { out.push(Problem { node: gd.id.clone(), kind: "scope-unknown".into(), detail: format!("{s} is not a component") }); } }
        if let Some(chk) = &gd.check { out.extend(check_guard(g, gd, chk)); }
    }
    for d in &l.decisions {
        for a in &d.affects { if !comp_ids.contains(a.as_str()) { out.push(Problem { node: d.id.clone(), kind: "affects-unknown".into(), detail: format!("{a} is not a component") }); } }
    }
    out
}

/// `forbid_call`: a `calls` edge into a forbidden symbol from a file not in
/// `allow_in` is a violation (reported as a problem of kind `guard-violated`).
fn check_guard(g: &Graph, gd: &Guard, chk: &GuardCheck) -> Vec<Problem> {
    let mut out = Vec::new();
    let forbidden: Vec<&str> = chk.forbid_call.iter().map(|s| s.rsplit("::").next().unwrap_or(s)).collect();
    let targets: BTreeSet<&str> = g.nodes.iter()
        .filter(|n| n.node_type.as_deref() == Some("code") && forbidden.iter().any(|f| n.title == *f || n.id.ends_with(&format!(":{f}"))))
        .map(|n| n.id.as_str()).collect();
    if targets.is_empty() { return out; }
    let file_of = |id: &str| g.get_node(id).and_then(|n| n.file_path.clone()).unwrap_or_default();
    for e in g.edges.iter().filter(|e| e.relation == "calls" && targets.contains(e.to.as_str())) {
        let f = file_of(&e.from);
        let allowed = chk.allow_in.iter().any(|a| f.contains(a) || e.from.contains(a));
        if !allowed {
            out.push(Problem { node: gd.id.clone(), kind: "guard-violated".into(), detail: format!("{} ({f}) calls {}", e.from, e.to) });
        }
    }
    out
}

// ── Drafting components from the code layer (§4.1) ───────────────────────

/// What the drafter hands the model for one cluster.
#[derive(Debug, Clone, Serialize)]
pub struct ClusterInput {
    pub id: String,
    pub files: Vec<String>,
    /// Public symbols per file (name + signature), capped.
    pub public: Vec<String>,
}

/// Infomap components already in the graph (`infer:component:*`) → inputs.
pub fn cluster_inputs(g: &Graph, max_symbols: usize) -> Vec<ClusterInput> {
    let mut out = Vec::new();
    for c in g.nodes.iter().filter(|n| n.id.starts_with("infer:component:")) {
        let files: Vec<String> = g.edges.iter()
            .filter(|e| e.from == c.id && e.to.starts_with("file:"))
            .map(|e| e.to[5..].to_string()).collect();
        if files.is_empty() { continue; }
        let fset: BTreeSet<&str> = files.iter().map(String::as_str).collect();
        let mut public: Vec<String> = g.nodes.iter()
            .filter(|n| n.node_type.as_deref() == Some("code") && n.file_path.as_deref().is_some_and(|f| fset.contains(f)))
            .filter(|n| matches!(n.visibility.as_deref(), Some("pub" | "public" | "pub(crate)")))
            .map(|n| format!("{}: {}", n.file_path.clone().unwrap_or_default(), n.signature.clone().unwrap_or_else(|| n.title.clone())))
            .collect();
        public.sort(); public.truncate(max_symbols);
        out.push(ClusterInput { id: c.id.clone(), files, public });
    }
    out.sort_by(|a, b| b.files.len().cmp(&a.files.len()));
    out
}

pub const DRAFT_SYSTEM: &str = "You name and describe one component of a codebase from its files and public symbols. \
Answer with ONE JSON object, nothing else: {\"slug\": kebab-case id (short, stable, e.g. \"kb\", \"share\", \"llm-router\"), \
\"title\": human name (same language as the code comments; Chinese if they are Chinese), \
\"responsibility\": one or two sentences — what it is for, \
\"not\": [0–3 things it deliberately does not do], \
\"interface\": [3–8 symbols others are meant to call, as written in the code], \
\"depends_on_hint\": [other directories/areas it clearly relies on]}. \
No markdown fences.";

pub fn draft_prompt(c: &ClusterInput) -> String {
    format!("Files ({}):\n{}\n\nPublic symbols ({}):\n{}\n", c.files.len(), c.files.join("\n"), c.public.len(), c.public.join("\n"))
}

/// Model reply → a draft component (`draft: true`). `taken` avoids id clashes.
pub fn parse_draft(reply: &str, c: &ClusterInput, taken: &BTreeSet<String>) -> Option<Component> {
    let s = reply.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    let v: Value = serde_json::from_str(s).ok()?;
    let slug0 = v["slug"].as_str().unwrap_or("component").to_lowercase();
    let slug0: String = slug0.chars().map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' }).collect::<String>().trim_matches('-').to_string();
    let mut slug = if slug0.is_empty() { "component".to_string() } else { slug0 };
    let mut n = 2;
    while taken.contains(&format!("comp:{slug}")) { slug = format!("{}-{n}", slug.trim_end_matches(|ch: char| ch.is_ascii_digit() || ch == '-')); n += 1; }
    let arr = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    Some(Component {
        id: format!("comp:{slug}"),
        title: v["title"].as_str().unwrap_or(&slug).to_string(),
        responsibility: v["responsibility"].as_str().unwrap_or_default().to_string(),
        owns: c.files.clone(), not: arr("not"), interface: arr("interface"), depends_on: Vec::new(), draft: true,
    })
}

// ── The brief (§5.2) ─────────────────────────────────────────────────────

/// One page for a new agent: components, guards, recent decisions, open goals.
pub fn brief(g: &Graph, project: &str) -> String {
    let l = read(g);
    let mut s = format!("# {project} — brief\n\n");
    s.push_str("> Generated from .gid/graph.db by `gid brief`. Do not edit; change the graph.\n\n");
    let confirmed: Vec<&Component> = l.components.iter().filter(|c| !c.draft).collect();
    let drafts = l.components.len() - confirmed.len();
    s.push_str(&format!("## Components ({}{})\n\n", confirmed.len(), if drafts > 0 { format!(" + {drafts} drafts not shown") } else { String::new() }));
    for c in &confirmed {
        s.push_str(&format!("### {} `{}`\n{}\n", c.title, c.id, c.responsibility));
        if !c.owns.is_empty() { s.push_str(&format!("- files: {}\n", c.owns.join(", "))); }
        if !c.interface.is_empty() { s.push_str(&format!("- interface: {}\n", c.interface.join(" · "))); }
        if !c.not.is_empty() { s.push_str(&format!("- not: {}\n", c.not.join("; "))); }
        if !c.depends_on.is_empty() { s.push_str(&format!("- depends on: {}\n", c.depends_on.join(", "))); }
        s.push('\n');
    }
    s.push_str(&format!("## Guards ({})\n\n", l.guards.len()));
    for gd in &l.guards {
        s.push_str(&format!("- **{}** — {}", gd.text, gd.why));
        if !gd.scope.is_empty() { s.push_str(&format!(" _(scope: {})_", gd.scope.join(", "))); }
        s.push('\n');
    }
    s.push_str(&format!("\n## Decisions ({}, newest first)\n\n", l.decisions.len()));
    for d in l.decisions.iter().take(20) {
        s.push_str(&format!("- **{}**{} — chose: {}. Why: {}", d.title, d.date.as_deref().map(|x| format!(" ({x})")).unwrap_or_default(), d.chosen, d.why));
        if !d.rejected.is_empty() { s.push_str(&format!(" Rejected: {}.", d.rejected.join("; "))); }
        s.push('\n');
    }
    let open: Vec<&Goal> = l.goals.iter().filter(|x| x.status.as_deref() != Some("done")).collect();
    s.push_str(&format!("\n## Open goals ({})\n\n", open.len()));
    for x in open { s.push_str(&format!("- `{}` {}{}\n", x.id, x.text, x.acceptance.as_deref().map(|a| format!(" — accept: {a}")).unwrap_or_default())); }
    s
}

/// Test, example and bench trees support components rather than being one;
/// they are not reported as unowned.
fn is_support_path(path: &str) -> bool {
    path.split('/').any(|seg| matches!(seg, "tests" | "test" | "examples" | "benches"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(id: &str, file: &str, title: &str) -> Node {
        let mut n = Node::new(id, title); n.node_type = Some("code".into()); n.file_path = Some(file.into()); n.visibility = Some("pub".into()); n
    }

    #[test]
    fn promote_drafts_by_rule() {
        let mut g = Graph::default();
        for f in ["a.rs", "b.rs", "c.rs"] { g.add_node(code(&format!("file:{f}"), f, f)); }
        g.add_node(code("func:a.rs:open", "a.rs", "open"));
        g.add_node(code("func:b.rs:close", "b.rs", "close"));
        let good = Component { id: "comp:good".into(), title: "Good".into(), responsibility: "opens things for callers".into(), owns: vec!["a.rs".into()], interface: vec!["Store::open(path)".into()], draft: true, ..Default::default() };
        let clash = Component { id: "comp:clash".into(), title: "Clash".into(), responsibility: "also wants a.rs and b.rs".into(), owns: vec!["a.rs".into(), "b.rs".into()], interface: vec!["close".into()], draft: true, ..Default::default() };
        let ghost = Component { id: "comp:ghost".into(), title: "Ghost".into(), responsibility: "owns a file that is gone".into(), owns: vec!["gone.rs".into()], interface: vec!["open".into()], draft: true, ..Default::default() };
        let vague = Component { id: "comp:vague".into(), title: "V".into(), responsibility: "".into(), owns: vec!["c.rs".into()], interface: vec![], draft: true, ..Default::default() };
        for c in [&good, &clash, &ghost, &vague] { upsert(&mut g, c.to_node(), c.edges()); }
        let p = promote_drafts(&mut g);
        assert_eq!(p.promoted, vec!["comp:good".to_string()]);
        let kept: BTreeMap<String, Vec<String>> = p.kept.into_iter().collect();
        assert!(kept["comp:clash"].iter().any(|b| b.contains("already owned")), "{kept:?}");
        assert!(kept["comp:ghost"].iter().any(|b| b.contains("not in the code graph")));
        assert!(kept["comp:vague"].iter().any(|b| b.contains("responsibility")) && kept["comp:vague"].iter().any(|b| b.contains("interface")));
        assert!(!read(&g).components.iter().find(|c| c.id == "comp:good").unwrap().draft);
        assert!(promote_drafts(&mut Graph::default()).promoted.is_empty(), "no code layer, nothing promoted");
    }

    #[test]
    fn confirm_drops_draft_and_renames_with_edges() {
        let mut g = Graph::default();
        g.add_node(code("file:a.rs", "a.rs", "a.rs"));
        let c = Component { id: "comp:x".into(), title: "X".into(), responsibility: "r".into(), owns: vec!["a.rs".into()], draft: true, ..Default::default() };
        upsert(&mut g, c.to_node(), c.edges());
        let id = confirm(&mut g, "comp:x", Some("kb")).unwrap();
        assert_eq!(id, "comp:kb");
        assert!(g.get_node("comp:x").is_none());
        let l = read(&g);
        assert!(!l.components[0].draft);
        assert!(g.edges.iter().any(|e| e.from == "comp:kb"), "owns edge re-pointed");
        assert!(confirm(&mut g, "comp:nope", None).is_err());
    }

    #[test]
    fn why_by_file_and_symbol() {
        let mut g = Graph::default();
        g.add_node(code("file:src/kb.rs", "src/kb.rs", "kb.rs"));
        g.add_node(code("func:src/kb.rs:ingest", "src/kb.rs", "ingest"));
        let c = Component { id: "comp:kb".into(), title: "资料库".into(), responsibility: "docs".into(), owns: vec!["src/kb.rs".into()], ..Default::default() };
        upsert(&mut g, c.to_node(), c.edges());
        let gd = Guard { id: "guard:no-net".into(), text: "no network in ingest".into(), why: "offline".into(), scope: vec!["comp:kb".into()], ..Default::default() };
        upsert(&mut g, gd.to_node(), gd.edges());
        let other = Guard { id: "guard:other".into(), text: "x".into(), why: "y".into(), scope: vec!["comp:other".into()], ..Default::default() };
        upsert(&mut g, other.to_node(), other.edges());
        let d = Decision { id: "dec:sqlite".into(), title: "storage".into(), chosen: "sqlite".into(), why: "one file".into(), affects: vec!["comp:kb".into()], ..Default::default() };
        upsert(&mut g, d.to_node(), d.edges());
        let l = read(&g);
        let w = why(&g, &l, "src/kb.rs").unwrap();
        assert_eq!(w.component.map(|c| c.id.as_str()), Some("comp:kb"));
        assert_eq!(w.guards.len(), 1, "only the guard scoped to comp:kb");
        assert_eq!(w.decisions.len(), 1);
        let w = why(&g, &l, "ingest").unwrap();
        assert_eq!(w.symbol.as_deref(), Some("func:src/kb.rs:ingest"));
        assert!(render_why(&w).contains("no network in ingest"));
        assert!(why(&g, &l, "nothing-here").is_none());
    }

    #[test]
    fn roundtrip_and_edges() {
        let c = Component { id: "comp:kb".into(), title: "资料库".into(), responsibility: "docs".into(),
            owns: vec!["kb.rs".into()], not: vec!["originals".into()], interface: vec!["Library::open".into()], depends_on: vec!["comp:share".into()], draft: false };
        let n = c.to_node();
        assert_eq!(Component::from_node(&n), Some(c.clone()));
        assert_eq!(c.edges().len(), 2);
        let gd = Guard { id: "guard:x".into(), text: "no direct writes".into(), why: "overwrites".into(), scope: vec!["comp:kb".into()],
            check: Some(GuardCheck { forbid_call: vec!["save_graph_to_sqlite".into()], allow_in: vec!["tools.rs".into()] }), source: None, since: Some("2026-12-05".into()) };
        assert_eq!(Guard::from_node(&gd.to_node()), Some(gd.clone()));
        let d = Decision { id: "dec:y".into(), title: "t".into(), chosen: "a".into(), rejected: vec!["b".into()], why: "w".into(), affects: vec!["comp:kb".into()], source: None, date: Some("2026-12-04".into()), supersedes: None };
        assert_eq!(Decision::from_node(&d.to_node()), Some(d.clone()));
        let mut g = Graph::default();
        upsert(&mut g, c.to_node(), c.edges());
        upsert(&mut g, c.to_node(), c.edges());
        assert_eq!(g.edges.len(), 2, "upsert twice does not duplicate edges");
    }

    #[test]
    fn validate_finds_missing_owned_file_and_guard_violation() {
        let mut g = Graph::default();
        g.add_node(code("file:a.rs", "a.rs", "a.rs"));
        g.add_node(code("func:a.rs:save_graph_to_sqlite", "a.rs", "save_graph_to_sqlite"));
        g.add_node(code("func:b.rs:caller", "b.rs", "caller"));
        g.add_node(code("file:b.rs", "b.rs", "b.rs"));
        g.add_edge(Edge::new("func:b.rs:caller", "func:a.rs:save_graph_to_sqlite", "calls"));
        let c = Component { id: "comp:a".into(), title: "A".into(), responsibility: "".into(), owns: vec!["a.rs".into(), "gone.rs".into()], interface: vec!["nope".into()], ..Default::default() };
        upsert(&mut g, c.to_node(), c.edges());
        let gd = Guard { id: "guard:g".into(), text: "t".into(), why: "w".into(), check: Some(GuardCheck { forbid_call: vec!["save_graph_to_sqlite".into()], allow_in: vec!["tools.rs".into()] }), ..Default::default() };
        upsert(&mut g, gd.to_node(), gd.edges());
        let p = validate(&g);
        let kinds: BTreeSet<&str> = p.iter().map(|x| x.kind.as_str()).collect();
        assert!(kinds.contains("owns-missing") && kinds.contains("interface-missing") && kinds.contains("unowned-files") && kinds.contains("guard-violated"), "{p:?}");
    }

    #[test]
    fn support_paths_are_not_unowned() {
        assert!(is_support_path("tests/e2e.rs"));
        assert!(is_support_path("crates/x/tests/a.rs"));
        assert!(is_support_path("crates/x/examples/demo.rs"));
        assert!(is_support_path("benches/b.rs"));
        assert!(!is_support_path("src/testing_utils.rs"));
        assert!(!is_support_path("src/latest.rs"));
    }

    #[test]
    fn draft_parse_and_brief() {
        let ci = ClusterInput { id: "infer:component:0".into(), files: vec!["kb.rs".into()], public: vec![] };
        let c = parse_draft("```json\n{\"slug\":\"KB!\",\"title\":\"资料库\",\"responsibility\":\"docs\",\"interface\":[\"Library::open\"]}\n```", &ci, &BTreeSet::new()).unwrap();
        assert_eq!(c.id, "comp:kb"); assert!(c.draft); assert_eq!(c.owns, vec!["kb.rs"]);
        let taken: BTreeSet<String> = ["comp:kb".to_string()].into();
        assert_eq!(parse_draft("{\"slug\":\"kb\"}", &ci, &taken).unwrap().id, "comp:kb-2");
        let mut g = Graph::default();
        let mut confirmed = c.clone(); confirmed.draft = false;
        upsert(&mut g, confirmed.to_node(), confirmed.edges());
        upsert(&mut g, c.clone().to_node(), vec![]); // same id → replaced (draft again)
        let b = brief(&g, "p");
        assert!(b.contains("1 drafts not shown") || b.contains("Components (0 + 1 drafts"), "{b}");
    }
}
