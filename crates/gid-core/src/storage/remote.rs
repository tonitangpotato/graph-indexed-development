//! Client side of a shared project graph (DESIGN-plan §7.3).
//!
//! [`RemoteStorage`] is a `GraphStorage` over a local cache and never touches
//! the network: reads come from the cache; every write lands in the cache
//! and is queued in an outbox. [`Syncer`] does the network part: it pushes
//! the outbox to gid-server and pulls everyone else's changes into the
//! cache. So the graph works offline, and a slow server never blocks a tool.
//!
//! Cache directory layout (both are plain SQLite files):
//!   graph.db  — a normal gid-core `SqliteStorage` (any gid tool can read it)
//!   sync.db   — server versions of nodes, the outbox, conflicts, the cursor
//!
//! Conflicts: **the server wins**. A local write to a node someone else
//! changed first is taken out of the outbox and kept in `conflicts` (with
//! the server's version) for a person to redo; nothing is merged
//! automatically.
//!
//! Ordering: a write is queued in the outbox BEFORE it is applied to the
//! cache (two files, no shared transaction). A crash in between leaves the
//! op queued but not cached; it is pushed anyway and comes back to the cache
//! on the next pull — nothing is lost. The opposite order could lose it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::graph::{Edge, Node, ProjectMeta};
use crate::storage::error::{StorageError, StorageOp};
use crate::storage::wire::{item_key, parse_edge_target, Change, Conflict, Item, Op};
use crate::storage::{BatchOp, GraphStorage, NodeFilter, SqliteStorage};
use crate::task_graph_knowledge::KnowledgeNode;

