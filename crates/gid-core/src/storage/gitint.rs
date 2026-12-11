//! `graph.db` in git (DESIGN-abstract-layer §3): the database itself is the
//! repository's source of truth and is committed. Git cannot read or merge
//! a SQLite file, so gid supplies the three hooks git offers for that:
//!
//! - **textconv** ([`export_text`]): a deterministic text rendering for
//!   `git diff` / `git log -p`. Abstract nodes and tasks line by line; the
//!   code layer folded per file (fifty thousand call edges are not a diff).
//! - **merge driver** ([`merge3`]): three-way merge by node id and edge key.
//!   Field-level: a field both sides changed differently keeps ours and is
//!   reported; everything else merges cleanly.
//! - **pre-commit** ([`precommit_check`]): checkpoint + VACUUM (an
//!   un-checkpointed WAL means the committed file is missing data; free pages
//!   were 90% of rustclaw's file), then refuse secrets in non-code nodes.
//!
//! [`install`] wires all three into a clone's `.git/` (never a tracked file).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use super::{load_graph_from_sqlite, save_graph_to_sqlite, wire::is_code_id, StorageError};
use crate::graph::{Edge, Graph, Node};

/// Code-layer node: extracted from source, not authored.
pub fn is_code(n: &Node) -> bool {
    n.node_type.as_deref() == Some("code") || n.source.as_deref() == Some("extract") || is_code_id(&n.id)
}

fn edge_key(e: &Edge) -> (String, String, String) { (e.from.clone(), e.to.clone(), e.relation.clone()) }

/// Load a graph from a path git hands us. A missing or empty file (no merge
/// base, file added on both sides) is an empty graph.
///
/// Git hands textconv / merge drivers temp blobs inside its own temp dir;
/// opening a WAL database there leaves `-shm` behind and git then warns it
/// cannot remove the dir. So read from a private copy and clean it up.
pub fn load_any(path: &Path) -> Result<Graph, StorageError> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > 0 => {}
        _ => return Ok(Graph::default()),
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("gid-read-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let io = |e: std::io::Error| StorageError::Io { op: super::StorageOp::Read, detail: format!("{}: {e}", path.display()), source: None };
    std::fs::create_dir_all(&dir).map_err(io)?;
    let copy = dir.join("graph.db");
    let r = std::fs::copy(path, &copy).map_err(io).and_then(|_| load_graph_from_sqlite(&copy));
    let _ = std::fs::remove_dir_all(&dir);
    r
}

// ── textconv ─────────────────────────────────────────────────────────────

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { flat.chars().take(max).collect::<String>() + "…" }
}

/// Deterministic text for `git diff`. Same graph → same bytes.
pub fn export_text(g: &Graph) -> String {
    let mut out = String::new();
    let (code, other): (Vec<&Node>, Vec<&Node>) = g.nodes.iter().partition(|n| is_code(n));
    let code_ids: BTreeSet<&str> = code.iter().map(|n| n.id.as_str()).collect();
    out.push_str(&format!("# gid graph · {} nodes ({} code) · {} edges\n", g.nodes.len(), code.len(), g.edges.len()));

    out.push_str("\n## nodes\n");
    let mut other = other;
    other.sort_by(|a, b| a.id.cmp(&b.id));
    for n in other {
        let ty = n.node_type.as_deref().unwrap_or("node");
        out.push_str(&format!("[{ty}] {} [{}] {}\n", n.id, n.status, one_line(&n.title, 200)));
        if let Some(d) = n.description.as_deref().filter(|d| !d.trim().is_empty()) {
            out.push_str(&format!("  | {}\n", one_line(d, 400)));
        }
        if let Some(p) = n.priority { out.push_str(&format!("  priority {p}\n")); }
        if !n.tags.is_empty() {
            let mut t = n.tags.clone();
            t.sort();
            out.push_str(&format!("  tags {}\n", t.join(",")));
        }
        let meta: BTreeMap<&String, &Value> = n.metadata.iter().collect();
        for (k, v) in meta {
            out.push_str(&format!("  {k} = {}\n", one_line(&v.to_string(), 200)));
        }
    }

    out.push_str("\n## edges\n");
    let mut lines: Vec<String> = g.edges.iter()
        .filter(|e| !(code_ids.contains(e.from.as_str()) && code_ids.contains(e.to.as_str())))
        .map(|e| match e.confidence {
            Some(c) => format!("{} --{}--> {} (confidence {c:.2})\n", e.from, e.relation, e.to),
            None => format!("{} --{}--> {}\n", e.from, e.relation, e.to),
        })
        .collect();
    lines.sort();
    lines.dedup();
    out.extend(lines);

    // Code layer, one line per file: what changed is visible, the noise is not.
    out.push_str("\n## code (per file)\n");
    let file_of: HashMap<&str, &str> = code.iter()
        .map(|n| (n.id.as_str(), n.file_path.as_deref().unwrap_or("?"))).collect();
    let mut per: BTreeMap<&str, (BTreeMap<String, usize>, usize)> = BTreeMap::new();
    for n in &code {
        let f = n.file_path.as_deref().unwrap_or("?");
        let kind = n.node_kind.clone().unwrap_or_else(|| "node".into()).to_lowercase();
        *per.entry(f).or_default().0.entry(kind).or_default() += 1;
    }
    for e in &g.edges {
        if let (Some(f), true) = (file_of.get(e.from.as_str()), code_ids.contains(e.to.as_str())) {
            per.entry(f).or_default().1 += 1;
        }
    }
    for (f, (kinds, edges)) in per {
        let k: Vec<String> = kinds.iter().map(|(k, c)| format!("{k} {c}")).collect();
        out.push_str(&format!("{f}: {} · {edges} edges out\n", k.join(" ")));
    }
    out
}

