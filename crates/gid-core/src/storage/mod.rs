//! gid-core graph storage backends.
//!
//! ## Storage Invariants (do not violate)
//!
//! ### SQLite Foreign-Key Enforcement (ISS-033)
//!
//! gid relies on SQLite foreign-key enforcement for graph integrity:
//!
//! - `edges.from_node` and `edges.to_node` reference `nodes(id) ON DELETE CASCADE`
//! - `node_tags`, `node_metadata`, `knowledge` likewise cascade on node delete
//! - Inserting an edge that references a non-existent node is rejected at write-time
//!
//! SQLite's `PRAGMA foreign_keys` defaults to **OFF** and is **per-connection**
//! state — it does not persist across connection re-opens, schema, or backup.
//! Every code path that opens a `rusqlite::Connection` to a gid graph file
//! **must** issue `PRAGMA foreign_keys=ON` before any read/write that depends on
//! referential integrity. `SqliteStorage::open` does this and verifies the
//! setting took effect, returning an error if FK enforcement could not be enabled.
//!
//! Bypassing this — e.g., raw `sqlite3` shell access, or another tool opening
//! the file without setting the PRAGMA — risks silent orphan-edge accumulation
//! and dangling-edge inserts. If you add a new path that opens a gid graph
//! file directly, replicate the PRAGMA + verify pattern from
//! `SqliteStorage::open`.

pub mod error;
pub mod trait_def;
pub mod schema;
pub mod wire;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "sqlite")]
pub mod migration;

#[cfg(feature = "sqlite")]
pub mod gitint;

#[cfg(feature = "remote")]
pub mod remote;

#[cfg(test)]
#[cfg(feature = "sqlite")]
mod integration_tests;

// Re-export key types for convenience.
pub use error::{StorageError, StorageOp, StorageResult};
pub use trait_def::{BatchOp, GraphStorage, NodeFilter};
pub use schema::SCHEMA_SQL;

#[cfg(feature = "sqlite")]
pub use sqlite::{Direction, SqliteStorage};

#[cfg(feature = "sqlite")]
pub use migration::{migrate, MigrationConfig, MigrationReport, MigrationError, MigrationStatus, ValidationLevel};

// =============================================================================
// Backend Auto-Detection
// =============================================================================

/// Detected storage backend for a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageBackend {
    /// YAML file-based storage (graph.yml).
    Yaml,
    /// SQLite database storage (graph.db).
    Sqlite,
}

impl std::fmt::Display for StorageBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageBackend::Yaml => write!(f, "yaml"),
            StorageBackend::Sqlite => write!(f, "sqlite"),
        }
    }
}

/// Auto-detect storage backend for a `.gid/` directory.
///
/// Detection rules:
/// 1. If `graph.db` exists → SQLite
/// 2. If `graph.yml` exists → YAML
/// 3. Neither → default to SQLite (new project)
///
/// The user can override via `--backend yaml|sqlite` CLI flag.
pub fn detect_backend(gid_dir: &std::path::Path) -> StorageBackend {
    let db_path = gid_dir.join("graph.db");
    let yaml_path = gid_dir.join("graph.yml");

    if db_path.exists() {
        StorageBackend::Sqlite
    } else if yaml_path.exists() {
        StorageBackend::Yaml
    } else {
        // New project — default to SQLite
        StorageBackend::Sqlite
    }
}

// =============================================================================
// Shared projects (gid-server): `.gid/` → local cache of the shared graph
// =============================================================================

/// Where the redirect map lives: `$XDG_CONFIG_HOME/gid/shared.json` (else
/// `~/.config/gid/shared.json`) — outside every repo, so a project's `.gid/`
/// never carries machine paths or server addresses into git.
/// Format: `{"<absolute .gid dir>": "<absolute cache dir>"}`.
pub fn shared_map_path() -> Option<std::path::PathBuf> {
    crate::project_registry::default_registry_path().ok()
        .and_then(|p| p.parent().map(|d| d.join("shared.json")))
}

fn shared_key(gid_dir: &std::path::Path) -> String {
    gid_dir.canonicalize().unwrap_or_else(|_| gid_dir.to_path_buf()).to_string_lossy().into_owned()
}

fn read_shared_map(map: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    std::fs::read_to_string(map).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The shared cache a `.gid/` dir is redirected to (its graph.db must exist).
pub fn shared_redirect_in(map: &std::path::Path, gid_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let d = std::path::PathBuf::from(read_shared_map(map).get(&shared_key(gid_dir))?);
    d.join("graph.db").is_file().then_some(d)
}

pub fn shared_redirect(gid_dir: &std::path::Path) -> Option<std::path::PathBuf> {
    shared_redirect_in(&shared_map_path()?, gid_dir)
}

/// Record (Some) or remove (None) a redirect. Atomic write.
pub fn set_shared_redirect_in(map: &std::path::Path, gid_dir: &std::path::Path, cache: Option<&std::path::Path>) -> std::io::Result<()> {
    let mut m = read_shared_map(map);
    match cache {
        Some(c) => { m.insert(shared_key(gid_dir), c.to_string_lossy().into_owned()); }
        None => { m.remove(&shared_key(gid_dir)); }
    }
    if let Some(d) = map.parent() { std::fs::create_dir_all(d)?; }
    let tmp = map.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&m).unwrap_or_default())?;
    std::fs::rename(tmp, map)
}

pub fn set_shared_redirect(gid_dir: &std::path::Path, cache: Option<&std::path::Path>) -> std::io::Result<()> {
    let map = shared_map_path().ok_or_else(|| std::io::Error::other("no config dir"))?;
    set_shared_redirect_in(&map, gid_dir, cache)
}