const SYNC_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS versions (node_id TEXT PRIMARY KEY, version INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS outbox (id INTEGER PRIMARY KEY AUTOINCREMENT, op TEXT NOT NULL, at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS conflicts (
    id INTEGER PRIMARY KEY AUTOINCREMENT, node_id TEXT NOT NULL,
    local_op TEXT NOT NULL, remote TEXT, reason TEXT NOT NULL, at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS items (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, meta TEXT NOT NULL,
    updated_by TEXT, updated_at TEXT);
CREATE INDEX IF NOT EXISTS ix_items_kind ON items(kind);
";

fn sync_db(dir: &Path) -> Result<Connection, StorageError> {
    std::fs::create_dir_all(dir)?;
    let c = Connection::open(dir.join("sync.db"))?;
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
    c.execute_batch(SYNC_SCHEMA)?;
    Ok(c)
}

fn now() -> String { chrono::Utc::now().to_rfc3339() }

fn bad(detail: impl Into<String>) -> StorageError {
    StorageError::InvalidData { op: StorageOp::Write, detail: detail.into(), source: None }
}

/// A conflict kept for a person to look at.
#[derive(Debug, Clone, serde::Serialize)]
pub struct KeptConflict {
    pub id: i64,
    pub node_id: String,
    pub local_op: Op,
    /// The server's node at the time (None = deleted there).
    pub remote: Option<Node>,
    /// For item conflicts: the server's item.
    pub remote_item: Option<Item>,
    pub reason: String,
    pub at: String,
}

/// `dir` is a shared project's cache (has a sync.db).
pub fn is_shared_cache(dir: &Path) -> bool { dir.join("sync.db").is_file() }

/// Node types of the code layer: each collaborator extracts their own
/// checkout, so code nodes are never shared (DESIGN-plan §7.1).
pub const CODE_NODE_TYPES: &[&str] = &["file", "class", "function", "method", "module", "constant",
                                        "interface", "enum", "type_alias", "trait", "struct", "impl"];
use crate::storage::wire::is_code_id;

/// Is this op shared? Code nodes and code→code edges (the extracted call
/// graph) stay local; an edge between a shared node and a code node (task
/// → implements → func) is shared: both sides extract the same repo, so the
/// code id resolves on each machine.
fn shared_layer(op: &Op, cache: Option<&SqliteStorage>) -> bool {
    let is_code = |n: &Node| is_code_id(&n.id) || n.source.as_deref() == Some("extract")
        || n.node_type.as_deref().is_some_and(|t| CODE_NODE_TYPES.contains(&t));
    let code_node = |id: &str| is_code_id(id) || cache.and_then(|c| c.get_node(id).ok().flatten()).is_some_and(|n| is_code(&n));
    match op {
        Op::PutNode { node, .. } => !is_code(node),
        Op::AddEdge { edge } => !(code_node(&edge.from) && code_node(&edge.to)),
        Op::RemoveEdge { from, to, .. } => !(code_node(from) && code_node(to)),
        other => other.node().map(|(id, _)| !code_node(id)).unwrap_or(true),
    }
}

/// Queue ops already applied to the cache (callers that write graph.db
/// themselves, e.g. the diff save). Code-layer ops are left out.
pub fn queue(dir: &Path, ops: &[BatchOp]) -> Result<(), StorageError> {
    let c = sync_db(dir)?;
    let cache = SqliteStorage::open(dir.join("graph.db")).ok();
    let at = now();
    for op in to_ops(ops).into_iter().filter(|o| shared_layer(o, cache.as_ref())) {
        c.execute("INSERT INTO outbox(op, at) VALUES(?, ?)", params![serde_json::to_string(&op)?, at])?;
    }
    Ok(())
}

/// Unsent writes in a cache dir (cheap; for a sync loop deciding to push).
pub fn pending_in(dir: &Path) -> usize {
    if !is_shared_cache(dir) { return 0; }
    sync_db(dir).ok().and_then(|c| c.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get::<_, i64>(0)).ok()).unwrap_or(0) as usize
}

pub fn conflicts_in(dir: &Path) -> Vec<KeptConflict> {
    if !is_shared_cache(dir) { return Vec::new(); }
    sync_db(dir).ok().and_then(|c| conflicts(&c).ok()).unwrap_or_default()
}

pub fn dismiss_in(dir: &Path, id: i64) -> bool {
    sync_db(dir).ok().and_then(|c| c.execute("DELETE FROM conflicts WHERE id = ?", params![id]).ok()).unwrap_or(0) > 0
}

// ── items: shared content beside the graph (DESIGN-plan §7.4c) ─────────────

fn write_item_row(c: &Connection, it: &Item) -> Result<(), StorageError> {
    c.execute("INSERT INTO items(id, kind, title, body, meta, updated_by, updated_at) VALUES(?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, title=excluded.title, body=excluded.body, meta=excluded.meta,
                 updated_by=excluded.updated_by, updated_at=excluded.updated_at",
              params![it.id, it.kind, it.title, it.body, it.meta.to_string(), it.updated_by, it.updated_at])?;
    Ok(())
}

fn row_item(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item { id: r.get(0)?, kind: r.get(1)?, title: r.get(2)?, body: r.get(3)?,
              meta: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
              updated_by: r.get(5)?, updated_at: r.get(6)? })
}

/// Write an item locally and queue it for the server (outbox first).
pub fn put_item(dir: &Path, item: &Item) -> Result<(), StorageError> {
    let c = sync_db(dir)?;
    c.execute("INSERT INTO outbox(op, at) VALUES(?, ?)", params![serde_json::to_string(&Op::PutItem { item: item.clone(), expect: None })?, now()])?;
    write_item_row(&c, item)
}

pub fn delete_item(dir: &Path, id: &str) -> Result<(), StorageError> {
    let c = sync_db(dir)?;
    c.execute("INSERT INTO outbox(op, at) VALUES(?, ?)", params![serde_json::to_string(&Op::DeleteItem { id: id.into(), expect: None })?, now()])?;
    c.execute("DELETE FROM items WHERE id = ?", params![id])?;
    Ok(())
}

pub fn item_in(dir: &Path, id: &str) -> Option<Item> {
    if !is_shared_cache(dir) { return None; }
    let c = sync_db(dir).ok()?;
    c.query_row("SELECT id, kind, title, body, meta, updated_by, updated_at FROM items WHERE id = ?", params![id], row_item).optional().ok().flatten()
}

pub fn items_in(dir: &Path, kind: &str) -> Vec<Item> {
    if !is_shared_cache(dir) { return Vec::new(); }
    let Ok(c) = sync_db(dir) else { return Vec::new() };
    let Ok(mut st) = c.prepare("SELECT id, kind, title, body, meta, updated_by, updated_at FROM items WHERE kind = ? ORDER BY id") else { return Vec::new() };
    st.query_map(params![kind], row_item).map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default()
}

// ── RemoteStorage ──────────────────────────────────────────────────────────

pub struct RemoteStorage {
    cache: SqliteStorage,
    sync: Connection,
}

impl RemoteStorage {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let dir = dir.as_ref();
        let sync = sync_db(dir)?;
        let cache = SqliteStorage::open(dir.join("graph.db"))?;
        Ok(RemoteStorage { cache, sync })
    }

    fn queue(&self, ops: &[Op]) -> Result<(), StorageError> {
        let at = now();
        for op in ops.iter().filter(|o| shared_layer(o, Some(&self.cache))) {
            self.sync.execute("INSERT INTO outbox(op, at) VALUES(?, ?)", params![serde_json::to_string(op)?, at])?;
        }
        Ok(())
    }

    /// Writes not yet accepted by the server.
    pub fn pending(&self) -> Result<usize, StorageError> {
        Ok(self.sync.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get::<_, i64>(0))? as usize)
    }

    pub fn conflicts(&self) -> Result<Vec<KeptConflict>, StorageError> { conflicts(&self.sync) }

    pub fn dismiss_conflict(&self, id: i64) -> Result<bool, StorageError> {
        Ok(self.sync.execute("DELETE FROM conflicts WHERE id = ?", params![id])? > 0)
    }
}

