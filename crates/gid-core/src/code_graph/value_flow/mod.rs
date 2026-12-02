//! Value flow from a diff to its use points (ISS-102).
//!
//! A change is a set of **values** the PR writes. What it does to behaviour
//! is decided where those values are **used**: an arithmetic operand, a
//! comparison, a branch or partition test, a conversion, a call into a
//! library, a format. This module follows each changed value through the
//! program to those use points and states, per use, the inputs that
//! exercise it (a fixed rule per use kind).
//!
//! Accuracy rules (from `research/POSITIONING.md`):
//! - a path that depends on a guess (run-time dispatch, an attribute read by
//!   name on an object of unknown class) is reported as a **candidate**, and
//!   everything derived from it stays a candidate;
//! - every place the flow cannot be followed is reported as **lost**, never
//!   dropped.
//!
//! Steps 1–4 of the ISS-102 design: changed values → flow → use points →
//! requirements. Language-specific analysis lives in submodules (`python`);
//! this file holds what does not depend on the language.

mod node;
mod python;
mod rust;

pub use python::analyze_python;
pub use rust::analyze_rust;

/// Value flow for a project, by the languages the diff touches: `.py` files
/// with the Python analysis, `.rs` files with the Rust one; both reports
/// are merged.
pub fn analyze(root: &std::path::Path, diff: &str, depth: usize) -> ValueFlowReport {
    let files: Vec<String> = added_lines(diff).into_keys().collect();
    let py = files.iter().any(|f| f.ends_with(".py"));
    let rs = files.iter().any(|f| f.ends_with(".rs"));
    let mut parts = Vec::new();
    if py {
        parts.push(analyze_python(root, diff, depth));
    }
    if rs {
        parts.push(analyze_rust(root, diff, depth));
    }
    let mut out = ValueFlowReport { changed: Vec::new(), uses: Vec::new(), groups: Vec::new(), lost: Vec::new() };
    for p in parts {
        out.changed.extend(p.changed);
        out.uses.extend(p.uses);
        out.lost.extend(p.lost);
    }
    out.groups = group_uses(&out.uses);
    out
}

use regex::Regex;
use serde::{Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// How a use point consumes the value. Each kind has one requirement rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UseKind {
    Arithmetic,
    Comparison,
    Branch,
    Partition,
    Conversion,
    ExternalCall,
    Format,
    /// a definition the diff removed, still reached from the pr (v3)
    RemovedProducer,
}

impl UseKind {
    pub fn label(self) -> &'static str {
        match self {
            UseKind::Arithmetic => "arithmetic",
            UseKind::Comparison => "comparison",
            UseKind::Branch => "branch",
            UseKind::Partition => "partition",
            UseKind::Conversion => "conversion",
            UseKind::ExternalCall => "external call",
            UseKind::Format => "format",
            UseKind::RemovedProducer => "removed producer",
        }
    }

    /// The input rule for this use kind (ISS-102 §4). Placeholders:
    /// `{op}` the operand, `{other}` the other side, `{test}` the test
    /// expression, `{callee}` the callee.
    pub fn rule(self) -> &'static str {
        match self {
            UseKind::Arithmetic => "vary {op}'s type (int / numeric string / None) and make it zero",
            UseKind::Comparison => "make {op} meet the other side ({other}): below, equal, above; if both share a source, take that source's extremes",
            UseKind::Branch => "both outcomes of `{test}`",
            UseKind::Partition => "elements on both sides of `{test}`, in both input orders and interleaved (the output order is decided here)",
            UseKind::Conversion => "{op} as: a value below one unit, an exact half, a non-numeric string, None",
            UseKind::ExternalCall => "{op} with each type the callee `{callee}` may receive (int / numeric string / None / empty)",
            UseKind::Format => "{op} as None, empty, and non-string",
            UseKind::RemovedProducer => "give the inputs the removed code read ({other}) but not the value it produced; observe what `{op}` yields at this reader",
        }
    }
}

impl UseKind {
    /// Review priority (PLAN.md criteria v2, rule E): operations that decide
    /// a value or an order first, then comparisons and conversions, then
    /// branches, then calls out and formatting. Lower = earlier.
    pub fn review_rank(self) -> u8 {
        match self {
            UseKind::Arithmetic | UseKind::Partition | UseKind::RemovedProducer => 0,
            UseKind::Comparison | UseKind::Conversion => 1,
            UseKind::Branch => 2,
            UseKind::ExternalCall | UseKind::Format => 3,
        }
    }
}

impl Serialize for UseKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.label())
    }
}