// ── three-way merge ──────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub node: String,
    pub field: String,
    pub ours: Value,
    pub theirs: Value,
}

fn as_obj(n: &Node) -> serde_json::Map<String, Value> {
    match serde_json::to_value(n) { Ok(Value::Object(m)) => m, _ => Default::default() }
}

/// Merge two descendants of `base`. Nodes by id, field by field; edges as a
/// set keyed by (from, to, relation). A field (or a whole node) changed on
/// both sides to different values keeps **ours** and is returned as a
/// conflict — the merge itself never fails, so the graph stays usable.
pub fn merge3(base: &Graph, ours: &Graph, theirs: &Graph) -> (Graph, Vec<Conflict>) {
    let idx = |g: &Graph| -> BTreeMap<String, Node> { g.nodes.iter().map(|n| (n.id.clone(), n.clone())).collect() };
    let (b, o, t) = (idx(base), idx(ours), idx(theirs));
    let ids: BTreeSet<&String> = b.keys().chain(o.keys()).chain(t.keys()).collect();
    let mut nodes = Vec::new();
    let mut conflicts = Vec::new();
    for id in ids {
        let (bn, on, tn) = (b.get(id), o.get(id), t.get(id));
        let same = |x: Option<&Node>, y: Option<&Node>| match (x, y) {
            (None, None) => true,
            (Some(x), Some(y)) => as_obj(x) == as_obj(y),
            _ => false,
        };
        let pick = if same(on, tn) { on }
            else if same(on, bn) { tn }
            else if same(tn, bn) { on }
            else {
                match (on, tn) {
                    (Some(on), Some(tn)) => {
                        // Both changed: merge fields.
                        let (mo, mt) = (as_obj(on), as_obj(tn));
                        let mb = bn.map(as_obj).unwrap_or_default();
                        let mut m = mo.clone();
                        let keys: BTreeSet<&String> = mo.keys().chain(mt.keys()).collect();
                        for k in keys {
                            let (vb, vo, vt) = (mb.get(k), mo.get(k), mt.get(k));
                            if vo == vt || vt == vb { continue; }
                            if vo == vb {
                                match vt { Some(v) => { m.insert(k.clone(), v.clone()); } None => { m.remove(k); } }
                            } else {
                                conflicts.push(Conflict { node: id.clone(), field: k.clone(),
                                    ours: vo.cloned().unwrap_or(Value::Null), theirs: vt.cloned().unwrap_or(Value::Null) });
                            }
                        }
                        match serde_json::from_value::<Node>(Value::Object(m)) {
                            Ok(n) => { nodes.push(n); continue; }
                            Err(_) => Some(on),
                        }
                    }
                    // Deleted on one side, changed on the other: keep the change.
                    (Some(on), None) => { conflicts.push(Conflict { node: id.clone(), field: "(deleted by theirs)".into(), ours: Value::Null, theirs: Value::Null }); Some(on) }
                    (None, Some(tn)) => { conflicts.push(Conflict { node: id.clone(), field: "(deleted by ours)".into(), ours: Value::Null, theirs: Value::Null }); Some(tn) }
                    (None, None) => None,
                }
            };
        if let Some(n) = pick { nodes.push(n.clone()); }
    }
    let ek = |g: &Graph| -> BTreeMap<(String, String, String), Edge> { g.edges.iter().map(|e| (edge_key(e), e.clone())).collect() };
    let (eb, eo, et) = (ek(base), ek(ours), ek(theirs));
    let live: BTreeSet<&String> = nodes.iter().map(|n| &n.id).collect();
    let mut edges = Vec::new();
    let keys: BTreeSet<&(String, String, String)> = eb.keys().chain(eo.keys()).chain(et.keys()).collect();
    for k in keys {
        let (inb, ino, int) = (eb.contains_key(k), eo.contains_key(k), et.contains_key(k));
        let keep = (ino && int) || (ino && !inb) || (int && !inb);
        if !keep { continue; }
        // Endpoint gone: dangling edges only for code ids (the code layer is
        // re-extracted after a merge; a shared server accepts those too).
        let ok = |id: &String| live.contains(id) || is_code_id(id);
        if !(ok(&k.0) && ok(&k.1)) { continue; }
        edges.push(eo.get(k).or_else(|| et.get(k)).cloned().expect("present on a kept side"));
    }
    let project = ours.project.clone().or_else(|| theirs.project.clone());
    (Graph { project, nodes, edges }, conflicts)
}

