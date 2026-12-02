//! Persistence for loop frames (ISS-069 design §1).
//!
//! Frames ride along in `Node.metadata`, so they persist through the ordinary
//! node write path with no schema change. That is the reason the frame was
//! modelled as metadata in the first place — a recursion stack that needs its
//! own tables is a stack with its own migration story.
//!
//! What this module adds is not storage but *checking*: helpers to load a
//! frame tree back out and confirm it is still coherent. A stack that survives
//! a restart in bytes but not in meaning would be worse than no stack at all,
//! because the loop would keep running on it.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §1, AC-6

use std::collections::{HashMap, HashSet};

use crate::graph::Graph;

use super::{check_inheritance, frame_of, Frame, MechanicalInheritance};

/// A structural problem found in a persisted frame tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeError {
    /// A frame names a parent that is not in the graph. The frame is stranded:
    /// nothing will ever recompose it.
    OrphanedFrame { node_id: String, parent_id: String },
    /// A child dropped one of its parent's non-goals. Since inheritance is
    /// applied at construction, seeing this after a reload means the graph was
    /// edited by something that did not go through it.
    DroppedNonGoals {
        node_id: String,
        parent_id: String,
        dropped: Vec<String>,
    },
    /// Recorded depth disagrees with the actual distance from the root.
    /// The depth cap is enforced against this number, so a wrong one silently
    /// moves the guard.
    DepthMismatch {
        node_id: String,
        recorded: u32,
        actual: u32,
    },
    /// A parent chain that loops. The driver walks parents to unwind, so this
    /// would hang it.
    ParentCycle { node_id: String },
    /// Malformed in itself — see [`Frame::validate`].
    InvalidFrame { node_id: String, problem: String },
}

impl std::fmt::Display for TreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OrphanedFrame { node_id, parent_id } => {
                write!(f, "{node_id} names a missing parent {parent_id}")
            }
            Self::DroppedNonGoals {
                node_id,
                parent_id,
                dropped,
            } => write!(
                f,
                "{node_id} dropped constraints inherited from {parent_id}: {}",
                dropped.join(", ")
            ),
            Self::DepthMismatch {
                node_id,
                recorded,
                actual,
            } => write!(f, "{node_id} records depth {recorded} but sits at {actual}"),
            Self::ParentCycle { node_id } => write!(f, "{node_id} is part of a parent cycle"),
            Self::InvalidFrame { node_id, problem } => write!(f, "{node_id}: {problem}"),
        }
    }
}

/// Every frame in the graph, keyed by node id.
pub fn load_frames(graph: &Graph) -> HashMap<String, Frame> {
    graph
        .nodes
        .iter()
        .filter_map(|n| frame_of(n).map(|f| (n.id.clone(), f)))
        .collect()
}

