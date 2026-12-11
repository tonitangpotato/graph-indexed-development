//! Two RustClaw-side clients (RemoteStorage + Syncer) against a real
//! gid-server: the shared-project flow end to end (DESIGN-plan §7.3).

use std::net::SocketAddr;

use gid_core::graph::{Edge, Node};
use gid_core::storage::remote::{RemoteStorage, SyncError, Syncer};
use gid_core::storage::GraphStorage;
use gid_server::api::{router, App};
use gid_server::store::{Role, Store};

struct Env {
    server: String,
    _data: tempfile::TempDir,
    a_dir: tempfile::TempDir,
    b_dir: tempfile::TempDir,
    a_tok: String,
    b_tok: String,
}

async fn serve(data: &std::path::Path, listener: tokio::net::TcpListener) {
    let app = App::new(Store::new(data), false);
    tokio::spawn(async move {
        axum::serve(listener, router(app).into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
}

async fn env() -> Env {
    let data = tempfile::tempdir().unwrap();
    let store = Store::new(data.path());
    let n = store.create("proj").unwrap();
    let a_tok = n.add_member("potato", Role::Owner).unwrap();
    let b_tok = n.add_member("friend", Role::Writer).unwrap();
    drop(store);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", l.local_addr().unwrap());
    serve(data.path(), l).await;
    Env { server, _data: data, a_dir: tempfile::tempdir().unwrap(), b_dir: tempfile::tempdir().unwrap(), a_tok, b_tok }
}

fn task(id: &str, title: &str) -> Node {
    let mut n = Node::new(id, title);
    n.node_type = Some("task".into());
    n
}

#[tokio::test]
async fn edits_flow_between_two_clients() {
    let e = env().await;
    let a = RemoteStorage::open(e.a_dir.path()).unwrap();
    let sa = Syncer::new(e.a_dir.path(), &e.server, "proj", &e.a_tok);
    let b = RemoteStorage::open(e.b_dir.path()).unwrap();
    let sb = Syncer::new(e.b_dir.path(), &e.server, "proj", &e.b_tok);

    a.put_node(&task("t1", "Write spec")).unwrap();
    a.put_node(&task("t2", "Build server")).unwrap();
    a.add_edge(&Edge::new("t2", "t1", "depends_on")).unwrap();
    let r = sa.sync().await.unwrap();
    assert_eq!((r.pushed, r.conflicts), (3, 0));
    assert_eq!(a.pending().unwrap(), 0);

    // B starts empty: bootstrap from the snapshot.
    sb.sync().await.unwrap();
    assert_eq!(b.get_node("t1").unwrap().unwrap().title, "Write spec");
    assert_eq!(b.get_edges("t2").unwrap().len(), 1);
    assert_eq!(b.get_node("t1").unwrap().unwrap().metadata.get("updated_by").and_then(|v| v.as_str()), Some("potato"));

    // B edits, A pulls it.
    let mut t2 = b.get_node("t2").unwrap().unwrap();
    t2.title = "Build server (friend)".into();
    b.put_node(&t2).unwrap();
    sb.sync().await.unwrap();
    let r = sa.sync().await.unwrap();
    assert!(r.pulled >= 1, "{r:?}");
    let got = a.get_node("t2").unwrap().unwrap();
    assert_eq!(got.title, "Build server (friend)");
    assert_eq!(got.metadata.get("updated_by").and_then(|v| v.as_str()), Some("friend"));

    // Deletes propagate too.
    b.delete_node("t2").unwrap();
    sb.sync().await.unwrap();
    sa.sync().await.unwrap();
    assert!(a.get_node("t2").unwrap().is_none());
}

#[tokio::test]
async fn concurrent_edit_server_wins_and_local_edit_is_kept() {
    let e = env().await;
    let a = RemoteStorage::open(e.a_dir.path()).unwrap();
    let sa = Syncer::new(e.a_dir.path(), &e.server, "proj", &e.a_tok);
    let b = RemoteStorage::open(e.b_dir.path()).unwrap();
    let sb = Syncer::new(e.b_dir.path(), &e.server, "proj", &e.b_tok);
    a.put_node(&task("t1", "v1")).unwrap();
    sa.sync().await.unwrap();
    sb.sync().await.unwrap();

    // Both edit t1 before syncing; B also adds an unrelated task.
    let mut x = a.get_node("t1").unwrap().unwrap(); x.title = "A's edit".into(); a.put_node(&x).unwrap();
    let mut y = b.get_node("t1").unwrap().unwrap(); y.title = "B's edit".into(); b.put_node(&y).unwrap();
    b.put_node(&task("t9", "unrelated")).unwrap();

    sa.sync().await.unwrap();
    let r = sb.sync().await.unwrap();
    assert_eq!(r.conflicts, 1, "{r:?}");
    // Server wins in B's cache; B's edit is kept for a person.
    assert_eq!(b.get_node("t1").unwrap().unwrap().title, "A's edit");
    let k = b.conflicts().unwrap();
    assert_eq!(k.len(), 1);
    assert_eq!(k[0].node_id, "t1");
    assert_eq!(k[0].remote.as_ref().unwrap().title, "A's edit");
    match &k[0].local_op { gid_core::storage::wire::Op::PutNode { node, .. } => assert_eq!(node.title, "B's edit"), o => panic!("{o:?}") }
    // The unrelated task still went through.
    assert_eq!(b.pending().unwrap(), 0);
    sa.sync().await.unwrap();
    assert_eq!(a.get_node("t9").unwrap().unwrap().title, "unrelated");
    assert_eq!(a.get_node("t1").unwrap().unwrap().title, "A's edit", "A never sees B's losing edit");
}

#[tokio::test]
async fn offline_writes_queue_and_go_out_later() {
    // Reserve a port, start nothing on it yet.
    let data = tempfile::tempdir().unwrap();
    let store = Store::new(data.path());
    let tok = store.create("proj").unwrap().add_member("potato", Role::Owner).unwrap();
    drop(store);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let server = format!("http://{addr}");

    let dir = tempfile::tempdir().unwrap();
    let a = RemoteStorage::open(dir.path()).unwrap();
    let sa = Syncer::new(dir.path(), &server, "proj", &tok);
    a.put_node(&task("t1", "written offline")).unwrap();
    assert_eq!(a.get_node("t1").unwrap().unwrap().title, "written offline", "works offline");
    match sa.sync().await { Err(SyncError::Offline(_)) => {}, other => panic!("{other:?}") }
    assert_eq!(a.pending().unwrap(), 1, "kept");

    serve(data.path(), tokio::net::TcpListener::bind(addr).await.unwrap()).await;
    let r = sa.sync().await.unwrap();
    assert_eq!(r.pushed, 1);
    assert_eq!(a.pending().unwrap(), 0);
}

#[tokio::test]
async fn bad_token_is_an_auth_error_and_keeps_the_outbox() {
    let e = env().await;
    let a = RemoteStorage::open(e.a_dir.path()).unwrap();
    let s = Syncer::new(e.a_dir.path(), &e.server, "proj", "gid_wrong");
    a.put_node(&task("t1", "x")).unwrap();
    match s.sync().await { Err(SyncError::Auth(_)) => {}, other => panic!("{other:?}") }
    assert_eq!(a.pending().unwrap(), 1);
}

#[tokio::test]
async fn task_to_code_edges_reach_the_other_side() {
    let e = env().await;
    let a = RemoteStorage::open(e.a_dir.path()).unwrap();
    let sa = Syncer::new(e.a_dir.path(), &e.server, "proj", &e.a_tok);
    let b = RemoteStorage::open(e.b_dir.path()).unwrap();
    let sb = Syncer::new(e.b_dir.path(), &e.server, "proj", &e.b_tok);
    let mut f = Node::new("func:src/a.rs:main", "main");
    f.node_type = Some("function".into());
    a.put_node(&f).unwrap();
    a.put_node(&task("t1", "fix main")).unwrap();
    a.add_edge(&Edge::new("t1", "func:src/a.rs:main", "implements")).unwrap();
    sa.sync().await.unwrap();
    sb.sync().await.unwrap();
    assert!(b.get_node("func:src/a.rs:main").unwrap().is_none(), "code node not shared");
    let es = b.get_edges("t1").unwrap();
    assert_eq!(es.iter().map(|e| e.to.as_str()).collect::<Vec<_>>(), vec!["func:src/a.rs:main"], "the task→code link is");
}

#[tokio::test]
async fn items_flow_between_two_clients_outside_the_graph() {
    use gid_core::storage::remote::{delete_item, item_in, put_item};
    use gid_core::storage::wire::Item;
    let e = env().await;
    let sa = Syncer::new(e.a_dir.path(), &e.server, "proj", &e.a_tok);
    let sb = Syncer::new(e.b_dir.path(), &e.server, "proj", &e.b_tok);
    let a = RemoteStorage::open(e.a_dir.path()).unwrap();
    let b = RemoteStorage::open(e.b_dir.path()).unwrap();
    let doc = Item { id: "doc:kb-1".into(), kind: "doc".into(), title: "Spec".into(), body: "full text of the spec".into(),
                     meta: serde_json::json!({"source": "upload:spec.pdf"}), ..Default::default() };
    put_item(e.a_dir.path(), &doc).unwrap();
    sa.sync().await.unwrap();
    sb.sync().await.unwrap();
    let got = item_in(e.b_dir.path(), "doc:kb-1").unwrap();
    assert_eq!((got.body.as_str(), got.updated_by.as_deref()), ("full text of the spec", Some("potato")));
    assert_eq!(b.get_node_count().unwrap(), 0, "items never land in the graph");
    // B edits, A pulls; then A deletes, B pulls the deletion.
    put_item(e.b_dir.path(), &Item { body: "v2".into(), ..doc.clone() }).unwrap();
    sb.sync().await.unwrap();
    sa.sync().await.unwrap();
    assert_eq!(item_in(e.a_dir.path(), "doc:kb-1").unwrap().body, "v2");
    delete_item(e.a_dir.path(), "doc:kb-1").unwrap();
    sa.sync().await.unwrap();
    sb.sync().await.unwrap();
    assert!(item_in(e.b_dir.path(), "doc:kb-1").is_none());
    assert_eq!(a.get_node_count().unwrap(), 0);
}
