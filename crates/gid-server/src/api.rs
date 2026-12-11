//! HTTP API. Every `/g/{ns}/…` request needs `Authorization: Bearer <token>`
//! of a member of that namespace — no exceptions (the server is on the
//! public internet behind TLS, DESIGN-plan §7.2 v4).
//!
//!   GET  /healthz                         no auth
//!   GET  /g/{ns}/meta                     {head, nodes, edges, me, role}
//!   GET  /g/{ns}/nodes/{id}               {node, version} | 404
//!   GET  /g/{ns}/nodes?type&status&tag&owner&file_path&limit&offset
//!   GET  /g/{ns}/search?q=
//!   GET  /g/{ns}/edges/{id}               edges touching the node
//!   GET  /g/{ns}/snapshot                 every node (+version) and edge, and head
//!   POST /g/{ns}/batch {ops:[…]}          writer+: 200 {changes, head} | 409 {conflicts}
//!   GET  /g/{ns}/changes?since=N&wait=S   long poll (S ≤ 60): {changes, head}
//!   GET  /g/{ns}/items?kind=              shared items (context, facts, docs, …) with versions
//!   GET  /g/{ns}/items/{id}               {item, version} | 404

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use gid_core::storage::{GraphStorage, NodeFilter};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::store::{Member, Namespace, Op, Role, Store, WriteError};

pub struct App {
    pub store: Store,
    /// Behind a reverse proxy (Caddy): the client address is the last
    /// X-Forwarded-For hop, not the socket peer (always 127.0.0.1).
    pub behind_proxy: bool,
    guard: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl App {
    pub fn new(store: Store, behind_proxy: bool) -> Arc<App> {
        Arc::new(App { store, behind_proxy, guard: Mutex::new(HashMap::new()) })
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/g/{ns}/meta", get(meta))
        .route("/g/{ns}/nodes", get(list_nodes))
        .route("/g/{ns}/nodes/{id}", get(get_node))
        .route("/g/{ns}/search", get(search))
        .route("/g/{ns}/edges/{id}", get(edges))
        .route("/g/{ns}/snapshot", get(snapshot))
        .route("/g/{ns}/batch", post(batch))
        .route("/g/{ns}/changes", get(changes))
        .route("/g/{ns}/items", get(list_items))
        .route("/g/{ns}/items/{id}", get(get_item))
        .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024))
        .with_state(app)
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

// ── auth ───────────────────────────────────────────────────────────────────

const MAX_FAILS: u32 = 10;
const LOCKOUT: Duration = Duration::from_secs(15 * 60);

fn client_ip(app: &App, peer: SocketAddr, h: &HeaderMap) -> IpAddr {
    if app.behind_proxy {
        if let Some(ip) = h.get("x-forwarded-for").and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next()).and_then(|s| s.trim().parse().ok()) {
            return ip;
        }
    }
    peer.ip()
}

/// The caller's membership in `ns`, or the response to send instead.
/// Unknown namespace and bad token look the same (no probing for names).
fn auth(app: &App, ns: &str, peer: SocketAddr, h: &HeaderMap) -> Result<(Arc<Namespace>, Member), Response> {
    let ip = client_ip(app, peer, h);
    {
        let g = app.guard.lock().unwrap();
        if let Some((n, since)) = g.get(&ip) {
            if *n >= MAX_FAILS && since.elapsed() < LOCKOUT {
                return Err(err(StatusCode::TOO_MANY_REQUESTS, "too many failed attempts; try later"));
            }
        }
    }
    let token = h.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    let found = token.and_then(|t| {
        let n = app.store.get(ns).ok().flatten()?;
        let m = n.member(t)?;
        Some((n, m))
    });
    let mut g = app.guard.lock().unwrap();
    match found {
        Some(ok) => { g.remove(&ip); Ok(ok) }
        None => {
            let e = g.entry(ip).or_insert((0, Instant::now()));
            if e.1.elapsed() >= LOCKOUT { *e = (0, Instant::now()); }
            e.0 += 1;
            e.1 = Instant::now();
            tracing::info!(%ns, %ip, fails = e.0, "unauthorized");
            Err(err(StatusCode::UNAUTHORIZED, "Bearer token of a member of this project required"))
        }
    }
}

// ── reads ──────────────────────────────────────────────────────────────────

async fn meta(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap, Path(ns): Path<String>) -> Response {
    let (n, m) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    let (nodes, edges) = n.read(|g| (g.get_node_count().unwrap_or(0), g.get_edge_count().unwrap_or(0)));
    Json(json!({"ns": ns, "head": n.head(), "nodes": nodes, "edges": edges, "me": m.name, "role": m.role})).into_response()
}