/// What the use point looked like in the source.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UseDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee: Option<String>,
    /// `file:line`
    pub at: String,
    pub expr: String,
}

/// One place where a changed value is consumed.
#[derive(Debug, Clone, Serialize)]
pub struct UsePoint {
    pub kind: UseKind,
    #[serde(flatten)]
    pub detail: UseDetail,
    /// The tracked value's name at the use.
    pub value: String,
    /// Key path still below the value at the use (containers).
    pub keys: Vec<String>,
    /// How the value got here, step by step, starting with `changed: …`.
    pub path: Vec<String>,
    /// Where in the program's input the value must be varied (`GENERAL.port`,
    /// `*.interval`); empty = the changed value itself.
    pub input: String,
    /// The path depends on a guess (run-time dispatch / attribute read by name).
    pub approx: bool,
    pub requirement: String,
}

/// Use points that share input path, kind and operation: one thing to check.
#[derive(Debug, Clone, Serialize)]
pub struct UseGroup {
    pub input: String,
    pub kind: UseKind,
    pub op: String,
    pub candidate: bool,
    pub requirement: String,
    pub sites: Vec<String>,
    pub example_at: String,
    pub example_expr: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValueFlowReport {
    /// The values the diff writes, as `file:line function kind \`name\``.
    pub changed: Vec<String>,
    pub uses: Vec<UsePoint>,
    pub groups: Vec<UseGroup>,
    /// Every place the flow could not be followed (sorted, unique).
    pub lost: Vec<String>,
}

/// Lines added on the new side of a unified diff, per file path.
pub fn added_lines(diff: &str) -> BTreeMap<String, BTreeSet<usize>> {
    let mut out: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut cur: Option<String> = None;
    let mut ln = 0usize;
    static HUNK: OnceLock<Regex> = OnceLock::new();
    let hunk = HUNK.get_or_init(|| Regex::new(r"\+(\d+)(?:,(\d+))?").expect("static regex"));
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("+++ ") {
            let p = p.trim();
            cur = if p == "/dev/null" { None } else { Some(p.strip_prefix("b/").unwrap_or(p).to_string()) };
        } else if line.starts_with("@@") {
            ln = hunk.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(0);
        } else if cur.is_none() {
            continue;
        } else if line.starts_with('+') {
            out.entry(cur.clone().unwrap_or_default()).or_default().insert(ln);
            ln += 1;
        } else if line.starts_with('-') || line.starts_with('\\') {
            continue;
        } else {
            ln += 1;
        }
    }
    out
}