fn to_ops(ops: &[BatchOp]) -> Vec<Op> {
    // The outbox is a file and goes to the server: redact like the cache does.
    ops.iter().map(|o| match o.clone() {
        BatchOp::PutNode(mut node) => { crate::storage::gitint::redact_node(&mut node); Op::PutNode { node, expect: None } }
        BatchOp::SetMetadata(id, mut m) => { crate::storage::gitint::redact_metadata(&id, &mut m); Op::SetMetadata { id, metadata: m, expect: None } }
        BatchOp::DeleteNode(id) => Op::DeleteNode { id, expect: None },
        BatchOp::AddEdge(edge) => Op::AddEdge { edge },
        BatchOp::RemoveEdge { from, to, relation } => Op::RemoveEdge { from, to, relation },
        BatchOp::SetTags(id, tags) => Op::SetTags { id, tags, expect: None },
        BatchOp::SetKnowledge(id, knowledge) => Op::SetKnowledge { id, knowledge, expect: None },
    }).collect()
}

impl GraphStorage for RemoteStorage {
    fn put_node(&self, node: &Node) -> Result<(), StorageError> {
        let mut clean = node.clone();
        crate::storage::gitint::redact_node(&mut clean);
        self.queue(&[Op::PutNode { node: clean, expect: None }])?;
        self.cache.put_node(node)
    }
    fn get_node(&self, id: &str) -> Result<Option<Node>, StorageError> { self.cache.get_node(id) }
    fn delete_node(&self, id: &str) -> Result<(), StorageError> {
        self.queue(&[Op::DeleteNode { id: id.into(), expect: None }])?;
        self.cache.delete_node(id)
    }
    fn get_edges(&self, node_id: &str) -> Result<Vec<Edge>, StorageError> { self.cache.get_edges(node_id) }
    fn add_edge(&self, edge: &Edge) -> Result<(), StorageError> {
        self.queue(&[Op::AddEdge { edge: edge.clone() }])?;
        self.cache.add_edge(edge)
    }
    fn remove_edge(&self, from: &str, to: &str, relation: &str) -> Result<(), StorageError> {
        self.queue(&[Op::RemoveEdge { from: from.into(), to: to.into(), relation: relation.into() }])?;
        self.cache.remove_edge(from, to, relation)
    }
    fn query_nodes(&self, filter: &NodeFilter) -> Result<Vec<Node>, StorageError> { self.cache.query_nodes(filter) }
    fn search(&self, query: &str) -> Result<Vec<Node>, StorageError> { self.cache.search(query) }
    fn get_tags(&self, node_id: &str) -> Result<Vec<String>, StorageError> { self.cache.get_tags(node_id) }
    fn set_tags(&self, node_id: &str, tags: &[String]) -> Result<(), StorageError> {
        self.queue(&[Op::SetTags { id: node_id.into(), tags: tags.to_vec(), expect: None }])?;
        self.cache.set_tags(node_id, tags)
    }
    fn get_metadata(&self, node_id: &str) -> Result<HashMap<String, Value>, StorageError> { self.cache.get_metadata(node_id) }
    fn set_metadata(&self, node_id: &str, metadata: &HashMap<String, Value>) -> Result<(), StorageError> {
        let mut clean = metadata.clone();
        crate::storage::gitint::redact_metadata(node_id, &mut clean);
        self.queue(&[Op::SetMetadata { id: node_id.into(), metadata: clean, expect: None }])?;
        self.cache.set_metadata(node_id, metadata)
    }
    /// Project meta is per copy (not shared).
    fn get_project_meta(&self) -> Result<Option<ProjectMeta>, StorageError> { self.cache.get_project_meta() }
    fn set_project_meta(&self, meta: &ProjectMeta) -> Result<(), StorageError> { self.cache.set_project_meta(meta) }
    fn get_knowledge(&self, node_id: &str) -> Result<Option<KnowledgeNode>, StorageError> { self.cache.get_knowledge(node_id) }
    fn set_knowledge(&self, node_id: &str, knowledge: &KnowledgeNode) -> Result<(), StorageError> {
        self.queue(&[Op::SetKnowledge { id: node_id.into(), knowledge: knowledge.clone(), expect: None }])?;
        self.cache.set_knowledge(node_id, knowledge)
    }
    fn get_node_count(&self) -> Result<usize, StorageError> { self.cache.get_node_count() }
    fn get_edge_count(&self) -> Result<usize, StorageError> { self.cache.get_edge_count() }
    fn get_all_node_ids(&self) -> Result<Vec<String>, StorageError> { self.cache.get_all_node_ids() }
    fn execute_batch(&self, ops: &[BatchOp]) -> Result<(), StorageError> {
        self.queue(&to_ops(ops))?;
        self.cache.execute_batch(ops)
    }
}

// ── sync state helpers (shared by both sides) ──────────────────────────────

fn known(c: &Connection, id: &str) -> i64 {
    c.query_row("SELECT version FROM versions WHERE node_id = ?", params![id], |r| r.get(0)).unwrap_or(0)
}

