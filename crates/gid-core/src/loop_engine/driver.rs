//! The driver — walks the frame tree, executes leaves, unwinds to parents
//! (ISS-069 design §2).
//!
//! # What this schedules
//!
//! One step at a time, never a whole plan. Each call to [`next_step`] inspects
//! the graph as it stands and returns the single next thing to do. State lives
//! entirely in the graph, so a crash between steps costs nothing: the next run
//! reads the same nodes and reaches the same conclusion.
//!
//! That is the point of putting the stack in the graph rather than in a
//! process — a driver with in-memory state is a stack that dies with the
//! process, which is the failure this whole design exists to avoid.
//!
//! # Ordering
//!
//! The scheduler is deliberately biased toward *finishing* over *starting*:
//!
//! 1. Unwind completed subtrees first (recomposition)
//! 2. Then execute ready leaves
//! 3. Only then decompose something new
//!
//! Depth-first, in other words. Breadth-first would open many frontiers at
//! once and finish none of them, and every open frontier is unverified work
//! that a later recomposition still has to account for.
//!
//! # Deadlock
//!
//! When nothing is ready, nothing is expandable, and blocked nodes remain, the
//! driver stops and reports rather than spinning. Silent spinning would look
//! like progress; a stuck report is at least honest about where it stopped.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §2, §3, §5.2

use crate::graph::{Graph, Node, NodeStatus};

use super::escalation::{escalation_needed, EscalationReason};
use super::{frame_of, Frame};

/// What the driver should do next.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Run this leaf's work, then its acceptance checks.
    Execute { node_id: String },
    /// Every child is done — decide whether the parent's goal actually holds.
    ///
    /// Children passing individually does not establish that the parent's goal
    /// was met; that gap is the only place a bad decomposition becomes
    /// visible.
    Recompose { node_id: String },
    /// Not yet a leaf and not yet expanded — break it down.
    Decompose { node_id: String },
    /// Speculative siblings must be settled before their parent can be
    /// recomposed, or the two mechanisms describe the same missing work twice.
    SettleProvisional {
        parent_id: String,
        node_ids: Vec<String>,
    },
    /// A judgment call the engine may not make alone.
    AskHuman {
        node_id: String,
        reason: EscalationReason,
    },
    /// Everything reachable is finished.
    Done,
    /// Nothing can move. Carries the reason for each stuck node.
    Stuck { report: StuckReport },
}

/// Why the driver could not continue.
#[derive(Debug, Clone, PartialEq)]
pub struct StuckReport {
    pub blocked: Vec<StuckNode>,
    pub awaiting_human: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StuckNode {
    pub node_id: String,
    pub goal: String,
    /// Last recorded reason, if the executor left one.
    pub reason: Option<String>,
}

impl StuckReport {
    pub fn is_empty(&self) -> bool {
        self.blocked.is_empty() && self.awaiting_human.is_empty()
    }

    /// Plain-text summary for a human deciding what to unblock.
    pub fn render(&self) -> String {
        let mut out = String::from("Loop stopped — nothing can proceed.\n");
        if !self.blocked.is_empty() {
            out.push_str("\nBlocked:\n");
            for n in &self.blocked {
                out.push_str(&format!("  {} — {}\n", n.node_id, n.goal));
                if let Some(r) = &n.reason {
                    out.push_str(&format!("      {r}\n"));
                }
            }
        }
        if !self.awaiting_human.is_empty() {
            out.push_str("\nWaiting on an answer:\n");
            for id in &self.awaiting_human {
                out.push_str(&format!("  {id}\n"));
            }
        }
        out
    }
}

/// A node paired with its frame — only nodes carrying frames participate.
struct Framed<'a> {
    node: &'a Node,
    frame: Frame,
}

fn framed_nodes(graph: &Graph) -> Vec<Framed<'_>> {
    graph
        .nodes
        .iter()
        .filter_map(|node| frame_of(node).map(|frame| Framed { node, frame }))
        .collect()
}

