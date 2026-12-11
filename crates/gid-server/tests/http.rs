//! The API over real HTTP: a server on a random port, two members.

use std::net::SocketAddr;
use std::time::Duration;

use gid_server::api::{router, App};
use gid_server::store::{Role, Store};
use serde_json::{json, Value};

struct T {
    base: String,
    _dir: tempfile::TempDir,
    owner: String,
    bob: String,
    reader: String,
}

async fn start() -> T {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let n = store.create("proj").unwrap();
    let owner = n.add_member("potato", Role::Owner).unwrap();
    let bob = n.add_member("bob", Role::Writer).unwrap();
    let reader = n.add_member("rita", Role::Reader).unwrap();
    store.create("other").unwrap();
    let app = App::new(store, false);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, router(app).into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    T { base: format!("http://{addr}"), _dir: dir, owner, bob, reader }
}

fn c() -> reqwest::Client { reqwest::Client::new() }

async fn get(t: &T, tok: &str, path: &str) -> (u16, Value) {
    let r = c().get(format!("{}{path}", t.base)).bearer_auth(tok).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn batch(t: &T, tok: &str, ops: Value) -> (u16, Value) {
    let r = c().post(format!("{}/g/proj/batch", t.base)).bearer_auth(tok).json(&json!({"ops": ops})).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

fn put(id: &str, title: &str, expect: Option<i64>) -> Value {
    json!({"op": "put_node", "node": {"id": id, "title": title, "status": "todo", "type": "task"}, "expect": expect})
}

#[tokio::test]
async fn auth_is_required_everywhere_and_per_project() {
    let t = start().await;
    let r = c().get(format!("{}/healthz", t.base)).send().await.unwrap();
    assert_eq!(r.status(), 200);
    for path in ["/g/proj/meta", "/g/proj/nodes", "/g/proj/snapshot", "/g/proj/changes"] {
        let r = c().get(format!("{}{path}", t.base)).send().await.unwrap();
        assert_eq!(r.status(), 401, "{path} without token");
    }
    assert_eq!(get(&t, "gid_wrong", "/g/proj/meta").await.0, 401);
    // A member of proj is not a member of other; unknown ns looks the same.
    assert_eq!(get(&t, &t.owner, "/g/other/meta").await.0, 401);
    assert_eq!(get(&t, &t.owner, "/g/nope/meta").await.0, 401);
    let (code, m) = get(&t, &t.bob, "/g/proj/meta").await;
    assert_eq!((code, m["me"].as_str(), m["role"].as_str()), (200, Some("bob"), Some("writer")));
}

#[tokio::test]
async fn reader_cannot_write() {
    let t = start().await;
    assert_eq!(batch(&t, &t.reader, json!([put("a", "A", None)])).await.0, 403);
    assert_eq!(batch(&t, &t.bob, json!([put("a", "A", None)])).await.0, 200);
    let (code, n) = get(&t, &t.reader, "/g/proj/nodes/a").await;
    assert_eq!((code, n["version"].as_i64()), (200, Some(1)));
}

#[tokio::test]
async fn concurrent_edit_conflicts_and_who_wrote_it() {
    let t = start().await;
    let (code, r) = batch(&t, &t.owner, json!([put("task-1", "Write spec", None)])).await;
    assert_eq!(code, 200, "{r}");
    // Both read version 1, both edit.
    let (_, n) = get(&t, &t.bob, "/g/proj/nodes/task-1").await;
    assert_eq!(n["version"], 1);
    assert_eq!(batch(&t, &t.bob, json!([put("task-1", "Write spec v2", Some(1))])).await.0, 200);
    let (code, r) = batch(&t, &t.owner, json!([put("task-1", "Write spec (potato)", Some(1))])).await;
    assert_eq!(code, 409);
    let c = &r["conflicts"][0];
    assert_eq!((c["id"].as_str(), c["expected"].as_i64(), c["current"].as_i64()), (Some("task-1"), Some(1), Some(2)));
    assert_eq!(c["node"]["title"], "Write spec v2", "the conflict carries the winning version");
    assert_eq!(c["node"]["metadata"]["updated_by"], "bob");
    // Retry against the current version wins.
    assert_eq!(batch(&t, &t.owner, json!([put("task-1", "Merged", Some(2))])).await.0, 200);
    let (_, n) = get(&t, &t.bob, "/g/proj/nodes/task-1").await;
    assert_eq!((n["node"]["title"].as_str(), n["version"].as_i64()), (Some("Merged"), Some(3)));
    assert_eq!(n["node"]["metadata"]["updated_by"], "potato");
}

#[tokio::test]
async fn snapshot_plus_changes_rebuilds_the_graph() {
    let t = start().await;
    batch(&t, &t.owner, json!([put("a", "A", None), put("b", "B", None),
        {"op": "add_edge", "edge": {"from": "b", "to": "a", "relation": "depends_on"}}])).await;
    let (_, s) = get(&t, &t.bob, "/g/proj/snapshot").await;
    assert_eq!(s["head"], 3);
    assert_eq!(s["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(s["edges"].as_array().unwrap().len(), 1);
    batch(&t, &t.bob, json!([{"op": "set_knowledge", "id": "a", "knowledge": {"findings": {"note": "context text"}}, "expect": 1}])).await;
    let (_, ch) = get(&t, &t.owner, "/g/proj/changes?since=3").await;
    let ch = ch["changes"].as_array().unwrap();
    assert_eq!(ch.len(), 1);
    assert_eq!((ch[0]["op"].as_str(), ch[0]["target"].as_str(), ch[0]["by"].as_str(), ch[0]["version"].as_i64()),
               (Some("set_knowledge"), Some("a"), Some("bob"), Some(2)));
}

#[tokio::test]
async fn long_poll_wakes_on_write() {
    let t = start().await;
    let base = t.base.clone();
    let tok = t.owner.clone();
    let waiter = tokio::spawn(async move {
        let t0 = std::time::Instant::now();
        let v: Value = c().get(format!("{base}/g/proj/changes?since=0&wait=20")).bearer_auth(tok).send().await.unwrap().json().await.unwrap();
        (t0.elapsed(), v)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    batch(&t, &t.bob, json!([put("x", "X", None)])).await;
    let (took, v) = waiter.await.unwrap();
    assert!(took < Duration::from_secs(5), "woke on the write, not the timeout: {took:?}");
    assert_eq!(v["changes"][0]["target"], "x");
    // Nothing new: returns empty after the wait.
    let t0 = std::time::Instant::now();
    let (_, v) = get(&t, &t.owner, "/g/proj/changes?since=1&wait=1").await;
    assert!(v["changes"].as_array().unwrap().is_empty());
    assert!(t0.elapsed() >= Duration::from_millis(900));
}

#[tokio::test]
async fn repeated_bad_tokens_lock_out_the_address() {
    let t = start().await;
    for _ in 0..10 {
        assert_eq!(get(&t, "gid_bad", "/g/proj/meta").await.0, 401);
    }
    assert_eq!(get(&t, "gid_bad", "/g/proj/meta").await.0, 429);
    assert_eq!(get(&t, &t.owner, "/g/proj/meta").await.0, 429, "locked out even with a good token");
}

#[tokio::test]
async fn bad_batches() {
    let t = start().await;
    assert_eq!(batch(&t, &t.bob, json!([])).await.0, 400);
    let (code, r) = batch(&t, &t.bob, json!([{"op": "add_edge", "edge": {"from": "nope", "to": "nada", "relation": "x"}}])).await;
    assert_eq!(code, 422, "{r}");
    let (_, m) = get(&t, &t.bob, "/g/proj/meta").await;
    assert_eq!(m["head"], 0, "failed batch left nothing");
}