fn set_known(c: &Connection, id: &str, v: i64) -> Result<(), StorageError> {
    if v == 0 {
        c.execute("DELETE FROM versions WHERE node_id = ?", params![id])?;
    } else {
        c.execute("INSERT INTO versions(node_id, version) VALUES(?, ?) ON CONFLICT(node_id) DO UPDATE SET version = excluded.version",
                  params![id, v])?;
    }
    Ok(())
}

fn state(c: &Connection, k: &str) -> Option<String> {
    c.query_row("SELECT value FROM state WHERE key = ?", params![k], |r| r.get(0)).optional().ok().flatten()
}

fn set_state(c: &Connection, k: &str, v: &str) -> Result<(), StorageError> {
    c.execute("INSERT INTO state(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![k, v])?;
    Ok(())
}

fn outbox(c: &Connection) -> Result<Vec<(i64, Op)>, StorageError> {
    let mut st = c.prepare("SELECT id, op FROM outbox ORDER BY id")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for r in rows {
        let (id, j) = r?;
        out.push((id, serde_json::from_str(&j)?));
    }
    Ok(out)
}

fn conflicts(c: &Connection) -> Result<Vec<KeptConflict>, StorageError> {
    let mut st = c.prepare("SELECT id, node_id, local_op, remote, reason, at FROM conflicts ORDER BY id")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                                         r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?)))?;
    let mut out = Vec::new();
    for r in rows {
        let (id, node_id, op, remote, reason, at) = r?;
        let local_op: Op = serde_json::from_str(&op)?;
        let is_item = local_op.item_id().is_some();
        out.push(KeptConflict { id, node_id, local_op,
                                remote: if is_item { None } else { remote.as_deref().and_then(|j| serde_json::from_str(j).ok()) },
                                remote_item: if is_item { remote.as_deref().and_then(|j| serde_json::from_str(j).ok()) } else { None },
                                reason, at });
    }
    Ok(out)
}

/// An item conflict: keep the local op (with the server's item) for a person
/// or for an automatic reconcile (the context).
fn keep_conflicting_item(c: &Connection, item_id: &str, remote: Option<&Item>, reason: &str) -> Result<usize, StorageError> {
    let remote = remote.map(serde_json::to_string).transpose()?;
    let mut n = 0;
    for (id, op) in outbox(c)? {
        if op.item_id() == Some(item_id) {
            c.execute("INSERT INTO conflicts(node_id, local_op, remote, reason, at) VALUES(?, ?, ?, ?, ?)",
                      params![item_id, serde_json::to_string(&op)?, remote, reason, now()])?;
            c.execute("DELETE FROM outbox WHERE id = ?", params![id])?;
            n += 1;
        }
    }
    Ok(n)
}

/// Move every outbox op that touches `node_id` into `conflicts`.
fn keep_conflicting(c: &Connection, node_id: &str, remote: Option<&Node>, reason: &str) -> Result<usize, StorageError> {
    let remote = remote.map(serde_json::to_string).transpose()?;
    let mut n = 0;
    for (id, op) in outbox(c)? {
        let touches = match &op {
            Op::AddEdge { edge } => edge.from == node_id || edge.to == node_id,
            Op::RemoveEdge { from, to, .. } => from == node_id || to == node_id,
            other => other.node().map(|(i, _)| i == node_id).or_else(|| other.item_id().map(|i| i == node_id)).unwrap_or(false),
        };
        if touches {
            c.execute("INSERT INTO conflicts(node_id, local_op, remote, reason, at) VALUES(?, ?, ?, ?, ?)",
                      params![node_id, serde_json::to_string(&op)?, remote, reason, now()])?;
            c.execute("DELETE FROM outbox WHERE id = ?", params![id])?;
            n += 1;
        }
    }
    Ok(n)
}

fn pending_nodes(c: &Connection) -> Result<HashSet<String>, StorageError> {
    let mut s = HashSet::new();
    for (_, op) in outbox(c)? {
        match &op {
            Op::AddEdge { edge } => { s.insert(edge.from.clone()); s.insert(edge.to.clone()); }
            Op::RemoveEdge { from, to, .. } => { s.insert(from.clone()); s.insert(to.clone()); }
            other => {
                if let Some((id, _)) = other.node() { s.insert(id.to_string()); }
                if let Some(id) = other.item_id() { s.insert(item_key(id)); }
            }
        }
    }
    Ok(s)
}

const PUSH_CHUNK: usize = 1000;
const PUSH_BYTES: usize = 4 * 1024 * 1024;

// ── Syncer ─────────────────────────────────────────────────────────────────

/// What one `sync` did.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: usize,
    pub conflicts: usize,
    pub head: i64,
}