/// Node ids of the frames with no parent.
pub fn roots(frames: &HashMap<String, Frame>) -> Vec<String> {
    let mut ids: Vec<String> = frames
        .iter()
        .filter(|(_, f)| f.parent.is_none())
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// Direct children of `parent_id`, id-sorted for determinism.
pub fn children_of(frames: &HashMap<String, Frame>, parent_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = frames
        .iter()
        .filter(|(_, f)| f.parent.as_deref() == Some(parent_id))
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

/// Check a reloaded frame tree for structural damage.
///
/// Run this after loading a graph and before resuming a run. The failure this
/// guards against is not corruption in the storage sense — the bytes round-trip
/// fine — but a tree edited outside the engine's constructors, where the
/// invariants the driver relies on quietly stopped holding.
pub fn validate_tree(graph: &Graph) -> Vec<TreeError> {
    let frames = load_frames(graph);
    let mut errors = Vec::new();

    for (id, frame) in &frames {
        for problem in frame.validate() {
            errors.push(TreeError::InvalidFrame {
                node_id: id.clone(),
                problem: problem.to_string(),
            });
        }

        let Some(parent_id) = frame.parent.as_deref() else {
            continue;
        };

        let Some(parent) = frames.get(parent_id) else {
            errors.push(TreeError::OrphanedFrame {
                node_id: id.clone(),
                parent_id: parent_id.to_string(),
            });
            continue;
        };

        if let MechanicalInheritance::Dropped(dropped) = check_inheritance(parent, frame) {
            errors.push(TreeError::DroppedNonGoals {
                node_id: id.clone(),
                parent_id: parent_id.to_string(),
                dropped,
            });
        }

        match actual_depth(&frames, id) {
            Some(actual) if actual != frame.depth => errors.push(TreeError::DepthMismatch {
                node_id: id.clone(),
                recorded: frame.depth,
                actual,
            }),
            None => errors.push(TreeError::ParentCycle {
                node_id: id.clone(),
            }),
            _ => {}
        }
    }

    errors.sort_by_key(|e| format!("{e:?}"));
    errors
}

/// Distance to the root, or `None` if the parent chain cycles.
fn actual_depth(frames: &HashMap<String, Frame>, id: &str) -> Option<u32> {
    let mut seen = HashSet::new();
    let mut depth = 0;
    let mut cursor = id.to_string();

    while let Some(frame) = frames.get(&cursor) {
        if !seen.insert(cursor.clone()) {
            return None;
        }
        match &frame.parent {
            Some(p) => {
                depth += 1;
                cursor = p.clone();
            }
            None => return Some(depth),
        }
    }
    // Parent missing: reported separately as an orphan, so depth is
    // unknowable rather than wrong.
    Some(depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;
    use crate::loop_engine::{set_frame, Acceptance, MAX_DEPTH};

    fn push(graph: &mut Graph, id: &str, frame: &Frame) {
        let mut node = Node::new(id, id);
        set_frame(&mut node, frame).unwrap();
        graph.add_node(node);
    }

    fn parent_frame() -> Frame {
        Frame {
            goal: "root goal".into(),
            non_goals: vec!["no calendar".into()],
            ..Default::default()
        }
    }

    fn tree() -> Graph {
        let mut g = Graph::new();
        let root = parent_frame();
        push(&mut g, "root", &root);

        let mut a = Frame::child_of(&root, "root", "a");
        a.acceptance = vec![Acceptance::machine("t", "cargo test")];
        push(&mut g, "a", &a);

        let mut b = Frame::child_of(&a, "a", "b");
        b.acceptance = vec![Acceptance::machine("t", "cargo test")];
        push(&mut g, "b", &b);

        g
    }

    // ── loading ──────────────────────────────────────────────────────────

    #[test]
    fn frames_load_back_out_of_a_graph() {
        let frames = load_frames(&tree());
        assert_eq!(frames.len(), 3);
        assert_eq!(frames["b"].depth, 2);
    }

    #[test]
    fn nodes_without_frames_are_skipped() {
        let mut g = tree();
        g.add_node(Node::new("plain", "not part of the loop"));
        assert_eq!(load_frames(&g).len(), 3);
    }

    #[test]
    fn roots_are_the_parentless_frames() {
        assert_eq!(roots(&load_frames(&tree())), vec!["root".to_string()]);
    }

    #[test]
    fn children_are_listed_deterministically() {
        let mut g = tree();
        let root = parent_frame();
        push(&mut g, "a2", &Frame::child_of(&root, "root", "a2"));

        assert_eq!(
            children_of(&load_frames(&g), "root"),
            vec!["a".to_string(), "a2".to_string()]
        );
    }

    // ── round trip ───────────────────────────────────────────────────────

    #[test]
    fn a_tree_survives_serialization_intact() {
        // AC-6 in its narrowest form: the stack is bytes that come back.
        let g = tree();
        let yaml = serde_yaml::to_string(&g).unwrap();
        let reloaded: Graph = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(load_frames(&reloaded), load_frames(&g));
        assert!(validate_tree(&reloaded).is_empty());
    }

    #[test]
    fn acceptance_results_survive_a_round_trip() {
        // Without this, a resumed run would re-execute finished work.
        let mut g = Graph::new();
        let mut f = Frame::root("g");
        let mut a = Acceptance::machine("t", "cargo test");
        a.last_result = Some(crate::loop_engine::CheckResult::Pass);
        f.acceptance = vec![a];
        push(&mut g, "n", &f);

        let yaml = serde_yaml::to_string(&g).unwrap();
        let reloaded: Graph = serde_yaml::from_str(&yaml).unwrap();

        assert!(load_frames(&reloaded)["n"].acceptance[0].has_pass());
    }

    #[test]
    fn dismissal_reasons_survive_a_round_trip() {
        // The record of what was considered and declined is the part a
        // repository cannot hold, so losing it here would lose it entirely.
        let mut g = Graph::new();
        let mut f = Frame::root("g");
        f.provisional = true;
        f.dismissed_reason = Some("the model infers it".into());
        push(&mut g, "n", &f);

        let yaml = serde_yaml::to_string(&g).unwrap();
        let reloaded: Graph = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(
            load_frames(&reloaded)["n"].dismissed_reason.as_deref(),
            Some("the model infers it")
        );
    }

    // ── validation ───────────────────────────────────────────────────────

    #[test]
    fn a_healthy_tree_reports_nothing() {
        assert!(validate_tree(&tree()).is_empty());
    }

    #[test]
    fn an_empty_graph_is_healthy() {
        assert!(validate_tree(&Graph::new()).is_empty());
    }

    #[test]
    fn a_frame_pointing_at_a_missing_parent_is_flagged() {
        // Nothing would ever recompose it.
        let mut g = Graph::new();
        let mut orphan = Frame::root("stranded");
        orphan.parent = Some("ghost".into());
        orphan.depth = 1;
        push(&mut g, "orphan", &orphan);

        assert!(validate_tree(&g).contains(&TreeError::OrphanedFrame {
            node_id: "orphan".into(),
            parent_id: "ghost".into(),
        }));
    }

    #[test]
    fn constraints_lost_by_out_of_band_edits_are_caught() {
        // Inheritance is applied at construction, so a violation here means
        // something wrote to the graph without going through it.
        let mut g = tree();
        let mut tampered = load_frames(&g)["a"].clone();
        tampered.non_goals.clear();
        if let Some(node) = g.get_node_mut("a") {
            set_frame(node, &tampered).unwrap();
        }

        let errors = validate_tree(&g);
        assert!(errors.iter().any(|e| matches!(
            e,
            TreeError::DroppedNonGoals { node_id, .. } if node_id == "a"
        )));
    }

    #[test]
    fn a_wrong_depth_is_caught_because_the_cap_depends_on_it() {
        let mut g = tree();
        let mut tampered = load_frames(&g)["b"].clone();
        tampered.depth = 0;
        if let Some(node) = g.get_node_mut("b") {
            set_frame(node, &tampered).unwrap();
        }

        assert!(validate_tree(&g).contains(&TreeError::DepthMismatch {
            node_id: "b".into(),
            recorded: 0,
            actual: 2,
        }));
    }

    #[test]
    fn a_parent_cycle_is_caught_rather_than_hung_on() {
        // The driver walks parents to unwind; a cycle would spin it forever.
        let mut g = Graph::new();
        let mut x = Frame::root("x");
        x.parent = Some("y".into());
        x.depth = 1;
        let mut y = Frame::root("y");
        y.parent = Some("x".into());
        y.depth = 1;
        push(&mut g, "x", &x);
        push(&mut g, "y", &y);

        let errors = validate_tree(&g);
        assert!(errors
            .iter()
            .any(|e| matches!(e, TreeError::ParentCycle { .. })));
    }

    #[test]
    fn a_malformed_frame_is_reported_with_its_problem() {
        let mut g = Graph::new();
        let mut bad = Frame::root("g");
        bad.acceptance = vec![Acceptance {
            text: "claims to be runnable".into(),
            machine_checkable: true,
            check: None,
            last_result: None,
            evidence: None,
            baseline: None,
        }];
        push(&mut g, "bad", &bad);

        let errors = validate_tree(&g);
        assert!(errors.iter().any(|e| matches!(
            e,
            TreeError::InvalidFrame { node_id, .. } if node_id == "bad"
        )));
    }

    #[test]
    fn a_depth_beyond_the_cap_is_reported() {
        let mut g = Graph::new();
        let mut deep = Frame::root("g");
        deep.depth = MAX_DEPTH + 1;
        push(&mut g, "deep", &deep);

        assert!(!validate_tree(&g).is_empty());
    }

    #[test]
    fn validation_is_deterministic() {
        // Errors are surfaced to humans; an unstable order makes diffs noisy.
        let g = tree();
        assert_eq!(validate_tree(&g), validate_tree(&g));
    }
}
