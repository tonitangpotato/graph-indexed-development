//! Loop-engine persistence through the real SQLite backend (ISS-069 AC-6).
//!
//! The unit tests round-trip frames through YAML, which proves the serde
//! shape is right but not that the storage layer preserves it. The distinction
//! matters here: frames live in `Node.metadata`, which SQLite stores in a side
//! table keyed by node — a path with its own delete-and-reinsert semantics that
//! YAML never exercises.
//!
//! What is being checked is the claim the whole design rests on: kill the
//! process, reopen the database, and the recursion stack is still there and
//! still means the same thing.

#![cfg(feature = "sqlite")]

use gid_core::graph::{Graph, Node, NodeStatus};
use gid_core::loop_engine::{
    frame_of, load_frames, next_step, set_frame, validate_tree, Acceptance, CheckResult, Frame,
    Step,
};
use gid_core::storage::{load_graph_from_sqlite, save_graph_to_sqlite};

fn temp_db(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "gid-loop-{}-{}-{}.db",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn push(graph: &mut Graph, id: &str, frame: &Frame, status: NodeStatus) {
    let mut node = Node::new(id, id);
    node.status = status;
    set_frame(&mut node, frame).unwrap();
    graph.add_node(node);
}

/// A root with one finished child and one still to do.
fn mid_flight_graph() -> Graph {
    let mut g = Graph::new();

    let root = Frame {
        goal: "agent knows what time it is".into(),
        non_goals: vec!["no market calendar".into()],
        acceptance: vec![
            Acceptance::machine("the pieces are wired together", "cargo test --test integration"),
            Acceptance::judgment("the stated goal is met"),
        ],
        ..Default::default()
    };
    push(&mut g, "root", &root, NodeStatus::InProgress);

    let mut done = Frame::child_of(&root, "root", "render the block");
    let mut passed = Acceptance::machine("block renders", "cargo test self_state");
    passed.last_result = Some(CheckResult::Pass);
    done.acceptance = vec![passed];
    push(&mut g, "root.1", &done, NodeStatus::Done);

    let mut todo = Frame::child_of(&root, "root", "wire it into the prompt");
    todo.acceptance = vec![Acceptance::machine("prompt contains it", "cargo test prompt")];
    push(&mut g, "root.2", &todo, NodeStatus::Todo);

    g
}

#[test]
fn frames_survive_a_sqlite_round_trip() {
    let db = temp_db("roundtrip");
    let original = mid_flight_graph();

    save_graph_to_sqlite(&original, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();

    assert_eq!(load_frames(&reloaded), load_frames(&original));
    let _ = std::fs::remove_file(&db);
}

#[test]
fn a_reloaded_tree_is_structurally_sound() {
    // Bytes coming back is not the same as the tree still meaning something.
    let db = temp_db("sound");
    save_graph_to_sqlite(&mid_flight_graph(), &db).unwrap();

    let reloaded = load_graph_from_sqlite(&db).unwrap();

    assert!(
        validate_tree(&reloaded).is_empty(),
        "reloaded tree should be valid: {:?}",
        validate_tree(&reloaded)
    );
    let _ = std::fs::remove_file(&db);
}

#[test]
fn inherited_constraints_survive_storage() {
    // If inheritance did not survive, a resumed run could rebuild exactly what
    // was ruled out before the restart.
    let db = temp_db("inherit");
    save_graph_to_sqlite(&mid_flight_graph(), &db).unwrap();

    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let frames = load_frames(&reloaded);

    for id in ["root.1", "root.2"] {
        assert_eq!(
            frames[id].non_goals,
            vec!["no market calendar".to_string()],
            "{id} lost its inherited constraint"
        );
    }
    let _ = std::fs::remove_file(&db);
}

#[test]
fn recorded_check_results_survive_storage() {
    // Otherwise a resumed run re-executes work that already passed.
    let db = temp_db("results");
    save_graph_to_sqlite(&mid_flight_graph(), &db).unwrap();

    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let frames = load_frames(&reloaded);

    assert!(frames["root.1"].acceptance[0].has_pass());
    assert!(frames["root.2"].acceptance[0].last_result.is_none());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn the_scheduler_resumes_at_the_same_point_after_a_restart() {
    // The property the design exists for: state lives in the graph, so a fresh
    // process picks up mid-flight rather than starting over.
    let db = temp_db("resume");
    let before = mid_flight_graph();
    let decision_before = next_step(&before);

    save_graph_to_sqlite(&before, &db).unwrap();
    let after = load_graph_from_sqlite(&db).unwrap();

    assert_eq!(
        next_step(&after),
        decision_before,
        "a restart must not change what happens next"
    );
    assert_eq!(
        decision_before,
        Step::Execute {
            node_id: "root.2".into()
        }
    );
    let _ = std::fs::remove_file(&db);
}

#[test]
fn judgment_criteria_stay_judgment_criteria_across_storage() {
    // A judgment criterion silently becoming machine-checkable would turn a
    // branch into a leaf and skip the verifier entirely.
    let db = temp_db("judgment");
    save_graph_to_sqlite(&mid_flight_graph(), &db).unwrap();

    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let root = &load_frames(&reloaded)["root"];

    assert!(!root.acceptance[1].machine_checkable);
    assert!(!root.is_leaf(), "root must still require decomposition");
    let _ = std::fs::remove_file(&db);
}

#[test]
fn dismissed_provisional_branches_survive_storage() {
    // "considered and declined" is the context a repository cannot hold; if it
    // does not survive here it does not survive at all.
    let db = temp_db("dismissed");
    let mut g = Graph::new();
    let root = Frame::root("root goal");
    push(&mut g, "root", &root, NodeStatus::InProgress);

    let mut dropped = Frame::child_of(&root, "root", "build a market calendar");
    dropped.provisional = true;
    dropped.dismissed_reason = Some("the model infers market hours itself".into());
    push(&mut g, "root.1", &dropped, NodeStatus::Todo);

    save_graph_to_sqlite(&g, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let frame = &load_frames(&reloaded)["root.1"];

    assert!(frame.provisional);
    assert_eq!(
        frame.dismissed_reason.as_deref(),
        Some("the model infers market hours itself")
    );
    let _ = std::fs::remove_file(&db);
}

#[test]
fn provisional_nodes_stay_unexecutable_after_a_restart() {
    // The rule that keeps speculation from becoming work.
    let db = temp_db("provisional");
    let mut g = Graph::new();
    let root = Frame::root("root goal");
    push(&mut g, "root", &root, NodeStatus::InProgress);

    let mut spec = Frame::child_of(&root, "root", "maybe needed");
    spec.provisional = true;
    spec.acceptance = vec![Acceptance::machine("t", "cargo test")];
    push(&mut g, "root.1", &spec, NodeStatus::Todo);

    save_graph_to_sqlite(&g, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let frame = &load_frames(&reloaded)["root.1"];

    assert!(frame.is_leaf(), "it is well formed");
    assert!(!frame.is_executable(), "but must not be picked up");
    let _ = std::fs::remove_file(&db);
}

#[test]
fn a_node_without_a_frame_stays_frameless() {
    // Graphs predating the loop engine must round-trip unchanged.
    let db = temp_db("plain");
    let mut g = Graph::new();
    g.add_node(Node::new("plain", "an ordinary task"));

    save_graph_to_sqlite(&g, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();

    assert!(frame_of(reloaded.get_node("plain").unwrap()).is_none());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn frames_coexist_with_unrelated_metadata() {
    // Frames share the metadata map with everything else that uses it.
    let db = temp_db("coexist");
    let mut g = Graph::new();
    let mut node = Node::new("n", "task");
    node.metadata
        .insert("design_ref".into(), serde_json::json!("3.2"));
    set_frame(&mut node, &Frame::root("g")).unwrap();
    g.add_node(node);

    save_graph_to_sqlite(&g, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();
    let node = reloaded.get_node("n").unwrap();

    assert_eq!(
        node.metadata.get("design_ref"),
        Some(&serde_json::json!("3.2"))
    );
    assert!(frame_of(node).is_some());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn saving_twice_does_not_duplicate_or_drop_frames() {
    // The metadata write path deletes and reinserts; an overwrite must leave
    // exactly one frame per node.
    let db = temp_db("twice");
    let g = mid_flight_graph();

    save_graph_to_sqlite(&g, &db).unwrap();
    save_graph_to_sqlite(&g, &db).unwrap();
    let reloaded = load_graph_from_sqlite(&db).unwrap();

    assert_eq!(load_frames(&reloaded).len(), 3);
    assert!(validate_tree(&reloaded).is_empty());
    let _ = std::fs::remove_file(&db);
}

#[test]
fn progress_made_after_a_reload_persists_on_the_next_save() {
    // A full cycle: load, advance, save, load again.
    let db = temp_db("cycle");
    save_graph_to_sqlite(&mid_flight_graph(), &db).unwrap();

    let mut g = load_graph_from_sqlite(&db).unwrap();
    let Step::Execute { node_id } = next_step(&g) else {
        panic!("expected a leaf to be ready");
    };
    {
        let node = g.get_node_mut(&node_id).expect("node exists");
        let mut frame = frame_of(&*node).unwrap();
        frame.acceptance[0].last_result = Some(CheckResult::Pass);
        set_frame(node, &frame).unwrap();
    }
    g.update_status(&node_id, NodeStatus::Done);
    save_graph_to_sqlite(&g, &db).unwrap();

    let again = load_graph_from_sqlite(&db).unwrap();

    assert_eq!(again.get_node(&node_id).unwrap().status, NodeStatus::Done);
    assert!(load_frames(&again)[&node_id].acceptance[0].has_pass());
    // Both children finished, so the parent is now the thing to settle.
    assert_eq!(
        next_step(&again),
        Step::Recompose {
            node_id: "root".into()
        }
    );
    let _ = std::fs::remove_file(&db);
}
