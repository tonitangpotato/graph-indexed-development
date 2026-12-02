//! `gid history save/diff` must snapshot the graph the selected backend
//! serves, not whatever `.gid/graph.yml` happens to contain. With a sqlite
//! project that still has a stale graph.yml lying around, history used to
//! parse the yml (and fail on a malformed one, or silently snapshot the
//! wrong graph). Same-second saves also overwrote each other.

use std::path::{Path, PathBuf};
use std::process::Command;

fn gid() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gid"))
}

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gid-history-backend-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".gid")).unwrap();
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

/// sqlite graph with node `live`, plus a stale graph.yml with node `stale`.
fn sqlite_project_with_stale_yml(name: &str, yml: &str) -> PathBuf {
    let dir = project(name);
    let (ok, out) = run(&dir, &["--backend", "sqlite", "--graph", ".gid/graph.db", "add-node", "live", "Live"]);
    assert!(ok, "setup add-node failed: {out}");
    assert!(dir.join(".gid/graph.db").exists());
    std::fs::write(dir.join(".gid/graph.yml"), yml).unwrap();
    dir
}

fn snapshots(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(".gid/history"))
        .map(|r| {
            r.filter_map(|e| e.ok())
                .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

const STALE_VALID: &str = "nodes:\n- id: stale\n  title: Stale\nedges: []\n";
// Same shape as the real gid-rs graph.yml failure: an edge without `from`.
const STALE_BROKEN: &str = "nodes:\n- id: stale\n  title: Stale\nedges:\n- to: stale\n  relation: depends_on\n";

#[test]
fn save_snapshots_the_sqlite_graph_not_the_stale_yml() {
    let dir = sqlite_project_with_stale_yml("valid", STALE_VALID);
    let (ok, out) = run(&dir, &["--backend", "sqlite", "history", "save", "-m", "s"]);
    assert!(ok, "{out}");
    let snaps = snapshots(&dir);
    assert_eq!(snaps.len(), 1);
    assert!(snaps[0].contains("id: live"), "snapshot must hold the sqlite graph:\n{}", snaps[0]);
    assert!(!snaps[0].contains("id: stale"));
}

#[test]
fn autodetected_sqlite_ignores_a_malformed_yml() {
    let dir = sqlite_project_with_stale_yml("broken", STALE_BROKEN);
    let (ok, out) = run(&dir, &["history", "save", "-m", "s"]);
    assert!(ok, "auto-detect picks sqlite when graph.db exists; yml must not be parsed: {out}");
    assert!(snapshots(&dir)[0].contains("id: live"));
}

#[test]
fn graph_flag_pointing_at_db_works() {
    let dir = sqlite_project_with_stale_yml("dbflag", STALE_VALID);
    std::fs::remove_file(dir.join(".gid/graph.yml")).unwrap();
    let (ok, out) = run(&dir, &["--graph", ".gid/graph.db", "history", "save"]);
    assert!(ok, "{out}");
    assert!(snapshots(&dir)[0].contains("id: live"));
}

#[test]
fn diff_against_current_uses_the_backend_graph() {
    let dir = sqlite_project_with_stale_yml("diff", STALE_VALID);
    let (ok, out) = run(&dir, &["--backend", "sqlite", "history", "save"]);
    assert!(ok, "{out}");
    let name = std::fs::read_dir(dir.join(".gid/history"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    let (ok, out) = run(&dir, &["--backend", "sqlite", "add-node", "later", "Later"]);
    assert!(ok, "{out}");
    let (ok, out) = run(&dir, &["--backend", "sqlite", "--json", "history", "diff", &name]);
    assert!(ok, "{out}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(v["added_nodes"], serde_json::json!(["later"]), "{out}");
    assert_eq!(v["removed_nodes"], serde_json::json!([]), "stale yml must not leak into 'current': {out}");
}

#[test]
fn saves_in_the_same_second_do_not_overwrite_each_other() {
    let dir = sqlite_project_with_stale_yml("collide", STALE_VALID);
    for m in ["a", "b", "c"] {
        let (ok, out) = run(&dir, &["--backend", "sqlite", "history", "save", "-m", m]);
        assert!(ok, "{out}");
    }
    assert_eq!(snapshots(&dir).len(), 3, "every save must produce its own snapshot");
}