/// Write `g` to `path` as a fresh, compact database (merge driver output).
pub fn write_fresh(g: &Graph, path: &Path) -> Result<(), StorageError> {
    // Build in a private temp dir (sqlite sidecars never land next to `path`,
    // which for a merge driver is git's `.merge_file_*` in the work tree),
    // then copy the single compacted file over.
    let io = |e: std::io::Error| StorageError::Io { op: super::StorageOp::Write, detail: format!("{}: {e}", path.display()), source: None };
    let dir = std::env::temp_dir().join(format!("gid-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(io)?;
    let tmp = dir.join("graph.db");
    let r = save_graph_to_sqlite(g, &tmp).and_then(|_| vacuum(&tmp).map(|_| ()))
        .and_then(|_| std::fs::copy(&tmp, path).map(|_| ()).map_err(io));
    let _ = std::fs::remove_dir_all(&dir);
    r
}

// ── vacuum ───────────────────────────────────────────────────────────────

/// Fold the WAL into the main file and drop free pages. Returns (before,
/// after) sizes in bytes. A writer holding the database for longer than the
/// busy timeout makes this fail; callers treat that as "try next time".
pub fn vacuum(path: &Path) -> Result<(u64, u64), StorageError> {
    let before = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    conn.execute_batch("VACUUM;")?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    drop(conn);
    let after = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok((before, after))
}

// ── secrets: only the location may be recorded (potato 2026-12-05) ──────

fn secret_patterns() -> &'static [(&'static str, Regex)] {
    static P: std::sync::OnceLock<Vec<(&'static str, Regex)>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        [
            ("anthropic", r"sk-ant-[A-Za-z0-9_-]{8,}"),
            ("openai", r"\bsk-(?:proj-)?[A-Za-z0-9]{20,}"),
            ("github", r"\b(?:ghp|gho|ghs|ghu)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}"),
            ("slack", r"\bxox[abpr]-[A-Za-z0-9-]{10,}"),
            ("telegram-bot", r"\b\d{8,10}:[A-Za-z0-9_-]{30,}"),
            ("aws", r"\bAKIA[0-9A-Z]{16}\b"),
            ("google", r"\bAIza[0-9A-Za-z_-]{35}"),
            ("jwt", r"\beyJ[A-Za-z0-9_-]{15,}\.[A-Za-z0-9_-]{15,}"),
        ]
        .into_iter()
        .map(|(k, r)| (k, Regex::new(r).expect("static pattern")))
        .collect()
    })
}

fn abs_path() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"/(?:Users|home)/[A-Za-z][A-Za-z0-9._-]*/").expect("static pattern"))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding { pub node: String, pub field: String, pub kind: String }