/// The directory whose graph is actually used: the shared cache when the
/// project is shared, else `gid_dir`. Every load/save in this crate goes
/// through it, so the gid CLI, extract, and RustClaw follow the redirect.
pub fn effective_gid_dir(gid_dir: &std::path::Path) -> std::path::PathBuf {
    shared_redirect(gid_dir).unwrap_or_else(|| gid_dir.to_path_buf())
}

/// Resolve backend from explicit flag or auto-detection.
///
/// If `explicit` is Some, use it. Otherwise, auto-detect from `gid_dir`.
pub fn resolve_backend(
    explicit: Option<StorageBackend>,
    gid_dir: &std::path::Path,
) -> StorageBackend {
    explicit.unwrap_or_else(|| detect_backend(gid_dir))
}

impl std::str::FromStr for StorageBackend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "yaml" | "yml" => Ok(StorageBackend::Yaml),
            "sqlite" | "db" | "sql" => Ok(StorageBackend::Sqlite),
            _ => Err(format!("unknown backend '{}': expected 'yaml' or 'sqlite'", s)),
        }
    }
}

// =============================================================================
// Graph ↔ SQLite Bridge
// =============================================================================

/// Load a complete `Graph` from a SQLite database.
///
/// Reads all nodes (with tags, metadata, knowledge) and all edges,
/// plus project metadata, and assembles them into a `Graph` struct.
#[cfg(feature = "sqlite")]
pub fn load_graph_from_sqlite(db_path: &std::path::Path) -> Result<crate::Graph, StorageError> {
    // Reading must not write: no DDL/migration, works on read-only files.
    let storage = SqliteStorage::open_read_only(db_path)?;

    // Load project metadata
    let project = storage.get_project_meta()?;

    // Load all nodes
    let ids = storage.get_all_node_ids()?;
    let mut nodes = Vec::with_capacity(ids.len());
    for id in &ids {
        if let Some(node) = storage.get_node(id)? {
            nodes.push(node);
        }
    }

    // Load all edges (deduplicated via HashSet since get_edges returns both directions)
    let mut seen_edges = std::collections::HashSet::new();
    let mut edges = Vec::new();
    for id in &ids {
        for edge in storage.get_edges(id)? {
            let key = (edge.from.clone(), edge.to.clone(), edge.relation.clone());
            if seen_edges.insert(key) {
                edges.push(edge);
            }
        }
    }

    Ok(crate::Graph {
        project,
        nodes,
        edges,
    })
}

/// `config` key holding the code layer's [`crate::CallGraphProvenance`] as JSON.
pub const CALL_GRAPH_PROVENANCE_KEY: &str = "call_graph_provenance";

/// Record how the code layer's call edges in `db_path` were resolved
/// (ISS-095). Written by `gid extract` after it saves the code layer.
#[cfg(feature = "sqlite")]
pub fn save_call_graph_provenance(
    db_path: &std::path::Path,
    provenance: &crate::CallGraphProvenance,
) -> Result<(), StorageError> {
    let storage = SqliteStorage::open(db_path)?;
    let json = serde_json::to_string(provenance).map_err(|e| StorageError::InvalidData {
        op: StorageOp::Write,
        detail: format!("serialize call-graph provenance: {e}"),
        source: None,
    })?;
    storage.set_config_value(CALL_GRAPH_PROVENANCE_KEY, Some(&json))
}

/// `config` keys that describe the stored graph itself and therefore travel
/// with it in history snapshots. Without them a restored LSP-refined graph
/// would come back as "unknown precision" (or, worse, keep the provenance of
/// whatever graph it replaced).
pub const SNAPSHOT_CONFIG_KEYS: &[&str] = &[CALL_GRAPH_PROVENANCE_KEY];