#[derive(Debug)]
pub enum SyncError {
    /// Server unreachable: the outbox is kept; try again later.
    Offline(String),
    /// Bad token / not a member (401/403/429).
    Auth(String),
    Other(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::Offline(e) => write!(f, "offline: {e}"),
            SyncError::Auth(e) => write!(f, "not authorized: {e}"),
            SyncError::Other(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for SyncError {}

impl From<StorageError> for SyncError {
    fn from(e: StorageError) -> Self { SyncError::Other(e.to_string()) }
}
impl From<rusqlite::Error> for SyncError {
    fn from(e: rusqlite::Error) -> Self { SyncError::Other(e.to_string()) }
}
impl From<serde_json::Error> for SyncError {
    fn from(e: serde_json::Error) -> Self { SyncError::Other(e.to_string()) }
}

/// Network side of one shared project. Holds its own connections to the
/// cache files, so it can run beside any number of `RemoteStorage`s.
pub struct Syncer {
    dir: PathBuf,
    base: String,
    ns: String,
    token: String,
    http: reqwest::Client,
}

impl Syncer {
    /// `server` like `https://gid.example.com`; `ns` = the project on it.
    pub fn new(dir: impl Into<PathBuf>, server: &str, ns: &str, token: &str) -> Syncer {
        Syncer {
            dir: dir.into(),
            base: format!("{}/g/{}", server.trim_end_matches('/'), ns),
            ns: ns.to_string(),
            token: token.to_string(),
            http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(90)).build().unwrap_or_default(),
        }
    }

    pub fn ns(&self) -> &str { &self.ns }

    async fn call(&self, req: reqwest::RequestBuilder) -> Result<(u16, Value), SyncError> {
        let r = req.bearer_auth(&self.token).send().await.map_err(|e| SyncError::Offline(e.to_string()))?;
        let code = r.status().as_u16();
        let v = r.json::<Value>().await.unwrap_or(Value::Null);
        match code {
            401 | 403 | 429 => Err(SyncError::Auth(format!("{code} {}", v["error"].as_str().unwrap_or("")))),
            500..=599 => Err(SyncError::Offline(format!("server {code}"))),
            _ => Ok((code, v)),
        }
    }

    async fn get(&self, path: &str) -> Result<(u16, Value), SyncError> {
        self.call(self.http.get(format!("{}{path}", self.base))).await
    }

    /// Push, then pull. Offline → the outbox stays for next time.
    pub async fn sync(&self) -> Result<SyncReport, SyncError> {
        let mut rep = SyncReport::default();
        if self.cursor()?.is_none() {
            self.bootstrap().await?;
        }
        // Pull first so a push is checked against what others already did:
        // a conflict found here costs no failed round trip.
        let (pulled, c1) = self.pull(0).await?;
        let (pushed, c2) = self.push().await?;
        let (pulled2, c3) = self.pull(0).await?;
        rep.pulled = pulled + pulled2;
        rep.pushed = pushed;
        rep.conflicts = c1 + c2 + c3;
        rep.head = self.cursor()?.unwrap_or(0);
        Ok(rep)
    }

    /// Wait up to `secs` for others' changes and apply them (background loop).
    pub async fn wait_and_pull(&self, secs: u64) -> Result<(usize, usize), SyncError> {
        if self.cursor()?.is_none() { self.bootstrap().await?; }
        self.pull(secs.min(60)).await
    }

    fn cursor(&self) -> Result<Option<i64>, SyncError> {
        let c = sync_db(&self.dir)?;
        Ok(state(&c, "cursor").and_then(|s| s.parse().ok()))
    }

    /// Fill an empty cache from the server's snapshot.
    async fn bootstrap(&self) -> Result<(), SyncError> {
        let (code, s) = self.get("/snapshot").await?;
        if code != 200 { return Err(SyncError::Other(format!("snapshot: {code} {s}"))); }
        let cache = SqliteStorage::open(self.dir.join("graph.db"))?;
        let c = sync_db(&self.dir)?;
        let mut batch = Vec::new();
        for item in s["nodes"].as_array().cloned().unwrap_or_default() {
            let node: Node = serde_json::from_value(item["node"].clone()).map_err(|e| SyncError::Other(e.to_string()))?;
            set_known(&c, &node.id, item["version"].as_i64().unwrap_or(0))?;
            batch.push(BatchOp::PutNode(node));
        }
        for e in s["edges"].as_array().cloned().unwrap_or_default() {
            let edge: Edge = serde_json::from_value(e).map_err(|e| SyncError::Other(e.to_string()))?;
            batch.push(BatchOp::AddEdge(edge));
        }
        // Edges may point at code nodes this machine has not extracted yet.
        cache.execute_migration_batch(&batch)?;
        for x in s["items"].as_array().cloned().unwrap_or_default() {
            let it: Item = serde_json::from_value(x["item"].clone()).map_err(|e| SyncError::Other(e.to_string()))?;
            set_known(&c, &item_key(&it.id), x["version"].as_i64().unwrap_or(0))?;
            write_item_row(&c, &it)?;
        }
        set_state(&c, "cursor", &s["head"].as_i64().unwrap_or(0).to_string())?;
        Ok(())
    }

    /// Rebuild the cache from the server (drops nothing from the outbox).
    pub async fn resync(&self) -> Result<(), SyncError> {
        let cache = SqliteStorage::open(self.dir.join("graph.db"))?;
        let ids = cache.get_all_node_ids()?;
        cache.execute_batch(&ids.into_iter().map(BatchOp::DeleteNode).collect::<Vec<_>>())?;
        let c = sync_db(&self.dir)?;
        c.execute("DELETE FROM versions", [])?;
        c.execute("DELETE FROM items", [])?;
        c.execute("DELETE FROM state WHERE key = 'cursor'", [])?;
        drop(cache);
        self.bootstrap().await
    }

    /// Apply the server's changes after the cursor. Returns (applied, conflicts).
    async fn pull(&self, wait: u64) -> Result<(usize, usize), SyncError> {
        let since = self.cursor()?.unwrap_or(0);
        let (code, v) = self.get(&format!("/changes?since={since}&wait={wait}")).await?;
        if code != 200 { return Err(SyncError::Other(format!("changes: {code} {v}"))); }
        let changes: Vec<Change> = serde_json::from_value(v["changes"].clone()).map_err(|e| SyncError::Other(e.to_string()))?;
        let (mut applied, mut conflicts) = (0, 0);
        for ch in changes {
            let (a, k) = self.apply(&ch).await?;
            applied += a;
            conflicts += k;
            set_state(&sync_db(&self.dir)?, "cursor", &ch.seq.to_string())?;
        }
        Ok((applied, conflicts))
    }

    async fn apply(&self, ch: &Change) -> Result<(usize, usize), SyncError> {
        let c = sync_db(&self.dir)?;
        let cache = SqliteStorage::open(self.dir.join("graph.db"))?;
        match ch.op.as_str() {
            "put_item" | "delete_item" => {
                let id = ch.target.as_str();
                let key = item_key(id);
                let mine = known(&c, &key);
                if ch.version != 0 && ch.version <= mine { return Ok((0, 0)); }
                let (code, v) = self.get(&format!("/items/{}", urlenc(id))).await?;
                let (item, ver) = if code == 200 {
                    (Some(serde_json::from_value::<Item>(v["item"].clone()).map_err(|e| SyncError::Other(e.to_string()))?), v["version"].as_i64().unwrap_or(0))
                } else { (None, 0) };
                if ver != 0 && ver <= mine { return Ok((0, 0)); }
                let k = if pending_nodes(&c)?.contains(&key) {
                    keep_conflicting_item(&c, id, item.as_ref(), &format!("{} changed it first ({})", ch.by, ch.op))?
                } else { 0 };
                match &item {
                    Some(it) => write_item_row(&c, it)?,
                    None => { c.execute("DELETE FROM items WHERE id = ?", params![id])?; }
                }
                set_known(&c, &key, ver)?;
                Ok((1, usize::from(k > 0)))
            }
            "add_edge" | "remove_edge" => {
                let Some((from, to, rel)) = parse_edge_target(&ch.target) else { return Ok((0, 0)) };
                // Idempotent either way: remove the local copy first.
                cache.remove_edge(from, to, rel)?;
                if ch.op == "add_edge" {
                    let (code, v) = self.get(&format!("/edges/{}", urlenc(from))).await?;
                    if code == 200 {
                        let edges: Vec<Edge> = serde_json::from_value(v).unwrap_or_default();
                        if let Some(e) = edges.into_iter().find(|e| e.from == from && e.to == to && e.relation == rel) {
                            // A code endpoint may not be extracted here (yet): keep the edge.
                            let ok = |id: &str| -> Result<bool, StorageError> { Ok(is_code_id(id) || cache.get_node(id)?.is_some()) };
                            if ok(from)? && ok(to)? {
                                cache.execute_migration_batch(&[BatchOp::AddEdge(e)])?;
                            }
                        }
                    }
                }
                Ok((1, 0))
            }
            _ => {
                let id = ch.target.as_str();
                let mine = known(&c, id);
                // Our own write coming back, or older than what we have.
                if ch.version != 0 && ch.version <= mine { return Ok((0, 0)); }
                let (code, v) = self.get(&format!("/nodes/{}", urlenc(id))).await?;
                let (node, ver) = if code == 200 {
                    let node: Node = serde_json::from_value(v["node"].clone()).map_err(|e| SyncError::Other(e.to_string()))?;
                    (Some(node), v["version"].as_i64().unwrap_or(0))
                } else { (None, 0) };
                if ver != 0 && ver <= mine { return Ok((0, 0)); }
                // Someone else changed a node we have unsent edits to.
                let k = if pending_nodes(&c)?.contains(id) {
                    keep_conflicting(&c, id, node.as_ref(), &format!("{} changed it first ({})", ch.by, ch.op))?
                } else { 0 };
                match &node {
                    Some(n) => { cache.put_node(n)?; if !n.knowledge.is_empty() { cache.set_knowledge(id, &n.knowledge)?; } }
                    None => { if cache.get_node(id)?.is_some() { cache.delete_node(id)?; } }
                }
                set_known(&c, id, ver)?;
                Ok((1, usize::from(k > 0)))
            }
        }
    }

    /// Send the outbox as one batch. Returns (pushed ops, conflicts).
    async fn push(&self) -> Result<(usize, usize), SyncError> {
        let c = sync_db(&self.dir)?;
        // Chunks well under the server's per-batch cap; the rest goes next.
        // Chunks under the server's per-batch caps (2000 ops, 8 MB body):
        // shared documents can be large.
        let mut pending: Vec<(i64, Op)> = Vec::new();
        let mut bytes = 0usize;
        for (id, op) in outbox(&c)? {
            let n = serde_json::to_string(&op).map(|j| j.len()).unwrap_or(0);
            if !pending.is_empty() && (pending.len() >= PUSH_CHUNK || bytes + n > PUSH_BYTES) { break; }
            bytes += n;
            pending.push((id, op));
        }
        if pending.is_empty() { return Ok((0, 0)); }
        // Expected versions: what we last saw, bumped by earlier ops in this batch.
        let mut running: HashMap<String, i64> = HashMap::new();
        let mut ops = Vec::with_capacity(pending.len());
        for (_, op) in &pending {
            let mut op = op.clone();
            if let Some((key, _)) = op.versioned() {
                let v = *running.entry(key.clone()).or_insert_with(|| known(&c, &key));
                op.set_expect(Some(v));
                running.insert(key, if op.is_delete() { 0 } else { v + 1 });
            }
            ops.push(op);
        }
        let (code, v) = self.call(self.http.post(format!("{}/batch", self.base)).json(&serde_json::json!({"ops": ops}))).await?;
        match code {
            200 => {
                let changes: Vec<Change> = serde_json::from_value(v["changes"].clone()).unwrap_or_default();
                for ch in &changes {
                    if ch.op.ends_with("_item") { set_known(&c, &item_key(&ch.target), ch.version)?; }
                    else if !ch.op.ends_with("_edge") { set_known(&c, &ch.target, ch.version)?; }
                }
                let last = pending.last().map(|(id, _)| *id).unwrap_or(0);
                c.execute("DELETE FROM outbox WHERE id <= ?", params![last])?;
                drop(c);
                let (more, k) = Box::pin(self.push()).await?;
                Ok((pending.len() + more, k))
            }
            409 => {
                let cs: Vec<Conflict> = serde_json::from_value(v["conflicts"].clone()).unwrap_or_default();
                let cache = SqliteStorage::open(self.dir.join("graph.db"))?;
                for k in &cs {
                    if k.is_item {
                        keep_conflicting_item(&c, &k.id, k.item.as_ref(), "changed on the server first")?;
                        match &k.item {
                            Some(it) => write_item_row(&c, it)?,
                            None => { c.execute("DELETE FROM items WHERE id = ?", params![k.id])?; }
                        }
                        set_known(&c, &item_key(&k.id), k.current)?;
                        continue;
                    }
                    keep_conflicting(&c, &k.id, k.node.as_ref(), "changed on the server first")?;
                    match &k.node {
                        Some(n) => cache.put_node(n)?,
                        None => { if cache.get_node(&k.id)?.is_some() { cache.delete_node(&k.id)?; } }
                    }
                    set_known(&c, &k.id, k.current)?;
                }
                // The rest is still valid: send it now.
                let (pushed, more) = Box::pin(self.push()).await?;
                Ok((pushed, cs.len() + more))
            }
            _ => {
                // Refused for another reason (e.g. an edge to a node that is
                // gone): keep it as a conflict instead of blocking the queue.
                let reason = v["error"].as_str().unwrap_or("refused").to_string();
                for (id, op) in &pending {
                    let node = op.node().map(|(i, _)| i.to_string()).unwrap_or_else(|| op.target());
                    c.execute("INSERT INTO conflicts(node_id, local_op, remote, reason, at) VALUES(?, ?, NULL, ?, ?)",
                              params![node, serde_json::to_string(op)?, format!("{code}: {reason}"), now()])?;
                    c.execute("DELETE FROM outbox WHERE id = ?", params![id])?;
                }
                Ok((0, pending.len()))
            }
        }
    }
}


fn urlenc(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_land_in_cache_and_outbox() {
        let d = tempfile::tempdir().unwrap();
        let r = RemoteStorage::open(d.path()).unwrap();
        r.put_node(&Node::new("a", "A")).unwrap();
        r.put_node(&Node::new("b", "B")).unwrap();
        r.add_edge(&Edge::new("b", "a", "depends_on")).unwrap();
        r.execute_batch(&[BatchOp::SetTags("a".into(), vec!["x".into()])]).unwrap();
        assert_eq!(r.get_node("a").unwrap().unwrap().title, "A", "reads come from the cache");
        assert_eq!(r.pending().unwrap(), 4);
        let c = sync_db(d.path()).unwrap();
        let kinds: Vec<&str> = outbox(&c).unwrap().iter().map(|(_, o)| o.kind()).collect::<Vec<_>>()
            .into_iter().collect();
        assert_eq!(kinds, vec!["put_node", "put_node", "add_edge", "set_tags"]);
        // Project meta stays local.
        r.set_project_meta(&ProjectMeta { name: "p".into(), description: None }).unwrap();
        assert_eq!(r.pending().unwrap(), 4);
    }

    #[test]
    fn conflicting_ops_move_out_of_the_outbox() {
        let d = tempfile::tempdir().unwrap();
        let r = RemoteStorage::open(d.path()).unwrap();
        r.put_node(&Node::new("a", "A")).unwrap();
        r.put_node(&Node::new("b", "B")).unwrap();
        r.add_edge(&Edge::new("b", "a", "x")).unwrap();
        let c = sync_db(d.path()).unwrap();
        assert_eq!(keep_conflicting(&c, "a", None, "test").unwrap(), 2, "the node and its edge");
        assert_eq!(r.pending().unwrap(), 1);
        let k = r.conflicts().unwrap();
        assert_eq!(k.len(), 2);
        assert!(r.dismiss_conflict(k[0].id).unwrap());
        assert_eq!(r.conflicts().unwrap().len(), 1);
    }

    #[test]
    fn diff_save_into_a_shared_cache_queues_the_ops() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("graph.db");
        let before = crate::Graph::default();
        crate::storage::save_graph_to_sqlite(&before, &db).unwrap();
        let mut after = before.clone();
        after.nodes.push(Node::new("t1", "task"));
        // Not shared yet: nothing queued.
        crate::storage::save_graph_diff_to_sqlite(&crate::storage::GraphFingerprint::of(&before), &after, &db).unwrap();
        assert_eq!(pending_in(d.path()), 0);
        assert!(!is_shared_cache(d.path()), "pending_in must not create sync.db");
        // Shared: the same save also queues.
        sync_db(d.path()).unwrap();
        let mut after2 = after.clone();
        after2.nodes[0].title = "task v2".into();
        crate::storage::save_graph_diff_to_sqlite(&crate::storage::GraphFingerprint::of(&after), &after2, &db).unwrap();
        assert_eq!(pending_in(d.path()), 1);
    }

    #[test]
    fn code_layer_is_never_queued() {
        let d = tempfile::tempdir().unwrap();
        let r = RemoteStorage::open(d.path()).unwrap();
        let mut f = Node::new("func:src/a.rs:main", "main");
        f.node_type = Some("function".into());
        r.put_node(&f).unwrap();
        let mut file = Node::new("src/a.rs", "a.rs");
        file.node_type = Some("file".into());
        r.put_node(&file).unwrap();
        r.put_node(&Node::new("task-1", "do it")).unwrap();
        r.add_edge(&Edge::new("task-1", "func:src/a.rs:main", "implements")).unwrap();
        r.add_edge(&Edge::new("task-1", "src/a.rs", "touches")).unwrap();
        let mut x = Node::new("whatever", "extracted");
        x.source = Some("extract".into());
        x.node_type = Some("code".into());
        r.put_node(&x).unwrap();
        assert!(r.get_node("func:src/a.rs:main").unwrap().is_some(), "still in the local cache");
        let c = sync_db(d.path()).unwrap();
        r.add_edge(&Edge::new("func:src/a.rs:main", "src/a.rs", "defined_in")).unwrap();
        let queued: Vec<String> = outbox(&c).unwrap().into_iter().map(|(_, o)| o.target()).collect();
        assert_eq!(queued, vec!["task-1".to_string(), "task-1→func:src/a.rs:main:implements".to_string(), "task-1→src/a.rs:touches".to_string()],
                   "code nodes and code→code edges stay local; task→code edges are shared");
    }

    #[test]
    fn items_are_local_and_queued_not_in_the_graph() {
        let d = tempfile::tempdir().unwrap();
        let r = RemoteStorage::open(d.path()).unwrap();
        let it = Item { id: "doc:1".into(), kind: "doc".into(), title: "spec".into(), body: "text".into(), ..Default::default() };
        put_item(d.path(), &it).unwrap();
        assert_eq!(item_in(d.path(), "doc:1").unwrap().body, "text");
        assert_eq!(items_in(d.path(), "doc").len(), 1);
        assert_eq!(r.get_node_count().unwrap(), 0, "the graph is untouched");
        assert_eq!(pending_in(d.path()), 1);
        delete_item(d.path(), "doc:1").unwrap();
        assert!(item_in(d.path(), "doc:1").is_none());
        assert_eq!(pending_in(d.path()), 2);
    }

    #[test]
    fn url_encoding() {
        assert_eq!(urlenc("task-1"), "task-1");
        assert_eq!(urlenc("a/b c"), "a%2Fb%20c");
    }
}