fn children_of<'a>(all: &'a [Framed<'a>], parent_id: &str) -> Vec<&'a Framed<'a>> {
    all.iter()
        .filter(|f| f.frame.parent.as_deref() == Some(parent_id))
        .collect()
}

fn is_open(status: &NodeStatus) -> bool {
    matches!(status, NodeStatus::Todo | NodeStatus::InProgress)
}

/// Decide the next step.
///
/// Pure: reads the graph, returns an intent. Applying that intent (running a
/// command, calling a model, writing status back) is the caller's job. Keeping
/// the decision separate from the effects is what makes the schedule testable
/// without a runtime.
pub fn next_step(graph: &Graph) -> Step {
    let all = framed_nodes(graph);
    if all.is_empty() {
        return Step::Done;
    }

    // 1. Depth cap and other pre-decomposition escalations.
    for f in &all {
        if is_open(&f.node.status) && !f.frame.provisional {
            if let Some(reason) = escalation_needed(&f.frame) {
                return Step::AskHuman {
                    node_id: f.node.id.clone(),
                    reason,
                };
            }
        }
    }

    // 2. Unwind finished subtrees before opening new ones.
    //
    // Deepest first: an inner parent must settle before an outer one, or the
    // outer recomposition would judge a subtree that is still moving.
    let mut settled: Vec<&Framed> = all
        .iter()
        .filter(|f| is_open(&f.node.status) && !f.frame.provisional)
        .filter(|f| {
            let kids = children_of(&all, &f.node.id);
            let committed: Vec<_> = kids.iter().filter(|k| !k.frame.provisional).collect();
            // `all()` is vacuously true over an empty set, so requiring at
            // least one committed child matters: without it, a parent whose
            // children are all still speculative would read as finished the
            // moment it was split.
            !committed.is_empty()
                && committed
                    .iter()
                    .all(|k| k.node.status == NodeStatus::Done)
        })
        .collect();
    settled.sort_by_key(|f| std::cmp::Reverse(f.frame.depth));

    if let Some(parent) = settled.first() {
        // Provisional siblings first: an unsettled speculative node may be
        // exactly the gap recomposition would otherwise report.
        let pending: Vec<String> = children_of(&all, &parent.node.id)
            .iter()
            .filter(|k| k.frame.provisional && k.frame.dismissed_reason.is_none())
            .map(|k| k.node.id.clone())
            .collect();

        if !pending.is_empty() {
            return Step::SettleProvisional {
                parent_id: parent.node.id.clone(),
                node_ids: pending,
            };
        }
        return Step::Recompose {
            node_id: parent.node.id.clone(),
        };
    }

    // 3. Execute a ready leaf. Deepest first, same reasoning as above.
    let mut leaves: Vec<&Framed> = all
        .iter()
        .filter(|f| is_open(&f.node.status) && f.frame.is_executable())
        .filter(|f| children_of(&all, &f.node.id).is_empty())
        .collect();
    leaves.sort_by_key(|f| std::cmp::Reverse(f.frame.depth));

    if let Some(leaf) = leaves.first() {
        return Step::Execute {
            node_id: leaf.node.id.clone(),
        };
    }

    // 4. Decompose. Shallowest first — a shallow unexpanded node is a whole
    //    unexplored branch, and leaving it while diving elsewhere hides scope.
    let mut expandable: Vec<&Framed> = all
        .iter()
        .filter(|f| is_open(&f.node.status) && !f.frame.provisional && !f.frame.is_leaf())
        .filter(|f| children_of(&all, &f.node.id).is_empty())
        .collect();
    expandable.sort_by_key(|f| f.frame.depth);

    if let Some(target) = expandable.first() {
        return Step::Decompose {
            node_id: target.node.id.clone(),
        };
    }

    // 5. Nothing moved. Either finished, or stuck.
    let report = stuck_report(&all);
    if report.is_empty() {
        Step::Done
    } else {
        Step::Stuck { report }
    }
}