/// Read the [`SNAPSHOT_CONFIG_KEYS`] present in `db_path` (read-only).
#[cfg(feature = "sqlite")]
pub fn load_snapshot_config(
    db_path: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, String>, StorageError> {
    let storage = SqliteStorage::open_read_only(db_path)?;
    let mut out = std::collections::BTreeMap::new();
    for key in SNAPSHOT_CONFIG_KEYS {
        if let Some(v) = storage.get_config_value(key)? {
            out.insert((*key).to_string(), v);
        }
    }
    Ok(out)
}

/// Make the [`SNAPSHOT_CONFIG_KEYS`] in `db_path` exactly `config`: keys
/// absent from `config` are deleted (a snapshot that recorded no provenance
/// restores to "unknown", not to the replaced graph's provenance).
#[cfg(feature = "sqlite")]
pub fn restore_snapshot_config(
    db_path: &std::path::Path,
    config: &std::collections::BTreeMap<String, String>,
) -> Result<(), StorageError> {
    let storage = SqliteStorage::open(db_path)?;
    for key in SNAPSHOT_CONFIG_KEYS {
        storage.set_config_value(key, config.get(*key).map(String::as_str))?;
    }
    Ok(())
}

/// How the stored code layer's call edges were resolved. A graph with no
/// record (written before ISS-095, or by a path that does not record it)
/// comes back unknown, which readers treat as unrefined.
#[cfg(feature = "sqlite")]
pub fn load_call_graph_provenance(db_path: &std::path::Path) -> crate::CallGraphProvenance {
    SqliteStorage::open_read_only(db_path)
        .ok()
        .and_then(|s| s.get_config_value(CALL_GRAPH_PROVENANCE_KEY).ok().flatten())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

/// Save a complete `Graph` to a SQLite database.
///
/// Opens (or creates) the database, clears existing data, then inserts
/// all nodes and edges from the Graph. Uses batch operations for atomicity.
///
/// Note: `put_node_on()` already syncs tags, metadata, and knowledge,
/// so we only need `PutNode` + `AddEdge` operations.
#[cfg(feature = "sqlite")]
pub fn save_graph_to_sqlite(graph: &crate::Graph, db_path: &std::path::Path) -> Result<(), StorageError> {
    // A shared project's cache: write only the difference to what is on
    // disk, through the diff save — that is what queues it for the server.
    // (Same replace-everything semantics as below; a caller holding a graph
    // loaded before someone else's pull would delete those nodes, as it
    // would locally. GraphManager and extract use the fingerprinted diff.)
    #[cfg(feature = "remote")]
    if db_path.parent().is_some_and(remote::is_shared_cache) {
        let on_disk = load_graph_from_sqlite(db_path)?;
        save_graph_diff_to_sqlite(&GraphFingerprint::of(&on_disk), graph, db_path)?;
        return Ok(());
    }
    let storage = SqliteStorage::open(db_path)?;

    // Build batch operations: delete all existing, then insert all new
    let mut ops = Vec::new();

    // Delete existing nodes (cascades to edges, tags, metadata, knowledge)
    let existing_ids = storage.get_all_node_ids()?;
    for id in existing_ids {
        ops.push(BatchOp::DeleteNode(id));
    }

    // Insert all nodes (put_node_on handles tags, metadata, knowledge internally)
    for node in &graph.nodes {
        ops.push(BatchOp::PutNode(node.clone()));
    }

    // Insert all edges
    for edge in &graph.edges {
        ops.push(BatchOp::AddEdge(edge.clone()));
    }

    // Use migration batch (FK-disabled) to handle edge ordering
    storage.execute_migration_batch(&ops)?;

    // Set project metadata
    if let Some(ref meta) = graph.project {
        storage.set_project_meta(meta)?;
    }

    Ok(())
}

/// What a graph looked like when it was last loaded or saved, as hashes —
/// enough to compute the next incremental save without holding a second copy
/// of every node (code graphs carry source bodies).
#[derive(Debug, Clone, Default)]
pub struct GraphFingerprint {
    nodes: std::collections::HashMap<String, u64>,
    edges: std::collections::HashMap<(String, String, String), u64>,
    project: u64,
}

/// Order-independent hash of a JSON value (object keys sorted), so a
/// `HashMap` field that iterates differently is not a change.
fn canon_hash(v: &serde_json::Value) -> u64 {
    use std::hash::{Hash, Hasher};
    fn feed(v: &serde_json::Value, h: &mut std::collections::hash_map::DefaultHasher) {
        match v {
            serde_json::Value::Object(m) => {
                let mut ks: Vec<&String> = m.keys().collect();
                ks.sort();
                7u8.hash(h);
                for k in ks { k.hash(h); feed(&m[k], h); }
            }
            serde_json::Value::Array(a) => { 8u8.hash(h); a.len().hash(h); for x in a { feed(x, h); } }
            other => { 9u8.hash(h); other.to_string().hash(h); }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    feed(v, &mut h);
    h.finish()
}

fn hash_of<T: serde::Serialize>(x: &T) -> u64 {
    canon_hash(&serde_json::to_value(x).unwrap_or(serde_json::Value::Null))
}

impl GraphFingerprint {
    pub fn of(g: &crate::Graph) -> Self {
        let mut edges = std::collections::HashMap::new();
        for e in &g.edges {
            edges.entry((e.from.clone(), e.to.clone(), e.relation.clone())).or_insert_with(|| hash_of(e));
        }
        Self {
            nodes: g.nodes.iter().map(|n| (n.id.clone(), hash_of(n))).collect(),
            edges,
            project: hash_of(&g.project),
        }
    }
    pub fn project_changed(&self, g: &crate::Graph) -> bool { self.project != hash_of(&g.project) }

    /// Batch operations that turn the fingerprinted graph into `after`.
    ///
    /// Edges are keyed by `(from, to, relation)`; duplicates collapse to the
    /// first occurrence, and an edge whose weight/confidence/metadata changed
    /// becomes `RemoveEdge` + `AddEdge`. A vanished node yields only
    /// `DeleteNode` — every backend's `DeleteNode` removes the node's incident
    /// edges itself (ISS-037). Order: deletes, node puts, edge removes, edge
    /// adds.
    pub fn diff(&self, after: &crate::Graph) -> Vec<BatchOp> {
        use std::collections::{HashMap, HashSet};
        let a_ids: HashSet<&str> = after.nodes.iter().map(|n| n.id.as_str()).collect();
        let mut a_edges: HashMap<(String, String, String), &crate::Edge> = HashMap::new();
        for e in &after.edges { a_edges.entry((e.from.clone(), e.to.clone(), e.relation.clone())).or_insert(e); }
        let deleted: HashSet<&str> = self.nodes.keys().map(|s| s.as_str()).filter(|id| !a_ids.contains(id)).collect();
        let gone = |k: &(String, String, String)| deleted.contains(k.0.as_str()) || deleted.contains(k.1.as_str());

        let mut ops = Vec::new();
        let mut dels: Vec<&&str> = deleted.iter().collect();
        dels.sort();
        for id in dels { ops.push(BatchOp::DeleteNode(id.to_string())); }
        for n in &after.nodes {
            if self.nodes.get(&n.id) != Some(&hash_of(n)) { ops.push(BatchOp::PutNode(n.clone())); }
        }
        for (k, h) in &self.edges {
            match a_edges.get(k) {
                None if gone(k) => {}
                Some(e) if hash_of(*e) == *h => {}
                _ => ops.push(BatchOp::RemoveEdge { from: k.0.clone(), to: k.1.clone(), relation: k.2.clone() }),
            }
        }
        for (k, e) in &a_edges {
            let same = !gone(k) && self.edges.get(k) == Some(&hash_of(*e));
            if !same { ops.push(BatchOp::AddEdge((*e).clone())); }
        }
        ops
    }
}

/// Batch operations that turn `before` into `after`. See [`GraphFingerprint::diff`].
pub fn graph_diff(before: &crate::Graph, after: &crate::Graph) -> Vec<BatchOp> {
    GraphFingerprint::of(before).diff(after)
}

/// Write only what changed since `before` (what this caller last loaded or
/// saved). Unlike [`save_graph_to_sqlite`], rows other processes wrote since
/// then are left alone. Returns the number of operations applied.
#[cfg(feature = "sqlite")]
pub fn save_graph_diff_to_sqlite(before: &GraphFingerprint, after: &crate::Graph, db_path: &std::path::Path) -> Result<usize, StorageError> {
    let storage = SqliteStorage::open(db_path)?;
    let ops = before.diff(after);
    if !ops.is_empty() {
        // Same FK handling as the full save: graphs may hold edges whose
        // endpoint is not a node.
        // A shared project's cache (sync.db beside graph.db): the same ops
        // go to the outbox — first, so a crash between the two writes
        // cannot drop an edit (remote.rs) — and every tool that saves
        // through here (agent, Workbench, gid CLI) shares its edits.
        #[cfg(feature = "remote")]
        if let Some(dir) = db_path.parent().filter(|d| remote::is_shared_cache(d)) {
            remote::queue(dir, &ops)?;
        }
        storage.execute_migration_batch(&ops)?;
    }
    if before.project_changed(after) {
        if let Some(ref m) = after.project { storage.set_project_meta(m)?; }
    }
    Ok(ops.len())
}

// =============================================================================
// Auto-Loading/Saving (Backend-Agnostic)
// =============================================================================

/// Load a `Graph` from the appropriate backend, auto-detected from the `.gid/` directory.
///
/// - If `graph.db` exists → load from SQLite
/// - If `graph.yml` exists → load from YAML
/// - Neither → empty Graph (YAML default)
///
/// The `gid_dir` should point to the `.gid/` directory.
/// `explicit_backend` allows CLI override via `--backend`.
pub fn load_graph_auto(
    gid_dir: &std::path::Path,
    explicit_backend: Option<StorageBackend>,
) -> Result<crate::Graph, Box<dyn std::error::Error + Send + Sync>> {
    let redirected = shared_redirect(gid_dir);
    let gid_dir = redirected.as_deref().unwrap_or(gid_dir);
    let explicit_backend = if redirected.is_some() { Some(StorageBackend::Sqlite) } else { explicit_backend };
    let backend = resolve_backend(explicit_backend, gid_dir);
    match backend {
        StorageBackend::Yaml => {
            let yaml_path = gid_dir.join("graph.yml");
            if yaml_path.exists() {
                crate::load_graph(&yaml_path).map_err(|e| e.into())
            } else {
                Ok(crate::Graph::default())
            }
        }
        #[cfg(feature = "sqlite")]
        StorageBackend::Sqlite => {
            let db_path = gid_dir.join("graph.db");
            if db_path.exists() {
                load_graph_from_sqlite(&db_path).map_err(|e| e.into())
            } else {
                Ok(crate::Graph::default())
            }
        }
        #[cfg(not(feature = "sqlite"))]
        StorageBackend::Sqlite => {
            // Without the sqlite feature compiled in we can't read a real db,
            // but an empty dir (no graph.db) is unambiguously an empty graph —
            // returning that is correct regardless of which backend is "preferred".
            let db_path = gid_dir.join("graph.db");
            if db_path.exists() {
                Err("SQLite backend not available (compile with --features sqlite)".into())
            } else {
                Ok(crate::Graph::default())
            }
        }
    }
}

/// Save a `Graph` to the appropriate backend, auto-detected from the `.gid/` directory.
///
/// The `gid_dir` should point to the `.gid/` directory.
/// `explicit_backend` allows CLI override via `--backend`.
pub fn save_graph_auto(
    graph: &crate::Graph,
    gid_dir: &std::path::Path,
    explicit_backend: Option<StorageBackend>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let redirected = shared_redirect(gid_dir);
    let gid_dir = redirected.as_deref().unwrap_or(gid_dir);
    let explicit_backend = if redirected.is_some() { Some(StorageBackend::Sqlite) } else { explicit_backend };
    let backend = resolve_backend(explicit_backend, gid_dir);
    match backend {
        StorageBackend::Yaml => {
            let yaml_path = gid_dir.join("graph.yml");
            crate::save_graph(graph, &yaml_path).map_err(|e| e.into())
        }
        #[cfg(feature = "sqlite")]
        StorageBackend::Sqlite => {
            let db_path = gid_dir.join("graph.db");
            save_graph_to_sqlite(graph, &db_path).map_err(|e| e.into())
        }
        #[cfg(not(feature = "sqlite"))]
        StorageBackend::Sqlite => {
            Err("SQLite backend not available (compile with --features sqlite)".into())
        }
    }
}

#[cfg(test)]
#[cfg(feature = "sqlite")]
mod diff_tests {
    use super::*;
    use crate::{Edge, Graph, Node, NodeStatus};

    fn g(nodes: &[(&str, &str)], edges: &[(&str, &str)]) -> Graph {
        let mut g = Graph::default();
        for (id, t) in nodes { g.add_node(Node::new(id, t)); }
        for (f, t) in edges { g.edges.push(Edge::new(f, t, "depends_on")); }
        g
    }
    fn kinds(ops: &[BatchOp]) -> Vec<&'static str> {
        let mut v: Vec<_> = ops.iter().map(|o| match o {
            BatchOp::PutNode(_) => "put", BatchOp::DeleteNode(_) => "del",
            BatchOp::AddEdge(_) => "add", BatchOp::RemoveEdge { .. } => "rm", _ => "other" }).collect();
        v.sort(); v
    }

    #[test]
    fn unchanged_graph_is_no_ops() {
        let a = g(&[("a", "A"), ("b", "B")], &[("a", "b")]);
        assert!(graph_diff(&a, &a.clone()).is_empty());
    }
    #[test]
    fn one_changed_node_is_one_put() {
        let a = g(&[("a", "A"), ("b", "B")], &[("a", "b")]);
        let mut b = a.clone();
        b.nodes[0].status = NodeStatus::Done;
        b.nodes[0].metadata.insert("k".into(), serde_json::json!(1));
        let ops = graph_diff(&a, &b);
        assert_eq!(kinds(&ops), ["put"]);
        assert!(matches!(&ops[0], BatchOp::PutNode(n) if n.id == "a"));
    }
    #[test]
    fn added_edge_and_node() {
        let a = g(&[("a", "A")], &[]);
        let b = g(&[("a", "A"), ("c", "C")], &[("c", "a")]);
        assert_eq!(kinds(&graph_diff(&a, &b)), ["add", "put"]);
    }
    #[test]
    fn deleted_node_takes_its_edges_without_rm_ops() {
        let a = g(&[("a", "A"), ("b", "B"), ("c", "C")], &[("a", "b"), ("b", "c"), ("a", "c")]);
        let b = g(&[("a", "A"), ("c", "C")], &[("a", "c")]);
        assert_eq!(kinds(&graph_diff(&a, &b)), ["del"]);
    }
    #[test]
    fn removed_edge_only() {
        let a = g(&[("a", "A"), ("b", "B")], &[("a", "b")]);
        let b = g(&[("a", "A"), ("b", "B")], &[]);
        assert_eq!(kinds(&graph_diff(&a, &b)), ["rm"]);
    }
    #[test]
    fn changed_edge_weight_is_rm_plus_add() {
        let a = g(&[("a", "A"), ("b", "B")], &[("a", "b")]);
        let mut b = a.clone();
        b.edges[0].weight = Some(0.5);
        assert_eq!(kinds(&graph_diff(&a, &b)), ["add", "rm"]);
    }
    #[test]
    fn metadata_key_order_is_not_a_change() {
        let mut a = g(&[("a", "A")], &[]);
        for k in ["x", "y", "z", "w", "v"] { a.nodes[0].metadata.insert(k.into(), serde_json::json!(k)); }
        let mut b = g(&[("a", "A")], &[]);
        for k in ["v", "w", "z", "y", "x"] { b.nodes[0].metadata.insert(k.into(), serde_json::json!(k)); }
        assert!(graph_diff(&a, &b).is_empty());
    }

    /// The point of incremental saves: a row another process wrote since our
    /// snapshot survives our save; the full save would have erased it.
    #[test]
    fn diff_save_keeps_concurrent_writers_rows() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("graph.db");
        let base = g(&[("a", "A"), ("b", "B")], &[("a", "b")]);
        save_graph_to_sqlite(&base, &db).unwrap();
        // Another process adds a node + edge.
        let mut other = load_graph_from_sqlite(&db).unwrap();
        other.add_node(Node::new("x", "from CLI"));
        other.edges.push(Edge::new("x", "a", "depends_on"));
        save_graph_diff_to_sqlite(&GraphFingerprint::of(&base), &other, &db).unwrap();
        // We, still holding `base`, complete task a.
        let mut mine = base.clone();
        mine.nodes[0].status = NodeStatus::Done;
        assert_eq!(save_graph_diff_to_sqlite(&GraphFingerprint::of(&base), &mine, &db).unwrap(), 1);
        let disk = load_graph_from_sqlite(&db).unwrap();
        assert!(disk.get_node("x").is_some(), "other writer's node lost");
        assert_eq!(disk.get_node("a").unwrap().status, NodeStatus::Done);
        assert_eq!(disk.edges.len(), 2, "edges: {:?}", disk.edges);
    }
}

#[cfg(test)]
mod shared_redirect_tests {
    use super::*;

    #[test]
    fn redirect_map_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let map = d.path().join("cfg/gid/shared.json");
        let gid = d.path().join("proj/.gid");
        let cache = d.path().join("cache");
        std::fs::create_dir_all(&gid).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        assert!(shared_redirect_in(&map, &gid).is_none());
        set_shared_redirect_in(&map, &gid, Some(&cache)).unwrap();
        assert!(shared_redirect_in(&map, &gid).is_none(), "no graph.db in the cache yet → not followed");
        std::fs::write(cache.join("graph.db"), b"").unwrap();
        assert_eq!(shared_redirect_in(&map, &gid), Some(cache.clone()));
        // Same dir through a different spelling.
        assert_eq!(shared_redirect_in(&map, &d.path().join("proj/./.gid")), Some(cache));
        set_shared_redirect_in(&map, &gid, None).unwrap();
        assert!(shared_redirect_in(&map, &gid).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use std::fs;

    #[test]
    fn test_detect_yaml_when_graph_yml_exists() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("graph.yml"), "nodes: []\nedges: []\n").unwrap();
        assert_eq!(detect_backend(tmp.path()), StorageBackend::Yaml);
    }

    #[test]
    fn test_detect_sqlite_when_graph_db_exists() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("graph.db"), "").unwrap(); // empty file simulates DB
        assert_eq!(detect_backend(tmp.path()), StorageBackend::Sqlite);
    }

    #[test]
    fn test_detect_sqlite_takes_priority_over_yaml() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("graph.yml"), "nodes: []\n").unwrap();
        fs::write(tmp.path().join("graph.db"), "").unwrap();
        // Both exist — SQLite takes priority (migrated project)
        assert_eq!(detect_backend(tmp.path()), StorageBackend::Sqlite);
    }

    #[test]
    fn test_detect_defaults_to_sqlite_empty_dir() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(detect_backend(tmp.path()), StorageBackend::Sqlite);
    }

    #[test]
    fn test_resolve_explicit_overrides_detection() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("graph.db"), "").unwrap();
        // DB exists → would auto-detect SQLite, but explicit says YAML
        assert_eq!(
            resolve_backend(Some(StorageBackend::Yaml), tmp.path()),
            StorageBackend::Yaml
        );
    }

    #[test]
    fn test_resolve_none_delegates_to_detection() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("graph.yml"), "").unwrap();
        assert_eq!(
            resolve_backend(None, tmp.path()),
            StorageBackend::Yaml
        );
    }

    #[test]
    fn test_backend_display() {
        assert_eq!(StorageBackend::Yaml.to_string(), "yaml");
        assert_eq!(StorageBackend::Sqlite.to_string(), "sqlite");
    }

    #[test]
    fn test_backend_equality() {
        assert_eq!(StorageBackend::Yaml, StorageBackend::Yaml);
        assert_eq!(StorageBackend::Sqlite, StorageBackend::Sqlite);
        assert_ne!(StorageBackend::Yaml, StorageBackend::Sqlite);
    }

    #[test]
    fn test_backend_from_str() {
        assert_eq!("yaml".parse::<StorageBackend>().unwrap(), StorageBackend::Yaml);
        assert_eq!("yml".parse::<StorageBackend>().unwrap(), StorageBackend::Yaml);
        assert_eq!("sqlite".parse::<StorageBackend>().unwrap(), StorageBackend::Sqlite);
        assert_eq!("db".parse::<StorageBackend>().unwrap(), StorageBackend::Sqlite);
        assert_eq!("sql".parse::<StorageBackend>().unwrap(), StorageBackend::Sqlite);
        assert!("unknown".parse::<StorageBackend>().is_err());
    }

    #[test]
    fn test_backend_from_str_case_insensitive() {
        assert_eq!("YAML".parse::<StorageBackend>().unwrap(), StorageBackend::Yaml);
        assert_eq!("SQLite".parse::<StorageBackend>().unwrap(), StorageBackend::Sqlite);
        assert_eq!("DB".parse::<StorageBackend>().unwrap(), StorageBackend::Sqlite);
    }

    // ── load_graph_auto tests ──────────────────────────────

    #[test]
    fn test_load_graph_auto_yaml() {
        let tmp = TempDir::new().unwrap();
        let yaml = "project:\n  name: test\nnodes:\n  - id: n1\n    title: Node 1\nedges: []\n";
        fs::write(tmp.path().join("graph.yml"), yaml).unwrap();

        let graph = load_graph_auto(tmp.path(), None).unwrap();
        assert_eq!(graph.project.as_ref().unwrap().name, "test");
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].id, "n1");
    }

    #[test]
    fn test_load_graph_auto_empty_dir_returns_default() {
        let tmp = TempDir::new().unwrap();
        let graph = load_graph_auto(tmp.path(), None).unwrap();
        assert!(graph.nodes.is_empty());
        assert!(graph.edges.is_empty());
    }

    #[test]
    fn test_load_graph_auto_explicit_yaml_override() {
        let tmp = TempDir::new().unwrap();
        let yaml = "nodes:\n  - id: y1\n    title: YAML node\nedges: []\n";
        fs::write(tmp.path().join("graph.yml"), yaml).unwrap();
        // Create a graph.db too — but explicit YAML should win
        // (We don't create a real DB here since explicit override skips detection)

        let graph = load_graph_auto(tmp.path(), Some(StorageBackend::Yaml)).unwrap();
        assert_eq!(graph.nodes.len(), 1);
        assert_eq!(graph.nodes[0].id, "y1");
    }

    // ── save_graph_auto tests ──────────────────────────────

    #[test]
    fn test_save_graph_auto_yaml() {
        let tmp = TempDir::new().unwrap();
        let graph = crate::Graph {
            project: Some(crate::graph::ProjectMeta {
                name: "test-save".into(),
                description: None,
            }),
            nodes: vec![crate::graph::Node::new("s1", "Saved 1")],
            edges: vec![],
        };

        save_graph_auto(&graph, tmp.path(), Some(StorageBackend::Yaml)).unwrap();
        assert!(tmp.path().join("graph.yml").exists());

        // Verify roundtrip
        let loaded = load_graph_auto(tmp.path(), Some(StorageBackend::Yaml)).unwrap();
        assert_eq!(loaded.nodes.len(), 1);
        assert_eq!(loaded.nodes[0].id, "s1");
        assert_eq!(loaded.project.unwrap().name, "test-save");
    }

    // ── SQLite bridge tests (require sqlite feature) ───────

    #[cfg(feature = "sqlite")]
    mod sqlite_bridge {
        use super::*;
        use crate::graph::{Node, Edge, NodeStatus, ProjectMeta};
        use crate::task_graph_knowledge::KnowledgeNode;
        use std::collections::HashMap;

        #[test]
        fn test_save_and_load_roundtrip() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let graph = crate::Graph {
                project: Some(ProjectMeta {
                    name: "roundtrip-test".into(),
                    description: Some("Testing roundtrip".into()),
                }),
                nodes: vec![
                    Node::new("a", "Alpha"),
                    Node::new("b", "Beta"),
                ],
                edges: vec![
                    Edge::new("a", "b", "depends_on"),
                ],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            assert_eq!(loaded.project.as_ref().unwrap().name, "roundtrip-test");
            assert_eq!(loaded.project.as_ref().unwrap().description.as_deref(), Some("Testing roundtrip"));
            assert_eq!(loaded.nodes.len(), 2);
            assert_eq!(loaded.edges.len(), 1);
            assert_eq!(loaded.edges[0].from, "a");
            assert_eq!(loaded.edges[0].to, "b");
            assert_eq!(loaded.edges[0].relation, "depends_on");
        }

        #[test]
        fn test_roundtrip_with_tags_and_metadata() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let mut node = Node::new("tagged", "Tagged Node");
            node.tags = vec!["urgent".into(), "backend".into()];
            node.metadata.insert("priority".into(), serde_json::json!("high"));
            node.metadata.insert("count".into(), serde_json::json!(42));

            let graph = crate::Graph {
                project: None,
                nodes: vec![node],
                edges: vec![],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            let n = &loaded.nodes[0];
            assert_eq!(n.tags.len(), 2);
            assert!(n.tags.contains(&"urgent".into()));
            assert!(n.tags.contains(&"backend".into()));
            assert_eq!(n.metadata.get("priority"), Some(&serde_json::json!("high")));
            assert_eq!(n.metadata.get("count"), Some(&serde_json::json!(42)));
        }

        #[test]
        fn test_roundtrip_with_knowledge() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let mut node = Node::new("knowledgeable", "Smart Node");
            node.knowledge = KnowledgeNode {
                findings: HashMap::from([
                    ("FINDING-1".into(), "Bug found in parser".into()),
                ]),
                file_cache: HashMap::from([
                    ("src/main.rs".into(), "fn main() {}".into()),
                ]),
                tool_history: vec![],
            };

            let graph = crate::Graph {
                project: None,
                nodes: vec![node],
                edges: vec![],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            let n = &loaded.nodes[0];
            assert_eq!(n.knowledge.findings.get("FINDING-1").unwrap(), "Bug found in parser");
            assert_eq!(n.knowledge.file_cache.get("src/main.rs").unwrap(), "fn main() {}");
        }

        #[test]
        fn test_roundtrip_node_statuses() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let mut todo = Node::new("t1", "Todo");
            todo.status = NodeStatus::Todo;
            let mut done = Node::new("t2", "Done");
            done.status = NodeStatus::Done;
            let mut ip = Node::new("t3", "InProgress");
            ip.status = NodeStatus::InProgress;

            let graph = crate::Graph {
                project: None,
                nodes: vec![todo, done, ip],
                edges: vec![],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            let find = |id: &str| loaded.nodes.iter().find(|n| n.id == id).unwrap();
            assert_eq!(find("t1").status, NodeStatus::Todo);
            assert_eq!(find("t2").status, NodeStatus::Done);
            assert_eq!(find("t3").status, NodeStatus::InProgress);
        }

        #[test]
        fn test_roundtrip_edge_metadata() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let mut edge = Edge::new("a", "b", "calls");
            edge.weight = Some(0.8);
            edge.confidence = Some(0.95);

            let graph = crate::Graph {
                project: None,
                nodes: vec![Node::new("a", "A"), Node::new("b", "B")],
                edges: vec![edge],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            assert_eq!(loaded.edges.len(), 1);
            assert!((loaded.edges[0].weight.unwrap() - 0.8).abs() < 0.001);
            assert!((loaded.edges[0].confidence.unwrap() - 0.95).abs() < 0.001);
        }

        #[test]
        fn test_roundtrip_empty_graph() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let graph = crate::Graph::default();
            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            assert!(loaded.nodes.is_empty());
            assert!(loaded.edges.is_empty());
        }

        #[test]
        fn test_save_overwrites_existing_data() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            // First save
            let graph1 = crate::Graph {
                project: Some(ProjectMeta { name: "v1".into(), description: None }),
                nodes: vec![Node::new("old", "Old Node")],
                edges: vec![],
            };
            save_graph_to_sqlite(&graph1, &db_path).unwrap();

            // Second save — should replace
            let graph2 = crate::Graph {
                project: Some(ProjectMeta { name: "v2".into(), description: None }),
                nodes: vec![Node::new("new", "New Node")],
                edges: vec![],
            };
            save_graph_to_sqlite(&graph2, &db_path).unwrap();

            let loaded = load_graph_from_sqlite(&db_path).unwrap();
            assert_eq!(loaded.project.unwrap().name, "v2");
            assert_eq!(loaded.nodes.len(), 1);
            assert_eq!(loaded.nodes[0].id, "new");
        }

        #[test]
        fn test_load_graph_auto_detects_sqlite() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let graph = crate::Graph {
                project: Some(ProjectMeta { name: "auto-sqlite".into(), description: None }),
                nodes: vec![Node::new("x", "X")],
                edges: vec![],
            };
            save_graph_to_sqlite(&graph, &db_path).unwrap();

            // Auto-detect should find graph.db and use SQLite
            let loaded = load_graph_auto(tmp.path(), None).unwrap();
            assert_eq!(loaded.project.unwrap().name, "auto-sqlite");
            assert_eq!(loaded.nodes.len(), 1);
        }

        #[test]
        fn test_save_graph_auto_sqlite() {
            let tmp = TempDir::new().unwrap();

            let graph = crate::Graph {
                project: Some(ProjectMeta { name: "auto-save".into(), description: None }),
                nodes: vec![Node::new("as1", "Auto Saved")],
                edges: vec![],
            };

            save_graph_auto(&graph, tmp.path(), Some(StorageBackend::Sqlite)).unwrap();
            assert!(tmp.path().join("graph.db").exists());

            let loaded = load_graph_auto(tmp.path(), None).unwrap();
            assert_eq!(loaded.project.unwrap().name, "auto-save");
            assert_eq!(loaded.nodes[0].id, "as1");
        }

        #[test]
        fn test_roundtrip_many_nodes_and_edges() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let nodes: Vec<Node> = (0..50).map(|i| {
                let mut n = Node::new(&format!("n{}", i), &format!("Node {}", i));
                n.tags = vec![format!("group-{}", i % 5)];
                n
            }).collect();
            let edges: Vec<Edge> = (0..49).map(|i| {
                Edge::new(&format!("n{}", i), &format!("n{}", i + 1), "depends_on")
            }).collect();

            let graph = crate::Graph {
                project: Some(ProjectMeta { name: "big".into(), description: None }),
                nodes,
                edges,
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            assert_eq!(loaded.nodes.len(), 50);
            assert_eq!(loaded.edges.len(), 49);
            // Verify tags survived
            let n0 = loaded.nodes.iter().find(|n| n.id == "n0").unwrap();
            assert!(n0.tags.contains(&"group-0".into()));
        }

        #[test]
        fn test_roundtrip_code_node_fields() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            let mut node = Node::new("fn:main", "main");
            node.node_type = Some("function".into());
            node.file_path = Some("src/main.rs".into());
            node.lang = Some("rust".into());
            node.start_line = Some(1);
            node.end_line = Some(10);
            node.signature = Some("fn main() -> Result<()>".into());
            node.visibility = Some("pub".into());
            node.doc_comment = Some("Entry point".into());
            node.source = Some("code_extract".into());
            node.body_hash = Some("abc123".into());

            let graph = crate::Graph {
                project: None,
                nodes: vec![node],
                edges: vec![],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            let n = &loaded.nodes[0];
            assert_eq!(n.node_type.as_deref(), Some("function"));
            assert_eq!(n.file_path.as_deref(), Some("src/main.rs"));
            assert_eq!(n.lang.as_deref(), Some("rust"));
            assert_eq!(n.start_line, Some(1));
            assert_eq!(n.end_line, Some(10));
            assert_eq!(n.signature.as_deref(), Some("fn main() -> Result<()>"));
            assert_eq!(n.visibility.as_deref(), Some("pub"));
            assert_eq!(n.doc_comment.as_deref(), Some("Entry point"));
            assert_eq!(n.source.as_deref(), Some("code_extract"));
        }

        #[test]
        fn test_edge_deduplication_in_load() {
            let tmp = TempDir::new().unwrap();
            let db_path = tmp.path().join("graph.db");

            // Create graph with bidirectional edges that share nodes
            let graph = crate::Graph {
                project: None,
                nodes: vec![
                    Node::new("a", "A"),
                    Node::new("b", "B"),
                    Node::new("c", "C"),
                ],
                edges: vec![
                    Edge::new("a", "b", "calls"),
                    Edge::new("b", "c", "calls"),
                    Edge::new("a", "c", "depends_on"),
                ],
            };

            save_graph_to_sqlite(&graph, &db_path).unwrap();
            let loaded = load_graph_from_sqlite(&db_path).unwrap();

            // Should have exactly 3 edges, not duplicated
            assert_eq!(loaded.edges.len(), 3);
        }

        #[test]
        fn test_explicit_sqlite_when_both_exist() {
            let tmp = TempDir::new().unwrap();

            // Create YAML with different data
            let yaml = "nodes:\n  - id: yaml-node\n    title: From YAML\nedges: []\n";
            fs::write(tmp.path().join("graph.yml"), yaml).unwrap();

            // Create SQLite with different data
            let graph = crate::Graph {
                project: None,
                nodes: vec![Node::new("sqlite-node", "From SQLite")],
                edges: vec![],
            };
            save_graph_to_sqlite(&graph, &tmp.path().join("graph.db")).unwrap();

            // Explicit YAML → should get YAML data
            let loaded_yaml = load_graph_auto(tmp.path(), Some(StorageBackend::Yaml)).unwrap();
            assert_eq!(loaded_yaml.nodes[0].id, "yaml-node");

            // Explicit SQLite → should get SQLite data
            let loaded_sqlite = load_graph_auto(tmp.path(), Some(StorageBackend::Sqlite)).unwrap();
            assert_eq!(loaded_sqlite.nodes[0].id, "sqlite-node");

            // Auto → should prefer SQLite (migrated project)
            let loaded_auto = load_graph_auto(tmp.path(), None).unwrap();
            assert_eq!(loaded_auto.nodes[0].id, "sqlite-node");
        }
    }
}