fn texts(n: &Node) -> Vec<(String, String)> {
    let mut v = vec![("title".to_string(), n.title.clone())];
    if let Some(d) = &n.description { v.push(("description".into(), d.clone())); }
    for (k, val) in &n.metadata { v.push((format!("metadata.{k}"), val.to_string())); }
    v
}

/// Secret-shaped strings in authored (non-code) nodes. Reports where and
/// what kind, never the value.
pub fn scan_secrets(g: &Graph) -> Vec<Finding> {
    let mut out = Vec::new();
    for n in g.nodes.iter().filter(|n| !is_code(n)) {
        for (field, s) in texts(n) {
            for (kind, re) in secret_patterns() {
                if re.is_match(&s) { out.push(Finding { node: n.id.clone(), field: field.clone(), kind: (*kind).into() }); }
            }
        }
    }
    out
}

/// Replace secret-shaped strings in one authored node with `[redacted]`
/// (code nodes are left alone: a test fixture is not a leak). Every node
/// write in storage goes through this — the value never reaches a file, the
/// outbox or the server (potato 2026-12-05: record only where a secret
/// lives). Metadata strings nested in objects/arrays are covered too.
pub fn redact_node(n: &mut Node) -> Vec<Finding> {
    let mut found = Vec::new();
    if is_code(n) { return found; }
    let id = n.id.clone();
    let mut fix = |field: &str, s: &mut String| {
        for (kind, re) in secret_patterns() {
            if re.is_match(s) {
                *s = re.replace_all(s, "[redacted]").into_owned();
                found.push(Finding { node: id.clone(), field: field.into(), kind: (*kind).into() });
            }
        }
    };
    fix("title", &mut n.title);
    if let Some(d) = n.description.as_mut() { fix("description", d); }
    for (k, v) in n.metadata.iter_mut() { redact_value(&format!("metadata.{k}"), v, &mut fix); }
    found
}

fn redact_value(field: &str, v: &mut Value, fix: &mut impl FnMut(&str, &mut String)) {
    match v {
        Value::String(s) => fix(field, s),
        Value::Array(a) => for x in a { redact_value(field, x, fix) },
        Value::Object(o) => for (_, x) in o.iter_mut() { redact_value(field, x, fix) },
        _ => {}
    }
}

/// Called once per redaction with what was replaced (never the value). The
/// embedding app (RustClaw) sets it to raise a notification; the default is
/// a log line only.
type RedactHook = Box<dyn Fn(&Finding) + Send + Sync>;
static REDACT_HOOK: std::sync::OnceLock<RedactHook> = std::sync::OnceLock::new();
pub fn set_redaction_hook(f: impl Fn(&Finding) + Send + Sync + 'static) { let _ = REDACT_HOOK.set(Box::new(f)); }
pub(crate) fn report(hits: &[Finding]) {
    for h in hits {
        tracing::warn!(node = %h.node, field = %h.field, kind = %h.kind, "gid: secret-shaped string redacted on write");
        if let Some(f) = REDACT_HOOK.get() { f(h); }
    }
}

/// [`redact_node`] for every node of a graph.
pub fn redact_secrets(g: &mut Graph) -> Vec<Finding> {
    g.nodes.iter_mut().flat_map(redact_node).collect()
}

/// Same for a metadata map written on its own (`SetMetadata`).
pub fn redact_metadata(node_id: &str, m: &mut HashMap<String, Value>) -> Vec<Finding> {
    if is_code_id(node_id) { return Vec::new(); }
    let mut found = Vec::new();
    let mut fix = |field: &str, s: &mut String| {
        for (kind, re) in secret_patterns() {
            if re.is_match(s) {
                *s = re.replace_all(s, "[redacted]").into_owned();
                found.push(Finding { node: node_id.into(), field: field.into(), kind: (*kind).into() });
            }
        }
    };
    for (k, v) in m.iter_mut() { redact_value(&format!("metadata.{k}"), v, &mut fix); }
    found
}

/// Home-directory paths in authored nodes (a username leaks with them).
pub fn scan_abs_paths(g: &Graph) -> Vec<Finding> {
    let mut out = Vec::new();
    for n in g.nodes.iter().filter(|n| !is_code(n)) {
        for (field, s) in texts(n) {
            if abs_path().is_match(&s) { out.push(Finding { node: n.id.clone(), field, kind: "home-path".into() }); }
        }
    }
    out
}

// ── pre-commit ───────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct Precommit {
    pub vacuumed: Vec<(PathBuf, u64, u64)>,
    pub vacuum_failed: Vec<(PathBuf, String)>,
    pub secrets: Vec<(PathBuf, Finding)>,
    pub paths: Vec<(PathBuf, Finding)>,
}