fn stuck_report(all: &[Framed<'_>]) -> StuckReport {
    let mut blocked = Vec::new();
    let mut awaiting = Vec::new();

    for f in all {
        match &f.node.status {
            NodeStatus::Blocked | NodeStatus::Failed => blocked.push(StuckNode {
                node_id: f.node.id.clone(),
                goal: f.frame.goal.clone(),
                reason: f
                    .node
                    .metadata
                    .get("block_reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            }),
            NodeStatus::NeedsResolution => awaiting.push(f.node.id.clone()),
            _ => {}
        }
    }

    StuckReport {
        blocked,
        awaiting_human: awaiting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_engine::{set_frame, Acceptance, MAX_DEPTH};

    fn leaf_frame(parent: Option<&str>, depth: u32) -> Frame {
        Frame {
            goal: "do a thing".into(),
            acceptance: vec![Acceptance::machine("t", "cargo test")],
            depth,
            parent: parent.map(str::to_string),
            ..Default::default()
        }
    }

    fn branch_frame(parent: Option<&str>, depth: u32) -> Frame {
        Frame {
            goal: "achieve something broad".into(),
            depth,
            parent: parent.map(str::to_string),
            ..Default::default()
        }
    }

    fn push(graph: &mut Graph, id: &str, frame: &Frame, status: NodeStatus) {
        let mut node = Node::new(id, id);
        node.status = status;
        set_frame(&mut node, frame).unwrap();
        graph.add_node(node);
    }

    // ── empty / trivial ──────────────────────────────────────────────────

    #[test]
    fn a_graph_with_no_frames_is_done() {
        assert_eq!(next_step(&Graph::new()), Step::Done);
    }

    #[test]
    fn unframed_nodes_are_ignored() {
        let mut g = Graph::new();
        g.add_node(Node::new("plain", "not part of the loop"));
        assert_eq!(next_step(&g), Step::Done);
    }

    // ── decomposition ────────────────────────────────────────────────────

    #[test]
    fn an_unexpanded_branch_is_decomposed() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        assert_eq!(
            next_step(&g),
            Step::Decompose {
                node_id: "root".into()
            }
        );
    }

    #[test]
    fn decomposition_starts_at_the_shallowest_branch() {
        // A shallow unexpanded node is an entire unexplored branch; diving
        // elsewhere first would hide how much work is really left.
        let mut g = Graph::new();
        push(&mut g, "deep", &branch_frame(Some("root"), 3), NodeStatus::Todo);
        push(&mut g, "shallow", &branch_frame(None, 1), NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Decompose {
                node_id: "shallow".into()
            }
        );
    }

    #[test]
    fn provisional_branches_are_not_decomposed() {
        let mut g = Graph::new();
        let mut f = branch_frame(None, 0);
        f.provisional = true;
        push(&mut g, "spec", &f, NodeStatus::Todo);
        assert_eq!(next_step(&g), Step::Done);
    }

    // ── execution ────────────────────────────────────────────────────────

    #[test]
    fn a_ready_leaf_is_executed() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf_frame(None, 0), NodeStatus::Todo);
        assert_eq!(
            next_step(&g),
            Step::Execute {
                node_id: "leaf".into()
            }
        );
    }

    #[test]
    fn execution_goes_depth_first() {
        // Finishing beats starting: a shallow leaf can wait, a deep one is
        // closer to letting its parent settle.
        let mut g = Graph::new();
        push(&mut g, "shallow", &leaf_frame(None, 1), NodeStatus::Todo);
        push(&mut g, "deep", &leaf_frame(Some("x"), 3), NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Execute {
                node_id: "deep".into()
            }
        );
    }

    #[test]
    fn provisional_leaves_are_never_executed() {
        // The whole reason provisional exists: a speculative node the driver
        // can pick up is an unreviewed decision.
        let mut g = Graph::new();
        let mut f = leaf_frame(None, 0);
        f.provisional = true;
        push(&mut g, "spec", &f, NodeStatus::Todo);
        assert_eq!(next_step(&g), Step::Done);
    }

    #[test]
    fn done_leaves_are_not_re_executed() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf_frame(None, 0), NodeStatus::Done);
        assert_eq!(next_step(&g), Step::Done);
    }

    // ── recomposition ────────────────────────────────────────────────────

    #[test]
    fn a_parent_whose_children_are_all_done_is_recomposed() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);
        push(&mut g, "b", &leaf_frame(Some("root"), 1), NodeStatus::Done);

        assert_eq!(
            next_step(&g),
            Step::Recompose {
                node_id: "root".into()
            }
        );
    }

    #[test]
    fn recomposition_waits_for_every_child() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);
        push(&mut g, "b", &leaf_frame(Some("root"), 1), NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Execute {
                node_id: "b".into()
            }
        );
    }

    #[test]
    fn recomposition_beats_starting_new_work() {
        // Settle what is finished before opening another frontier.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);
        push(&mut g, "other", &leaf_frame(None, 0), NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Recompose {
                node_id: "root".into()
            }
        );
    }

    #[test]
    fn the_innermost_finished_parent_settles_first() {
        // An outer recomposition must not judge a subtree that is still moving.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "mid", &branch_frame(Some("root"), 1), NodeStatus::Todo);
        push(&mut g, "leaf", &leaf_frame(Some("mid"), 2), NodeStatus::Done);

        assert_eq!(
            next_step(&g),
            Step::Recompose {
                node_id: "mid".into()
            }
        );
    }

    #[test]
    fn a_pending_provisional_sibling_defers_recomposition() {
        // Otherwise the unsettled speculative node and the recomposition gap
        // report describe the same missing work twice.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);

        let mut spec = leaf_frame(Some("root"), 1);
        spec.provisional = true;
        push(&mut g, "maybe", &spec, NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::SettleProvisional {
                parent_id: "root".into(),
                node_ids: vec!["maybe".into()],
            }
        );
    }

    #[test]
    fn a_parent_whose_children_are_all_provisional_does_not_recompose_early() {
        // `all()` is vacuously true over an empty set, so a parent whose only
        // children are provisional would look "finished" the moment it was
        // split — before any real work existed.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);

        let mut spec = leaf_frame(Some("root"), 1);
        spec.provisional = true;
        spec.dismissed_reason = Some("dropped".into());
        push(&mut g, "only", &spec, NodeStatus::Todo);

        assert!(
            !matches!(next_step(&g), Step::Recompose { .. }),
            "a parent with no committed children has nothing to recompose"
        );
    }

    #[test]
    fn a_dismissed_provisional_no_longer_defers() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);

        let mut spec = leaf_frame(Some("root"), 1);
        spec.provisional = true;
        spec.dismissed_reason = Some("covered by a".into());
        push(&mut g, "maybe", &spec, NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Recompose {
                node_id: "root".into()
            }
        );
    }

    #[test]
    fn provisional_children_do_not_hold_up_completion() {
        // They are not committed work, so they cannot count as unfinished
        // children — only as siblings to settle.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Done);

        let mut spec = leaf_frame(Some("root"), 1);
        spec.provisional = true;
        spec.dismissed_reason = Some("not needed".into());
        push(&mut g, "spec", &spec, NodeStatus::Todo);

        assert!(matches!(next_step(&g), Step::Recompose { .. }));
    }

    // ── escalation ───────────────────────────────────────────────────────

    #[test]
    fn a_non_leaf_at_the_depth_cap_asks_a_human() {
        // The cap is a guard: reaching it means the decomposer kept deferring.
        let mut g = Graph::new();
        push(
            &mut g,
            "deep",
            &branch_frame(Some("x"), MAX_DEPTH),
            NodeStatus::Todo,
        );

        assert_eq!(
            next_step(&g),
            Step::AskHuman {
                node_id: "deep".into(),
                reason: EscalationReason::DepthCapReached,
            }
        );
    }

    #[test]
    fn escalation_outranks_available_work() {
        // A question that is already answerable should be surfaced before the
        // engine buries it under more output.
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf_frame(None, 0), NodeStatus::Todo);
        push(
            &mut g,
            "deep",
            &branch_frame(Some("x"), MAX_DEPTH),
            NodeStatus::Todo,
        );

        assert!(matches!(next_step(&g), Step::AskHuman { .. }));
    }

    // ── stuck ────────────────────────────────────────────────────────────

    #[test]
    fn a_blocked_node_with_nothing_else_to_do_stops_the_loop() {
        let mut g = Graph::new();
        let mut node = Node::new("bad", "bad");
        node.status = NodeStatus::Blocked;
        node.metadata
            .insert("block_reason".into(), serde_json::json!("check failed 3x"));
        set_frame(&mut node, &leaf_frame(None, 0)).unwrap();
        g.add_node(node);

        match next_step(&g) {
            Step::Stuck { report } => {
                assert_eq!(report.blocked.len(), 1);
                assert_eq!(report.blocked[0].reason.as_deref(), Some("check failed 3x"));
            }
            other => panic!("expected Stuck, got {other:?}"),
        }
    }

    #[test]
    fn work_elsewhere_takes_priority_over_reporting_stuck() {
        // A blocked branch must not stall unrelated branches.
        let mut g = Graph::new();
        let mut blocked = Node::new("bad", "bad");
        blocked.status = NodeStatus::Blocked;
        set_frame(&mut blocked, &leaf_frame(None, 0)).unwrap();
        g.add_node(blocked);
        push(&mut g, "good", &leaf_frame(None, 0), NodeStatus::Todo);

        assert_eq!(
            next_step(&g),
            Step::Execute {
                node_id: "good".into()
            }
        );
    }

    #[test]
    fn a_node_awaiting_an_answer_is_reported_separately() {
        let mut g = Graph::new();
        let mut node = Node::new("q", "q");
        node.status = NodeStatus::NeedsResolution;
        set_frame(&mut node, &branch_frame(None, 0)).unwrap();
        g.add_node(node);

        match next_step(&g) {
            Step::Stuck { report } => {
                assert_eq!(report.awaiting_human, vec!["q".to_string()]);
                assert!(report.blocked.is_empty());
            }
            other => panic!("expected Stuck, got {other:?}"),
        }
    }

    #[test]
    fn the_stuck_report_names_the_goal_not_just_the_id() {
        let mut g = Graph::new();
        let mut node = Node::new("bad", "bad");
        node.status = NodeStatus::Failed;
        let mut f = leaf_frame(None, 0);
        f.goal = "make the parser accept trailing commas".into();
        set_frame(&mut node, &f).unwrap();
        g.add_node(node);

        match next_step(&g) {
            Step::Stuck { report } => {
                let text = report.render();
                assert!(text.contains("make the parser accept trailing commas"));
            }
            other => panic!("expected Stuck, got {other:?}"),
        }
    }

    // ── full walk ────────────────────────────────────────────────────────

    #[test]
    fn a_two_level_tree_walks_execute_then_recompose_then_done() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Todo);
        push(&mut g, "b", &leaf_frame(Some("root"), 1), NodeStatus::Todo);

        // Two leaves, in some order.
        let Step::Execute { node_id: first } = next_step(&g) else {
            panic!("expected a leaf to run first");
        };
        g.update_status(&first, NodeStatus::Done);

        let Step::Execute { node_id: second } = next_step(&g) else {
            panic!("expected the other leaf to run");
        };
        assert_ne!(first, second);
        g.update_status(&second, NodeStatus::Done);

        // Both done → settle the parent.
        assert_eq!(
            next_step(&g),
            Step::Recompose {
                node_id: "root".into()
            }
        );
        g.update_status("root", NodeStatus::Done);

        assert_eq!(next_step(&g), Step::Done);
    }

    #[test]
    fn the_schedule_survives_being_recomputed_from_scratch() {
        // The driver holds no memory between steps — that is what makes a
        // crash recoverable. Same graph in, same decision out.
        let mut g = Graph::new();
        push(&mut g, "root", &branch_frame(None, 0), NodeStatus::Todo);
        push(&mut g, "a", &leaf_frame(Some("root"), 1), NodeStatus::Todo);

        let first = next_step(&g);
        let again = next_step(&g);
        assert_eq!(first, again);
    }
}