async fn get_node(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                  Path((ns, id)): Path<(String, String)>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    match n.read(|g| g.get_node(&id)) {
        Ok(Some(node)) => Json(json!({"node": node, "version": n.version(&id)})).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, format!("no node {id}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct Filter {
    #[serde(rename = "type")] node_type: Option<String>,
    status: Option<String>, tag: Option<String>, owner: Option<String>, file_path: Option<String>,
    limit: Option<usize>, offset: Option<usize>,
}

fn with_versions(n: &Namespace, nodes: Vec<gid_core::graph::Node>) -> Vec<Value> {
    let ids: Vec<String> = nodes.iter().map(|x| x.id.clone()).collect();
    let v = n.versions(&ids);
    nodes.into_iter().map(|node| { let ver = v.get(&node.id).copied().unwrap_or(0); json!({"node": node, "version": ver}) }).collect()
}

async fn list_nodes(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                    Path(ns): Path<String>, Query(f): Query<Filter>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    let filter = NodeFilter { node_type: f.node_type, status: f.status, file_path: f.file_path, tag: f.tag,
                              owner: f.owner, limit: Some(f.limit.unwrap_or(500).min(5000)), offset: f.offset };
    match n.read(|g| g.query_nodes(&filter)) {
        Ok(nodes) => Json(with_versions(&n, nodes)).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct Q { q: String }

async fn search(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                Path(ns): Path<String>, Query(q): Query<Q>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    match n.read(|g| g.search(&q.q)) {
        Ok(nodes) => Json(with_versions(&n, nodes)).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn edges(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
               Path((ns, id)): Path<(String, String)>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    match n.read(|g| g.get_edges(&id)) {
        Ok(e) => Json(e).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Everything, for a client building or rebuilding its cache. `head` is
/// read first: changes after it are replayed by the client, so nothing is
/// missed even if a write lands mid-snapshot (it may be applied twice,
/// which is harmless: writes are whole-node puts).
async fn snapshot(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap, Path(ns): Path<String>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    let head = n.head();
    let r = n.read(|g| -> Result<_, gid_core::storage::StorageError> {
        let ids = g.get_all_node_ids()?;
        let mut nodes = Vec::with_capacity(ids.len());
        let mut seen = BTreeSet::new();
        let mut edges = Vec::new();
        for id in &ids {
            if let Some(node) = g.get_node(id)? { nodes.push(node); }
            for e in g.get_edges(id)? {
                if seen.insert((e.from.clone(), e.to.clone(), e.relation.clone())) { edges.push(e); }
            }
        }
        Ok((nodes, edges))
    });
    match r {
        Ok((nodes, edges)) => {
            let items: Vec<Value> = n.items(None).unwrap_or_default().into_iter().map(|(it, v)| json!({"item": it, "version": v})).collect();
            Json(json!({"head": head, "nodes": with_versions(&n, nodes), "edges": edges, "items": items})).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ── writes ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Batch { ops: Vec<Op> }

const MAX_OPS: usize = 2000;

async fn batch(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
               Path(ns): Path<String>, Json(b): Json<Batch>) -> Response {
    let (n, m) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    if m.role < Role::Writer { return err(StatusCode::FORBIDDEN, "read-only member"); }
    if b.ops.is_empty() { return err(StatusCode::BAD_REQUEST, "empty batch"); }
    if b.ops.len() > MAX_OPS { return err(StatusCode::PAYLOAD_TOO_LARGE, format!("at most {MAX_OPS} ops per batch")); }
    let n2 = n.clone();
    let by = m.name.clone();
    let r = tokio::task::spawn_blocking(move || n2.write(b.ops, &by)).await;
    match r {
        Ok(Ok(changes)) => {
            tracing::info!(%ns, by = %m.name, ops = changes.len(), "batch");
            Json(json!({"changes": changes, "head": n.head()})).into_response()
        }
        Ok(Err(WriteError::Conflicts(c))) => (StatusCode::CONFLICT, Json(json!({"conflicts": c}))).into_response(),
        Ok(Err(WriteError::Forbidden)) => err(StatusCode::FORBIDDEN, "forbidden"),
        Ok(Err(WriteError::Other(e))) => err(StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct Since { #[serde(default)] since: i64, #[serde(default)] wait: u64, #[serde(default)] limit: Option<usize> }

async fn changes(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                 Path(ns): Path<String>, Query(q): Query<Since>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    let limit = q.limit.unwrap_or(1000).min(5000);
    let deadline = Instant::now() + Duration::from_secs(q.wait.min(60));
    loop {
        // Register before checking, so a write in between still wakes us.
        let woken = n.notify.notified();
        match n.changes_since(q.since, limit) {
            Ok(c) if !c.is_empty() || Instant::now() >= deadline => {
                return Json(json!({"changes": c, "head": n.head()})).into_response();
            }
            Ok(_) => {}
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
        let _ = tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), woken).await;
    }
}

// ── items (not graph structure: context, facts, documents, …) ──────────────

#[derive(Deserialize)]
struct KindQ { kind: Option<String> }

async fn list_items(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                    Path(ns): Path<String>, Query(q): Query<KindQ>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    match n.items(q.kind.as_deref()) {
        Ok(v) => Json(v.into_iter().map(|(it, ver)| json!({"item": it, "version": ver})).collect::<Vec<_>>()).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_item(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, h: HeaderMap,
                  Path((ns, id)): Path<(String, String)>) -> Response {
    let (n, _) = match auth(&app, &ns, peer, &h) { Ok(x) => x, Err(r) => return r };
    match n.item(&id) {
        Some((it, v)) => Json(json!({"item": it, "version": v})).into_response(),
        None => err(StatusCode::NOT_FOUND, format!("no item {id}")),
    }
}