/// For each staged graph database: compact it (the caller re-stages), then
/// scan. Secrets always block; home paths block only when `strict` (a repo
/// marked public with `git config gid.public true`).
pub fn precommit_check(dbs: &[PathBuf]) -> Precommit {
    let mut r = Precommit::default();
    for db in dbs {
        match vacuum(db) {
            Ok((b, a)) => r.vacuumed.push((db.clone(), b, a)),
            Err(e) => r.vacuum_failed.push((db.clone(), e.to_string())),
        }
        match load_graph_from_sqlite(db) {
            Ok(g) => {
                r.secrets.extend(scan_secrets(&g).into_iter().map(|f| (db.clone(), f)));
                r.paths.extend(scan_abs_paths(&g).into_iter().map(|f| (db.clone(), f)));
            }
            Err(e) => r.vacuum_failed.push((db.clone(), format!("read: {e}"))),
        }
    }
    r
}

// ── install into a clone ─────────────────────────────────────────────────

const ATTR_MARK: &str = "# gid: graph.db diff/merge (DESIGN-abstract-layer §3.4)";
const HOOK_MARK: &str = "# gid pre-commit (DESIGN-abstract-layer §3.4)";

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let o = std::process::Command::new("git").arg("-C").arg(repo).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Wire textconv, merge driver and the pre-commit step into `repo`'s
/// `.git/` (attributes, config, hooks). Idempotent. Touches no tracked file.
/// `gid` = absolute path of the gid binary to call.
pub fn install(repo: &Path, gid: &Path) -> anyhow::Result<Vec<String>> {
    let mut did = Vec::new();
    let gitdir = git(repo, &["rev-parse", "--git-common-dir"]).ok_or_else(|| anyhow::anyhow!("not a git repo: {}", repo.display()))?;
    let gitdir = if Path::new(&gitdir).is_absolute() { PathBuf::from(gitdir) } else { repo.join(gitdir) };
    std::fs::create_dir_all(gitdir.join("info"))?;
    let attrs = gitdir.join("info/attributes");
    let cur = std::fs::read_to_string(&attrs).unwrap_or_default();
    if !cur.contains(ATTR_MARK) {
        let sep = if cur.is_empty() || cur.ends_with('\n') { "" } else { "\n" };
        std::fs::write(&attrs, format!("{cur}{sep}{ATTR_MARK}\n**/.gid/graph.db diff=gid merge=gid\n**/.gid-*/graph.db diff=gid merge=gid\n"))?;
        did.push(format!("{}: diff=gid merge=gid", attrs.display()));
    }
    // sqlite sidecars and backups are never committed.
    let ex = gitdir.join("info/exclude");
    let cur = std::fs::read_to_string(&ex).unwrap_or_default();
    if !cur.contains(ATTR_MARK) {
        let sep = if cur.is_empty() || cur.ends_with('\n') { "" } else { "\n" };
        std::fs::write(&ex, format!("{cur}{sep}{ATTR_MARK}\n**/.gid*/graph.db-wal\n**/.gid*/graph.db-shm\n**/.gid*/graph.db.bak*\n**/.gid*/graph.db.backup*\n**/.gid*/lsp-daemon.pid\n**/.gid*/extract-meta.json\n**/.gid*/workbench.json\n**/.gid*/infer-preview.txt\n**/.gid*/cache/\n"))?;
        did.push(format!("{}: wal/shm/backups/extract-meta", ex.display()));
    }
    let g = gid.display().to_string();
    for (k, v) in [
        ("diff.gid.textconv", format!("{g} export --text")),
        ("diff.gid.binary", "true".into()),
        ("merge.gid.name", "gid graph three-way merge".into()),
        ("merge.gid.driver", format!("{g} merge-driver %O %A %B %P")),
    ] {
        if git(repo, &["config", "--local", "--get", k]).as_deref() != Some(v.as_str()) {
            git(repo, &["config", "--local", k, &v]).ok_or_else(|| anyhow::anyhow!("git config {k} failed"))?;
            did.push(format!("git config {k}"));
        }
    }
    let hooks = gitdir.join("hooks");
    std::fs::create_dir_all(&hooks)?;
    let hook = hooks.join("pre-commit");
    let cur = std::fs::read_to_string(&hook).unwrap_or_default();
    if !cur.contains(HOOK_MARK) {
        let body = if cur.is_empty() { "#!/bin/sh\n".to_string() } else { format!("{}\n", cur.trim_end()) };
        let step = format!("{HOOK_MARK}\n[ -x \"{g}\" ] && {{ \"{g}\" git-precommit || exit 1; }}\n");
        std::fs::write(&hook, format!("{body}{step}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        }
        did.push(format!("{}: gid git-precommit", hook.display()));
    }
    Ok(did)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Node, NodeStatus};

    fn task(id: &str, title: &str) -> Node { let mut n = Node::new(id, title); n.node_type = Some("task".into()); n }
    fn code(id: &str, file: &str) -> Node {
        let mut n = Node::new(id, id); n.node_type = Some("code".into()); n.file_path = Some(file.into()); n.node_kind = Some("Function".into()); n
    }
    fn g(nodes: Vec<Node>, edges: Vec<Edge>) -> Graph { Graph { project: None, nodes, edges } }

    #[test]
    fn merge_keeps_both_sides_changes() {
        let base = g(vec![task("a", "A"), task("b", "B")], vec![]);
        let mut ours = base.clone();
        ours.nodes[0].status = NodeStatus::Done;                 // ours closes a
        ours.nodes.push(task("c", "C"));                         // ours adds c
        let mut theirs = base.clone();
        theirs.nodes[1].title = "B renamed".into();              // theirs renames b
        theirs.edges.push(Edge::new("a", "b", "depends_on"));    // theirs adds an edge
        let (m, c) = merge3(&base, &ours, &theirs);
        assert!(c.is_empty(), "{c:?}");
        let by = |id: &str| m.nodes.iter().find(|n| n.id == id).unwrap().clone();
        assert_eq!(by("a").status, NodeStatus::Done);
        assert_eq!(by("b").title, "B renamed");
        assert!(m.nodes.iter().any(|n| n.id == "c"));
        assert_eq!(m.edges.len(), 1);
    }

    #[test]
    fn merge_same_field_conflict_keeps_ours_and_reports() {
        let base = g(vec![task("a", "A")], vec![]);
        let mut ours = base.clone(); ours.nodes[0].title = "ours".into();
        let mut theirs = base.clone(); theirs.nodes[0].title = "theirs".into();
        let (m, c) = merge3(&base, &ours, &theirs);
        assert_eq!(m.nodes[0].title, "ours");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].field, "title");
    }

    #[test]
    fn merge_deletions_and_edges() {
        let base = g(vec![task("a", "A"), task("b", "B")], vec![Edge::new("a", "b", "depends_on")]);
        let mut ours = base.clone(); ours.nodes.retain(|n| n.id != "b"); ours.edges.clear(); // ours deletes b
        let theirs = base.clone();                                                            // theirs unchanged
        let (m, c) = merge3(&base, &ours, &theirs);
        assert!(c.is_empty());
        assert!(m.nodes.iter().all(|n| n.id != "b"));
        assert!(m.edges.is_empty());
    }

    #[test]
    fn export_text_is_deterministic_and_folds_code() {
        let mut gr = g(vec![task("t1", "Do x"), code("func:a.rs:f", "a.rs"), code("func:a.rs:g", "a.rs")],
                       vec![Edge::new("func:a.rs:f", "func:a.rs:g", "calls"), Edge::new("t1", "file:a.rs", "touches")]);
        let a = export_text(&gr);
        gr.nodes.reverse(); gr.edges.reverse();
        assert_eq!(a, export_text(&gr));
        assert!(a.contains("[task] t1 [todo] Do x"));
        assert!(a.contains("t1 --touches--> file:a.rs"));
        assert!(!a.contains("--calls-->"), "code→code edges are folded");
        assert!(a.contains("a.rs: function 2 · 1 edges out"));
    }

    #[test]
    fn secrets_are_found_and_redacted_but_code_is_left_alone() {
        // Fixture secrets are assembled at run time so the source never contains a
        // secret-shaped literal (GitHub push protection, write-time scanners).
        let ant = format!("sk-{}-oat01-ABCDEFGHijkl", "ant");
        let mut gr = g(vec![task("t", &format!("rotate {ant} now")), code("func:x.rs:k", "x.rs")], vec![]);
        gr.nodes[1].title = ant.clone();
        assert_eq!(scan_secrets(&gr).len(), 1);
        let f = redact_secrets(&mut gr);
        assert_eq!(f[0].kind, "anthropic");
        assert_eq!(gr.nodes[0].title, "rotate [redacted] now");
        assert!(gr.nodes[1].title.starts_with("sk-ant"), "code nodes untouched");
        assert!(scan_secrets(&gr).is_empty());
        let p = g(vec![task("p", &format!("fix /{}/someone/x path", "Users"))], vec![]);
        assert_eq!(scan_abs_paths(&p).len(), 1);
        assert!(scan_secrets(&g(vec![task("r", "token at secret://anthropic/oauth")], vec![])).is_empty());
    }

    #[test]
    fn writes_are_redacted_at_the_storage_layer() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("graph.db");
        // Assembled at run time: a literal would be caught by scanners before the test
        // runs (a write-time scanner once replaced two of these with placeholders).
        let ant = format!("sk-{}-oat01-ABCDEFGHijklmnop", "ant");
        let gh = format!("{}_abcdefghijklmnopqrstuvwxyz0123", "ghp");
        let tg = format!("{}:{}", "123456789", "A".repeat(35));
        let mut t = task("t1", &format!("rotate {ant} today"));
        t.description = Some(format!("bot {tg}"));
        t.metadata.insert("note".into(), serde_json::json!({"k": [gh]}));
        let mut c = code("func:x.rs:fixture", "x.rs");
        c.title = ant.clone();
        // Full save, then an incremental (diff) save of a new secret.
        let g0 = g(vec![t, c], vec![]);
        save_graph_to_sqlite(&g0, &db).unwrap();
        let back = load_any(&db).unwrap();
        let t = back.nodes.iter().find(|n| n.id == "t1").unwrap();
        assert_eq!(t.title, "rotate [redacted] today");
        assert!(t.description.as_deref().unwrap().contains("[redacted]"));
        assert!(!t.metadata["note"].to_string().contains("ghp_"));
        assert!(back.nodes.iter().find(|n| n.id == "func:x.rs:fixture").unwrap().title.starts_with("sk-ant"), "code untouched");
        let before = crate::storage::GraphFingerprint::of(&back);
        let mut g1 = back.clone();
        g1.nodes.push(task("t2", &format!("key {}{}", "AKIA", "ABCDEFGHIJKLMNOP")));
        crate::storage::save_graph_diff_to_sqlite(&before, &g1, &db).unwrap();
        let again = load_any(&db).unwrap();
        assert_eq!(again.nodes.iter().find(|n| n.id == "t2").unwrap().title, "key [redacted]");
        assert!(scan_secrets(&again).is_empty());
    }

    #[test]
    fn merge_driver_roundtrip_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let (pb, po, pt) = (d.path().join("b.db"), d.path().join("o.db"), d.path().join("t.db"));
        let base = g(vec![task("a", "A")], vec![]);
        let mut ours = base.clone(); ours.nodes.push(task("o", "O"));
        let mut theirs = base.clone(); theirs.nodes.push(task("t", "T"));
        save_graph_to_sqlite(&base, &pb).unwrap(); save_graph_to_sqlite(&ours, &po).unwrap(); save_graph_to_sqlite(&theirs, &pt).unwrap();
        let (m, c) = merge3(&load_any(&pb).unwrap(), &load_any(&po).unwrap(), &load_any(&pt).unwrap());
        assert!(c.is_empty());
        write_fresh(&m, &po).unwrap();
        let back = load_any(&po).unwrap();
        let mut ids: Vec<_> = back.nodes.iter().map(|n| n.id.clone()).collect(); ids.sort();
        assert_eq!(ids, vec!["a", "o", "t"]);
        assert!(load_any(&d.path().join("missing.db")).unwrap().nodes.is_empty());
    }
}