/// The file before the change, rebuilt from the file after it and the diff
/// (per file path, as in the diff). A file the diff deletes is rebuilt from
/// its `-` lines alone; a new file has no base. None = the diff does not fit
/// the file (lines differ), so nothing is claimed about the base.
pub fn base_sources(diff: &str, read_pr: impl Fn(&str) -> Option<String>) -> BTreeMap<String, Option<String>> {
    struct Hunk {
        new_start: usize,
        lines: Vec<(char, String)>,
    }
    static HUNK: OnceLock<Regex> = OnceLock::new();
    let hunk_re = HUNK.get_or_init(|| Regex::new(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@").expect("static regex"));
    let mut files: Vec<(Option<String>, Option<String>, Vec<Hunk>)> = Vec::new();
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("--- ") {
            let p = p.trim();
            let old = if p == "/dev/null" { None } else { Some(p.strip_prefix("a/").unwrap_or(p).to_string()) };
            files.push((old, None, Vec::new()));
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let p = p.trim();
            if let Some(f) = files.last_mut() {
                f.1 = if p == "/dev/null" { None } else { Some(p.strip_prefix("b/").unwrap_or(p).to_string()) };
            }
        } else if let Some(c) = hunk_re.captures(line) {
            if let Some(f) = files.last_mut() {
                f.2.push(Hunk { new_start: c[1].parse().unwrap_or(0), lines: Vec::new() });
            }
        } else if let Some(h) = files.last_mut().and_then(|f| f.2.last_mut()) {
            match line.chars().next() {
                Some(c @ ('+' | '-' | ' ')) => h.lines.push((c, line[1..].to_string())),
                Some('\\') => {}
                None => h.lines.push((' ', String::new())),
                _ => {}
            }
        }
    }
    let mut out = BTreeMap::new();
    for (old, new, hunks) in files {
        let Some(old) = old else { continue }; // a new file has no base
        let base = match &new {
            None => Some(hunks.iter().flat_map(|h| h.lines.iter().filter(|(c, _)| *c != '+').map(|(_, l)| l.clone())).collect::<Vec<_>>().join("\n")),
            Some(newp) => read_pr(newp).and_then(|pr| {
                let pr_lines: Vec<&str> = pr.lines().collect();
                let mut base: Vec<String> = Vec::new();
                let mut next = 1usize; // next pr line (1-based) not yet copied
                for h in &hunks {
                    let start = h.new_start.max(1);
                    // an empty new side (`+N,0`) means "after line N"
                    let first = if h.lines.iter().all(|(c, _)| *c == '-') { h.new_start + 1 } else { start };
                    while next < first {
                        base.push(pr_lines.get(next - 1)?.to_string());
                        next += 1;
                    }
                    for (c, l) in &h.lines {
                        match c {
                            ' ' => {
                                if pr_lines.get(next - 1).map(|x| x.trim_end()) != Some(l.trim_end()) {
                                    return None;
                                }
                                base.push(l.clone());
                                next += 1;
                            }
                            '+' => {
                                if pr_lines.get(next - 1).map(|x| x.trim_end()) != Some(l.trim_end()) {
                                    return None;
                                }
                                next += 1;
                            }
                            _ => base.push(l.clone()),
                        }
                    }
                }
                while next <= pr_lines.len() {
                    base.push(pr_lines[next - 1].to_string());
                    next += 1;
                }
                Some(base.join("\n"))
            }),
        };
        out.insert(old, base);
    }
    out
}

/// Lines removed on the old side of a unified diff, per (old) file path.
pub fn removed_lines(diff: &str) -> BTreeMap<String, BTreeSet<usize>> {
    let mut out: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut cur: Option<String> = None;
    let mut ln = 0usize;
    static HUNK: OnceLock<Regex> = OnceLock::new();
    let hunk = HUNK.get_or_init(|| Regex::new(r"-(\d+)(?:,(\d+))?").expect("static regex"));
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("--- ") {
            let p = p.trim();
            cur = if p == "/dev/null" { None } else { Some(p.strip_prefix("a/").unwrap_or(p).to_string()) };
        } else if line.starts_with("+++ ") {
            continue;
        } else if line.starts_with("@@") {
            ln = hunk.captures(line).and_then(|c| c[1].parse().ok()).unwrap_or(0);
        } else if cur.is_none() {
            continue;
        } else if line.starts_with('-') {
            out.entry(cur.clone().unwrap_or_default()).or_default().insert(ln);
            ln += 1;
        } else if line.starts_with('+') || line.starts_with('\\') {
            continue;
        } else {
            ln += 1;
        }
    }
    out
}

/// The key path from the changed value down to a use, read off the flow:
/// `element [GENERAL]` → `GENERAL`, a loop key or element → `*`.
pub fn input_path(via: &[String]) -> String {
    static EL: OnceLock<Regex> = OnceLock::new();
    let el = EL.get_or_init(|| Regex::new(r"element \[(.+?)\]").expect("static regex"));
    let mut keys = Vec::new();
    for step in via {
        if let Some(c) = el.captures(step) {
            keys.push(c[1].to_string());
        } else if step.contains("(element by loop key)") || step == "(as element)" {
            keys.push("*".to_string());
        }
    }
    keys.join(".")
}

/// The requirement text for a use: the rule of its kind, phrased on the
/// operand's provenance (which input, from which changed write).
pub fn requirement(kind: UseKind, d: &UseDetail, via: &[String]) -> String {
    let q = |o: &Option<String>| o.clone().unwrap_or_else(|| "?".into());
    let text = kind
        .rule()
        .replace("{op}", &q(&d.op))
        .replace("{other}", &q(&d.other))
        .replace("{test}", &q(&d.test))
        .replace("{callee}", &q(&d.callee));
    let origin = via.first().map(|s| s.replacen("changed: ", "", 1)).unwrap_or_default();
    let path = input_path(via);
    let wh = if path.is_empty() { "the value itself".to_string() } else { format!("input `{path}`") };
    format!("{wh} (from `{origin}`): {text}")
}

