//! Follow-ups found while fixing ISS-097:
//! 1. `gid init` created `.gid/graph.yml` although sqlite is the canonical
//!    backend (and what `detect_backend` picks for a new project).
//! 2. Read-only commands failed on a read-only graph.db ("attempt to write a
//!    readonly database") because every open ran DDL + PRAGMA writes.
//! 3. A history snapshot of a sqlite project dropped what lives outside the
//!    Graph struct (call-graph provenance), so a restore silently turned an
//!    LSP-refined graph into an "unknown precision" one.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gid() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gid"))
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gid-iss098-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = gid().current_dir(dir).args(args).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

// ── 1. init ─────────────────────────────────────────────────────────────

#[test]
fn init_creates_sqlite_graph_not_yml() {
    let dir = tmp("init");
    let (ok, out) = run(&dir, &["init", "--name", "demo"]);
    assert!(ok, "{out}");
    assert!(dir.join(".gid/graph.db").exists(), "init must create graph.db: {out}");
    assert!(!dir.join(".gid/graph.yml").exists(), "init must not create the deprecated yml");
    // and the project name is stored where every other command reads it
    let (ok, out) = run(&dir, &["--json", "read"]);
    assert!(ok, "{out}");
    assert!(out.contains("\"demo\""), "project name must round-trip: {out}");
}

#[test]
fn init_refuses_when_a_graph_already_exists() {
    let dir = tmp("init-twice");
    assert!(run(&dir, &["init"]).0);
    let (ok, out) = run(&dir, &["init"]);
    assert!(!ok, "second init must refuse: {out}");
    // legacy yml project: also refuse, don't create a second competing graph
    let legacy = tmp("init-legacy");
    std::fs::create_dir_all(legacy.join(".gid")).unwrap();
    std::fs::write(legacy.join(".gid/graph.yml"), "nodes: []\nedges: []\n").unwrap();
    let (ok, out) = run(&legacy, &["init"]);
    assert!(!ok, "init over a yml project must refuse: {out}");
    assert!(!legacy.join(".gid/graph.db").exists());
}

#[test]
fn init_backend_yaml_still_available() {
    let dir = tmp("init-yaml");
    let (ok, out) = run(&dir, &["--backend", "yaml", "init"]);
    assert!(ok, "{out}");
    assert!(dir.join(".gid/graph.yml").exists());
    assert!(!dir.join(".gid/graph.db").exists());
}

// ── 2. read-only graph.db ───────────────────────────────────────────────

fn readonly_project(name: &str) -> PathBuf {
    let dir = tmp(name);
    assert!(run(&dir, &["init"]).0);
    assert!(run(&dir, &["add-node", "a", "A"]).0);
    assert!(run(&dir, &["add-node", "b", "B"]).0);
    assert!(run(&dir, &["add-edge", "a", "b"]).0);
    // Simulate a frozen graph (engram's .gid/graph.db is chmod 444): make the
    // db read-only and remove WAL sidecars so nothing can be written.
    for f in ["graph.db-wal", "graph.db-shm"] {
        let _ = std::fs::remove_file(dir.join(".gid").join(f));
    }
    let db = dir.join(".gid/graph.db");
    let mut p = std::fs::metadata(&db).unwrap().permissions();
    p.set_readonly(true);
    std::fs::set_permissions(&db, p).unwrap();
    dir
}

#[test]
fn read_only_commands_work_on_a_read_only_db() {
    let dir = readonly_project("ro");
    for args in [
        vec!["validate"],
        vec!["read"],
        vec!["tasks"],
        vec!["query", "deps", "a"],
    ] {
        let (ok, out) = run(&dir, &args);
        assert!(
            !out.contains("readonly database"),
            "`gid {}` must not need write access: {out}",
            args.join(" ")
        );
        assert!(ok || args[0] == "validate", "`gid {}` failed: {out}", args.join(" "));
    }
    let (_, out) = run(&dir, &["--json", "read"]);
    assert!(out.contains("\"a\"") && out.contains("\"b\""), "{out}");
}

#[test]
fn write_on_a_read_only_db_fails_clearly() {
    let dir = readonly_project("ro-write");
    let (ok, out) = run(&dir, &["add-node", "c", "C"]);
    assert!(!ok, "writing a read-only graph must fail: {out}");
    assert!(out.to_lowercase().contains("read"), "error must say why: {out}");
}

// ── 3. history snapshot fidelity ────────────────────────────────────────

#[test]
fn history_restore_preserves_call_graph_provenance() {
    let dir = tmp("prov");
    assert!(run(&dir, &["init"]).0);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "pub fn f() { g() }\npub fn g() {}\n").unwrap();
    let (ok, out) = run(&dir, &["extract", "src", "--no-lsp"]);
    assert!(ok, "{out}");
    assert!(
        !gid_core::storage::load_call_graph_provenance(&dir.join(".gid/graph.db")).is_unknown(),
        "precondition: extract records provenance"
    );

    let prov_before = gid_core::storage::load_call_graph_provenance(&dir.join(".gid/graph.db"));
    let (ok, out) = run(&dir, &["--json", "history", "save", "-m", "p"]);
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"));
    let name = v["filename"].as_str().unwrap().to_string();

    // clobber the graph and its provenance, then restore
    assert!(run(&dir, &["add-node", "junk", "Junk"]).0);
    gid_core::storage::save_call_graph_provenance(
        &dir.join(".gid/graph.db"),
        &gid_core::CallGraphProvenance::default(),
    )
    .unwrap();
    let (ok, out) = run(&dir, &["history", "restore", &name, "--force"]);
    assert!(ok, "{out}");

    let prov_after = gid_core::storage::load_call_graph_provenance(&dir.join(".gid/graph.db"));
    assert_eq!(
        serde_json::to_value(&prov_after).unwrap(),
        serde_json::to_value(&prov_before).unwrap(),
        "restore must bring back the snapshot's provenance"
    );
    let (_, out) = run(&dir, &["--json", "read"]);
    assert!(!out.contains("\"junk\""), "restore must bring back the snapshot's nodes");
}
