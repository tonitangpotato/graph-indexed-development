//! One shared project graph = one namespace = a directory with two SQLite
//! files: `graph.db` (a plain gid-core `SqliteStorage`, so any gid tool can
//! open a copy) and `server.db` (what only the server needs: node versions,
//! the change feed, members).
//!
//! Every write to a namespace goes through [`Namespace::write`], under one
//! mutex: versions are checked, the graph batch runs, versions and the change
//! feed are recorded. The server.db transaction commits only after the graph
//! batch succeeded, so a failed batch leaves no trace. (A crash between the
//! two commits can leave a version un-bumped: the next write to that node
//! is then not checked once. The opposite order would invent conflicts.)

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gid_core::storage::{BatchOp, GraphStorage, SqliteStorage};
pub use gid_core::storage::wire::{item_key, Change, Conflict, Item, Op};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub enum WriteError {
    /// The whole batch was refused; nothing was written.
    Conflicts(Vec<Conflict>),
    Forbidden,
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for WriteError {
    fn from(e: E) -> Self { WriteError::Other(e.into()) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role { Reader, Writer, Owner }

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s { "reader" => Some(Role::Reader), "writer" => Some(Role::Writer), "owner" => Some(Role::Owner), _ => None }
    }
    pub fn as_str(&self) -> &'static str {
        match self { Role::Reader => "reader", Role::Writer => "writer", Role::Owner => "owner" }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Member { pub name: String, pub role: Role }

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// 32 random bytes, hex. Shown once; only its hash is stored.
pub fn new_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    format!("gid_{}", hex::encode(b))
}

/// Namespace names are path components: keep them boring.
pub fn valid_ns(ns: &str) -> bool {
    !ns.is_empty() && ns.len() <= 64 && !ns.starts_with('.')
        && ns.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

const SERVER_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS versions (node_id TEXT PRIMARY KEY, version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    op TEXT NOT NULL, target TEXT NOT NULL, version INTEGER NOT NULL,
    by TEXT NOT NULL, at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS items (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, meta TEXT NOT NULL,
    updated_by TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS ix_items_kind ON items(kind);
CREATE TABLE IF NOT EXISTS members (
    token_hash TEXT PRIMARY KEY, name TEXT NOT NULL, role TEXT NOT NULL, created_at TEXT NOT NULL);
";

pub struct Namespace {
    pub name: String,
    inner: Mutex<Inner>,
    /// Woken after every committed write (long-poll waiters).
    pub notify: tokio::sync::Notify,
}

struct Inner {
    graph: SqliteStorage,
    meta: Connection,
}

impl Namespace {
    pub fn open(dir: &Path, name: &str) -> anyhow::Result<Namespace> {
        std::fs::create_dir_all(dir)?;
        let graph = SqliteStorage::open(dir.join("graph.db"))?;
        let meta = Connection::open(dir.join("server.db"))?;
        meta.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
        meta.execute_batch(SERVER_SCHEMA)?;
        Ok(Namespace { name: name.to_string(), inner: Mutex::new(Inner { graph, meta }), notify: tokio::sync::Notify::new() })
    }

    /// Read access to the graph (gid-core's whole read API).
    pub fn read<T>(&self, f: impl FnOnce(&SqliteStorage) -> T) -> T {
        f(&self.inner.lock().unwrap().graph)
    }

    pub fn version(&self, id: &str) -> i64 {
        let g = self.inner.lock().unwrap();
        version_of(&g.meta, id)
    }

    pub fn versions(&self, ids: &[String]) -> BTreeMap<String, i64> {
        let g = self.inner.lock().unwrap();
        ids.iter().map(|id| (id.clone(), version_of(&g.meta, id))).collect()
    }

    /// All-or-nothing. Any op whose `expect` differs from the node's current
    /// version refuses the whole batch with every conflict listed.
    pub fn write(&self, ops: Vec<Op>, by: &str) -> Result<Vec<Change>, WriteError> {
        let mut g = self.inner.lock().unwrap();
        let Inner { graph, meta } = &mut *g;

        // Versions as they will be after each op, starting from the stored ones.
        let mut cur: HashMap<String, i64> = HashMap::new();
        let mut conflicts = Vec::new();
        for op in &ops {
            if let Some((key, expect)) = op.versioned() {
                let v = *cur.entry(key.clone()).or_insert_with(|| version_of(meta, &key));
                if let Some(e) = expect {
                    // Only the first touch of a node/item in a batch is checked
                    // against the store; later ones see this batch's bumps.
                    let id = op.item_id().map(String::from).or_else(|| op.node().map(|(i, _)| i.to_string())).unwrap_or_default();
                    if e != v && !conflicts.iter().any(|c: &Conflict| c.id == id) {
                        let is_item = op.item_id().is_some();
                        conflicts.push(Conflict {
                            id: id.clone(), expected: Some(e), current: v,
                            node: if is_item { None } else { graph.get_node(&id).ok().flatten() },
                            is_item, item: if is_item { item_of(meta, &id) } else { None },
                        });
                    }
                }
                cur.insert(key, if op.is_delete() { 0 } else { v + 1 });
            }
        }
        if !conflicts.is_empty() {
            return Err(WriteError::Conflicts(conflicts));
        }

        // Edges: an endpoint missing on the server must be a code node (code
        // is never shared; each member extracts it), or added in this batch.
        let added: std::collections::HashSet<&str> = ops.iter().filter_map(|o| match o { Op::PutNode { node, .. } => Some(node.id.as_str()), _ => None }).collect();
        for op in &ops {
            if let Op::AddEdge { edge } = op {
                for end in [&edge.from, &edge.to] {
                    let known = gid_core::storage::wire::is_code_id(end) || added.contains(end.as_str())
                        || graph.get_node(end).ok().flatten().is_some();
                    if !known {
                        return Err(WriteError::Other(anyhow::anyhow!("edge {}→{}: no node {end}", edge.from, edge.to)));
                    }
                }
            }
        }
        let now = chrono::Utc::now().to_rfc3339();
        let tx = meta.transaction()?;
        let mut changes = Vec::with_capacity(ops.len());
        let mut running: HashMap<String, i64> = HashMap::new();
        for op in &ops {
            let version = match op.versioned() {
                Some((key, _)) => {
                    let v = *running.entry(key.clone()).or_insert_with(|| version_of(&tx, &key));
                    let next = if op.is_delete() { 0 } else { v + 1 };
                    running.insert(key.clone(), next);
                    if next == 0 {
                        tx.execute("DELETE FROM versions WHERE node_id = ?", params![key])?;
                    } else {
                        tx.execute("INSERT INTO versions(node_id, version) VALUES(?, ?)
                                    ON CONFLICT(node_id) DO UPDATE SET version = excluded.version", params![key, next])?;
                    }
                    next
                }
                None => 0,
            };
            // Items live in server.db, beside the graph (never in it).
            match op {
                Op::PutItem { item, .. } => {
                    tx.execute("INSERT INTO items(id, kind, title, body, meta, updated_by, updated_at) VALUES(?, ?, ?, ?, ?, ?, ?)
                                ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, title=excluded.title, body=excluded.body,
                                  meta=excluded.meta, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                               params![item.id, item.kind, item.title, item.body, item.meta.to_string(), by, now])?;
                }
                Op::DeleteItem { id, .. } => { tx.execute("DELETE FROM items WHERE id = ?", params![id])?; }
                _ => {}
            }
            tx.execute("INSERT INTO changes(op, target, version, by, at) VALUES(?, ?, ?, ?, ?)",
                       params![op.kind(), op.target(), version, by, now])?;
            changes.push(Change { seq: tx.last_insert_rowid(), op: op.kind().into(), target: op.target(), version, by: by.into(), at: now.clone() });
        }
        let batch: Vec<BatchOp> = ops.into_iter().filter_map(|o| {
            // Who wrote it, on the node itself (DESIGN-plan §7.2).
            match o {
                Op::PutNode { mut node, expect } => {
                    node.metadata.insert("updated_by".into(), Value::String(by.to_string()));
                    Op::PutNode { node, expect }.into_batch()
                }
                other => other.into_batch(),
            }
        }).collect();
        // FK-off batch: checked above that only code endpoints may dangle.
        if !batch.is_empty() {
            graph.execute_migration_batch(&batch).map_err(|e| WriteError::Other(anyhow::anyhow!("graph write: {e}")))?;
        }
        tx.commit()?;
        drop(g);
        self.notify.notify_waiters();
        Ok(changes)
    }

    pub fn item(&self, id: &str) -> Option<(Item, i64)> {
        let g = self.inner.lock().unwrap();
        let it = item_of(&g.meta, id)?;
        let v = version_of(&g.meta, &item_key(id));
        Some((it, v))
    }

    /// Every item (optionally of one kind) with its version.
    pub fn items(&self, kind: Option<&str>) -> anyhow::Result<Vec<(Item, i64)>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.meta.prepare("SELECT id FROM items WHERE (?1 IS NULL OR kind = ?1) ORDER BY id")?;
        let ids: Vec<String> = st.query_map(params![kind], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(ids.into_iter().filter_map(|id| item_of(&g.meta, &id).map(|it| { let v = version_of(&g.meta, &item_key(&id)); (it, v) })).collect())
    }

    pub fn changes_since(&self, since: i64, limit: usize) -> anyhow::Result<Vec<Change>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.meta.prepare("SELECT seq, op, target, version, by, at FROM changes WHERE seq > ? ORDER BY seq LIMIT ?")?;
        let rows = st.query_map(params![since, limit as i64], |r| Ok(Change {
            seq: r.get(0)?, op: r.get(1)?, target: r.get(2)?, version: r.get(3)?, by: r.get(4)?, at: r.get(5)?,
        }))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn head(&self) -> i64 {
        let g = self.inner.lock().unwrap();
        g.meta.query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |r| r.get(0)).unwrap_or(0)
    }

    pub fn member(&self, token: &str) -> Option<Member> {
        let g = self.inner.lock().unwrap();
        g.meta.query_row("SELECT name, role FROM members WHERE token_hash = ?", params![hash_token(token)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }).optional().ok().flatten().and_then(|(name, role)| Some(Member { name, role: Role::parse(&role)? }))
    }

    /// Returns the new token (shown once).
    pub fn add_member(&self, name: &str, role: Role) -> anyhow::Result<String> {
        let token = new_token();
        let g = self.inner.lock().unwrap();
        g.meta.execute("INSERT INTO members(token_hash, name, role, created_at) VALUES(?, ?, ?, ?)",
                       params![hash_token(&token), name, role.as_str(), chrono::Utc::now().to_rfc3339()])?;
        Ok(token)
    }

    pub fn remove_member(&self, name: &str) -> anyhow::Result<usize> {
        let g = self.inner.lock().unwrap();
        Ok(g.meta.execute("DELETE FROM members WHERE name = ?", params![name])?)
    }

    pub fn members(&self) -> anyhow::Result<Vec<Member>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.meta.prepare("SELECT name, role FROM members ORDER BY created_at")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|(n, r)| Some(Member { name: n, role: Role::parse(&r)? })).collect())
    }
}

fn item_of(c: &Connection, id: &str) -> Option<Item> {
    c.query_row("SELECT id, kind, title, body, meta, updated_by, updated_at FROM items WHERE id = ?", params![id], |r| Ok(Item {
        id: r.get(0)?, kind: r.get(1)?, title: r.get(2)?, body: r.get(3)?,
        meta: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
        updated_by: Some(r.get(5)?), updated_at: Some(r.get(6)?),
    })).optional().ok().flatten()
}

fn version_of(c: &Connection, id: &str) -> i64 {
    c.query_row("SELECT version FROM versions WHERE node_id = ?", params![id], |r| r.get(0)).unwrap_or(0)
}

/// All namespaces under the data directory, opened lazily.
pub struct Store {
    root: PathBuf,
    open: Mutex<HashMap<String, Arc<Namespace>>>,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Store {
        Store { root: root.into(), open: Mutex::new(HashMap::new()) }
    }

    pub fn root(&self) -> &Path { &self.root }

    /// An existing namespace (None if it was never created).
    pub fn get(&self, ns: &str) -> anyhow::Result<Option<Arc<Namespace>>> {
        if !valid_ns(ns) { return Ok(None); }
        if let Some(n) = self.open.lock().unwrap().get(ns) { return Ok(Some(n.clone())); }
        let dir = self.root.join(ns);
        if !dir.join("server.db").is_file() { return Ok(None); }
        let n = Arc::new(Namespace::open(&dir, ns)?);
        self.open.lock().unwrap().insert(ns.to_string(), n.clone());
        Ok(Some(n))
    }

    /// Create (admin CLI only; the HTTP API never creates namespaces).
    pub fn create(&self, ns: &str) -> anyhow::Result<Arc<Namespace>> {
        anyhow::ensure!(valid_ns(ns), "invalid namespace name {ns:?}");
        let dir = self.root.join(ns);
        anyhow::ensure!(!dir.join("server.db").exists(), "namespace {ns} already exists");
        let n = Arc::new(Namespace::open(&dir, ns)?);
        self.open.lock().unwrap().insert(ns.to_string(), n.clone());
        Ok(n)
    }

    pub fn list(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.root).map(|d| d.filter_map(|e| e.ok())
            .filter(|e| e.path().join("server.db").is_file())
            .filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default();
        v.sort();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gid_core::graph::{Edge, Node};

    fn ns() -> (tempfile::TempDir, Arc<Namespace>) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path());
        let n = s.create("p").unwrap();
        (d, n)
    }
    fn put(id: &str, title: &str, expect: Option<i64>) -> Op {
        Op::PutNode { node: Node::new(id, title), expect }
    }

    #[test]
    fn versions_bump_and_conflicts_refuse_whole_batch() {
        let (_d, n) = ns();
        let ch = n.write(vec![put("a", "A", None), put("b", "B", None)], "alice").unwrap();
        assert_eq!(ch.iter().map(|c| c.version).collect::<Vec<_>>(), vec![1, 1]);
        n.write(vec![put("a", "A2", Some(1))], "bob").unwrap();
        assert_eq!(n.version("a"), 2);

        // alice still thinks a is at 1: the whole batch (incl. b) is refused.
        match n.write(vec![put("b", "B2", Some(1)), put("a", "A3", Some(1))], "alice") {
            Err(WriteError::Conflicts(c)) => {
                assert_eq!(c.len(), 1);
                assert_eq!((c[0].id.as_str(), c[0].expected, c[0].current), ("a", Some(1), 2));
                assert_eq!(c[0].node.as_ref().unwrap().title, "A2");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(n.read(|g| g.get_node("b").unwrap().unwrap().title), "B", "nothing written");
        assert_eq!(n.version("b"), 1);
        assert_eq!(n.head(), 3, "refused batch left no changes");
    }

    #[test]
    fn same_node_twice_in_one_batch_and_delete() {
        let (_d, n) = ns();
        n.write(vec![put("a", "A", None), put("a", "A'", Some(0))], "x").unwrap_err();
        let ch = n.write(vec![put("a", "A", Some(0)), put("a", "A'", None)], "x").unwrap();
        assert_eq!(ch[1].version, 2);
        n.write(vec![Op::DeleteNode { id: "a".into(), expect: Some(2) }], "x").unwrap();
        assert_eq!(n.version("a"), 0);
        assert!(n.read(|g| g.get_node("a").unwrap()).is_none());
        // Re-create after delete: expect 0.
        n.write(vec![put("a", "again", Some(0))], "x").unwrap();
        assert_eq!(n.version("a"), 1);
    }

    #[test]
    fn edges_changes_and_updated_by() {
        let (_d, n) = ns();
        n.write(vec![put("a", "A", None), put("b", "B", None),
                     Op::AddEdge { edge: Edge::new("a", "b", "depends_on") }], "alice").unwrap();
        assert_eq!(n.read(|g| g.get_edges("a").unwrap().len()), 1);
        assert_eq!(n.read(|g| g.get_node("a").unwrap().unwrap().metadata.get("updated_by").cloned()), Some(Value::String("alice".into())));
        let ch = n.changes_since(0, 100).unwrap();
        assert_eq!(ch.iter().map(|c| c.op.as_str()).collect::<Vec<_>>(), vec!["put_node", "put_node", "add_edge"]);
        assert_eq!(ch[2].target, "a→b:depends_on");
        assert_eq!(n.changes_since(2, 100).unwrap().len(), 1);
    }

    #[test]
    fn failed_graph_write_leaves_no_versions() {
        let (_d, n) = ns();
        // Edge to a missing node: the graph refuses (FK), so no version/change.
        let r = n.write(vec![put("a", "A", None), Op::AddEdge { edge: Edge::new("a", "missing", "x") }], "x");
        assert!(matches!(r, Err(WriteError::Other(_))), "dangling edge to a non-code node is refused: {r:?}");
        assert_eq!(n.version("a"), 0, "version not bumped");
        assert_eq!(n.head(), 0, "no change recorded");
        assert!(n.read(|g| g.get_node("a").unwrap()).is_none(), "graph rolled back");
    }

    #[test]
    fn task_to_code_edges_are_kept_without_the_code_node() {
        let (_d, n) = ns();
        n.write(vec![put("task-1", "T", None), Op::AddEdge { edge: Edge::new("task-1", "func:src/a.rs:main", "implements") }], "a").unwrap();
        let es = n.read(|g| g.get_edges("task-1").unwrap());
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].to, "func:src/a.rs:main");
        assert!(n.read(|g| g.get_node("func:src/a.rs:main").unwrap()).is_none(), "the code node itself is not on the server");
    }

    #[test]
    fn items_live_beside_the_graph() {
        let (_d, n) = ns();
        let it = |id: &str, body: &str| Item { id: id.into(), kind: "doc".into(), title: "T".into(), body: body.into(), meta: serde_json::json!({"day": "2026-12-04"}), ..Default::default() };
        let ch = n.write(vec![Op::PutItem { item: it("doc:a", "v1"), expect: Some(0) }], "alice").unwrap();
        assert_eq!((ch[0].op.as_str(), ch[0].target.as_str(), ch[0].version), ("put_item", "doc:a", 1));
        assert_eq!(n.read(|g| g.get_node_count().unwrap()), 0, "nothing in the graph");
        let (got, v) = n.item("doc:a").unwrap();
        assert_eq!((got.body.as_str(), got.updated_by.as_deref(), v), ("v1", Some("alice"), 1));
        // Stale write → conflict carrying the winning item.
        n.write(vec![Op::PutItem { item: it("doc:a", "v2"), expect: Some(1) }], "bob").unwrap();
        match n.write(vec![Op::PutItem { item: it("doc:a", "mine"), expect: Some(1) }], "alice") {
            Err(WriteError::Conflicts(c)) => { assert!(c[0].is_item); assert_eq!(c[0].item.as_ref().unwrap().body, "v2"); }
            other => panic!("{other:?}"),
        }
        // A node and an item may share an id string without colliding.
        n.write(vec![Op::PutNode { node: Node::new("doc:a", "a task"), expect: Some(0) }], "a").unwrap();
        assert_eq!(n.version("doc:a"), 1);
        assert_eq!(n.items(Some("doc")).unwrap().len(), 1);
        n.write(vec![Op::DeleteItem { id: "doc:a".into(), expect: Some(2) }], "bob").unwrap();
        assert!(n.item("doc:a").is_none());
        assert!(n.read(|g| g.get_node("doc:a").unwrap()).is_some(), "the node is untouched");
    }

    #[test]
    fn members_tokens_hashed() {
        let (d, n) = ns();
        let t = n.add_member("bob", Role::Writer).unwrap();
        assert!(t.starts_with("gid_") && t.len() == 68);
        assert_eq!(n.member(&t), Some(Member { name: "bob".into(), role: Role::Writer }));
        assert_eq!(n.member("gid_wrong"), None);
        let raw = std::fs::read(d.path().join("p/server.db")).unwrap();
        assert!(!raw.windows(t.len()).any(|w| w == t.as_bytes()), "plaintext token never stored");
        assert_eq!(n.remove_member("bob").unwrap(), 1);
        assert_eq!(n.member(&t), None);
    }

    #[test]
    fn namespace_names() {
        assert!(valid_ns("provable-inference"));
        for bad in ["", "../x", ".hidden", "a/b", "a b"] { assert!(!valid_ns(bad), "{bad}"); }
        let d = tempfile::tempdir().unwrap();
        let s = Store::new(d.path());
        assert!(s.get("nope").unwrap().is_none(), "API never creates");
        s.create("p").unwrap();
        assert!(s.create("p").is_err());
        assert_eq!(s.list(), vec!["p".to_string()]);
    }
}