/// One group per (input path, kind, operation, candidate): 135 identical
/// `labels(self.alias)` calls fed by the same input are one thing to check.
/// For external calls the operation is the method name only, never the
/// receiver (`X.labels` ≡ `Y.labels`).
pub fn group_uses(uses: &[UsePoint]) -> Vec<UseGroup> {
    static SHAPE: OnceLock<Regex> = OnceLock::new();
    let shape = SHAPE.get_or_init(|| Regex::new(r"^(?:[\w.]*?\.)?(\w+)\(").expect("static regex"));
    let mut order: Vec<(String, UseKind, String, bool)> = Vec::new();
    let mut groups: BTreeMap<(String, &'static str, String, bool), UseGroup> = BTreeMap::new();
    for u in uses {
        // whitespace removed: a call written across lines (`m\n  .labels(`)
        // is the same operation
        let compact: String = u.detail.expr.split_whitespace().collect();
        let op = if u.kind == UseKind::ExternalCall {
            shape.captures(&compact).map(|c| c[1].to_string())
        } else {
            None
        }
        .unwrap_or_else(|| u.kind.label().to_string());
        let k = (u.input.clone(), u.kind.label(), op.clone(), u.approx);
        let g = groups.entry(k).or_insert_with(|| {
            order.push((u.input.clone(), u.kind, op.clone(), u.approx));
            UseGroup {
                input: u.input.clone(),
                kind: u.kind,
                op: op.clone(),
                candidate: u.approx,
                requirement: u.requirement.clone(),
                sites: Vec::new(),
                example_at: u.detail.at.clone(),
                example_expr: u.detail.expr.clone(),
            }
        });
        g.sites.push(u.detail.at.clone());
    }
    let mut out: Vec<UseGroup> = order
        .into_iter()
        .filter_map(|(i, k, o, a)| groups.remove(&(i, k.label(), o, a)))
        .collect();
    // rule E (fixed before the held-out runs): kind, then exact before
    // candidate, then discovery order (near the change first; stable sort)
    out.sort_by_key(|g| (g.kind.review_rank(), g.candidate));
    out
}

/// Human-readable report: exact groups first, then candidate groups, then
/// every loss.
pub fn format_report(r: &ValueFlowReport) -> String {
    let mut s = String::new();
    s.push_str(&format!("changed values: {}\n", r.changed.len()));
    for c in &r.changed {
        s.push_str(&format!("   {c}\n"));
    }
    let exact = r.groups.iter().filter(|g| !g.candidate).count();
    s.push_str(&format!(
        "\nuse points: {} sites in {} groups (input path × kind × operation)\n",
        r.uses.len(),
        r.groups.len()
    ));
    s.push_str(&format!(
        "  exact paths: {} groups; candidate paths (run-time dispatch / attribute read by name on an object of unknown class): {} groups\n",
        exact,
        r.groups.len() - exact
    ));
    s.push_str("  order: kind (arithmetic, partition > comparison, conversion > branch > external call, format), exact before candidate, then nearest the change\n");
    for (i, g) in r.groups.iter().enumerate() {
        let more = if g.sites.len() > 1 { format!(" (+{} more sites)", g.sites.len() - 1) } else { String::new() };
        let input = if g.input.is_empty() { "(value)" } else { &g.input };
        let cand = if g.candidate { "   [candidate path]" } else { "" };
        s.push_str(&format!("  {:>3}. [{}] input `{}` → {}  {}{}{}\n", i + 1, g.kind.label(), input, g.example_at, g.example_expr, more, cand));
        s.push_str(&format!("      needs: {}\n", g.requirement));
    }
    s.push_str(&format!("\nlost: {}\n", r.lost.len()));
    for l in &r.lost {
        s.push_str(&format!("   {l}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_is_rebuilt_from_pr_and_diff() {
        let pr = "a\nc\nd\ne\n";
        let d = "--- a/x.py\n+++ b/x.py\n@@ -1,4 +1,4 @@\n a\n-b\n+c\n d\n e\n";
        let b = base_sources(d, |_| Some(pr.to_string()));
        assert_eq!(b["x.py"].as_deref(), Some("a\nb\nd\ne"));
        assert_eq!(removed_lines(d)["x.py"], [2].into_iter().collect());
        // a context line that does not match: no base is claimed
        let b = base_sources(d, |_| Some("z\nc\nd\ne\n".to_string()));
        assert_eq!(b["x.py"], None);
    }

    #[test]
    fn added_lines_counts_new_side_only() {
        let d = "--- a/x.py\n+++ b/x.py\n@@ -1,3 +1,4 @@\n a\n-b\n+c\n+d\n e\n";
        let m = added_lines(d);
        assert_eq!(m["x.py"], [2, 3].into_iter().collect());
    }

    #[test]
    fn input_path_reads_keys_off_the_flow() {
        let via = vec!["changed: x".into(), "element [GENERAL]".into(), "a.py:3 x (element by loop key)".into()];
        assert_eq!(input_path(&via), "GENERAL.*");
    }
}
