//! Loop engine — the gid graph as a recursion stack (ISS-069).
//!
//! # What this is
//!
//! LLMs decompose goals natively; what they lack is a *stack*. Their working
//! context does not pop, silently loses frames under compaction, and cannot
//! reliably tell you which frame it is in. This module supplies the missing
//! structure: every recursion frame is a graph node, so the stack survives
//! session restarts, context compaction, and model switches.
//!
//! This file implements step 1 of the design: the frame data model and the
//! *mechanical* half of non-goal inheritance. No LLM is involved here, by
//! construction — everything in this module is decidable.
//!
//! # Non-goal inheritance is two layers, and this is only one of them
//!
//! The mechanical layer asserts `child.non_goals ⊇ parent.non_goals`. That
//! catches a child *dropping* a constraint, and nothing else. It does **not**
//! catch a child whose own goal violates an inherited non-goal — parent says
//! "no market calendar", child adds the goal "implement NYSE session logic",
//! and the superset assertion passes cleanly because the list was inherited
//! intact.
//!
//! That second failure is semantic and needs an LLM check with hard-signal
//! override (design §4.1, layer 2). The distinction matters: the mechanical
//! layer is necessary, not sufficient, and an early draft of the design got
//! this wrong by claiming the superset assertion made the problem go away.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §1, §4.1

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::graph::Node;

pub mod driver;
pub mod escalation;
pub mod persist;
pub mod provisional;
pub mod recompose;
pub mod run;
pub use driver::{next_step, Step, StuckNode, StuckReport};
pub use persist::{load_frames, validate_tree, TreeError};
pub use provisional::{
    dismissal_log, provisional_child, settle, SettleError, Settlement,
};
pub use run::{
    Decomposer, Decomposition, DecomposeError, Engine, ExecuteError, LeafExecutor, Outcome,
    MAX_LEAF_ATTEMPTS,
};
pub use recompose::{
    recompose, CriterionStatus, Method as RecomposeMethod, Verdict, Verifier, VerifierAnswer,
    VerifierError, VerifierInput,
};
pub use escalation::{
    apply_resolution, decomposition_is_sufficient, escalation_needed, EscalationReason,
    Question, QuestionError, Recommendation, Resolution, ResolutionError,
};

/// Key under which the loop frame lives in `Node.metadata`.
///
/// The frame is stored inside the existing metadata map rather than as new
/// struct fields, so the graph schema is unchanged and older graphs remain
/// readable.
pub const LOOP_KEY: &str = "loop";

/// Recursion depth cap (design Q2).
///
/// This is a guard, not the termination condition. Recursion normally stops
/// when a node's acceptance criteria become machine-checkable; the cap only
/// exists to stop an LLM that keeps answering "decompose one more level".
/// Hitting it is an error to report, not a successful base case.
pub const MAX_DEPTH: u32 = 5;

/// One acceptance criterion attached to a frame.
///
/// Criteria are a list rather than a single blob because recomposition has to
/// point at *which* criterion lacks a passing result (design §4.2, stage 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Acceptance {
    /// Human-readable statement of what must hold.
    pub text: String,
    /// Whether this criterion can be decided by running something.
    ///
    /// This flag is what makes a node a leaf: recursion terminates when every
    /// criterion on a node is machine-checkable.
    #[serde(default)]
    pub machine_checkable: bool,
    /// The command or assertion that decides it. Required when
    /// `machine_checkable` is true — see [`Frame::validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Outcome of the last run, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result: Option<CheckResult>,
    /// A read-only command whose OUTPUT informs the verifier's judgment of
    /// this criterion (ISS-088).
    ///
    /// Meaningful only on judgment criteria: a machine-checkable criterion is
    /// decided by `check`'s exit status and needs no narrative. Run by the
    /// engine at recomposition time, freshly, under the same measure-only
    /// discipline as seam checks — so what the verifier reads is what the
    /// world says now, not what the party that did the work claims it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// What this check said **before the leaf did any work** — measured once,
    /// at the start of the leaf's first execution, and never overwritten.
    ///
    /// A check that already passed then cannot tell whether this leaf did its
    /// job: it would pass whether or not the work happened. See
    /// [`Frame::verifies_only`] for the one kind of leaf where that is fine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<CheckResult>,
}

/// What a criterion's evidence probe produced, as shown to the verifier.
///
/// A typed value rather than a sentinel string: the consumer of this is a
/// prompt renderer in another crate, and "parse the magic prefix" is a
/// contract that rots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Evidence {
    /// No probe was declared for this criterion.
    None,
    /// A probe was declared but produced nothing usable — the executor has no
    /// probe capability, or the command failed or timed out. The reason is
    /// carried through to the verifier: not knowing is itself information,
    /// and hiding the attempt would let a silent failure read as "no question
    /// was asked".
    Unavailable(String),
    /// Captured output, tail-capped at [`EVIDENCE_CAP`].
    Output(String),
}

/// Largest evidence output shown to the verifier, in characters.
///
/// Lives here so both the engine and any executor implementation agree. The
/// **tail** is kept when output exceeds it: a probe answering a question
/// ("is it tracked?", "what did the run record?") puts the answer at the end
/// far more often than at the start.
pub const EVIDENCE_CAP: usize = 2_000;

impl Acceptance {
    /// A criterion that can be decided by running `check`.
    pub fn machine(text: impl Into<String>, check: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            machine_checkable: true,
            check: Some(check.into()),
            last_result: None,
            evidence: None,
            baseline: None,
        }
    }

    /// A criterion that still requires judgment — the node is not a leaf.
    pub fn judgment(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            machine_checkable: false,
            check: None,
            last_result: None,
            evidence: None,
            baseline: None,
        }
    }

    /// A judgment criterion whose assessment needs a fact about the world:
    /// `probe` is run read-only at verification time and its output shown to
    /// the verifier (ISS-088).
    pub fn judgment_with_evidence(
        text: impl Into<String>,
        probe: impl Into<String>,
    ) -> Self {
        Self {
            evidence: Some(probe.into()),
            ..Self::judgment(text)
        }
    }

    /// Whether this criterion currently has a passing result recorded.
    ///
    /// Used by recomposition's mechanical stage: "does every criterion have a
    /// pass?" is decidable without asking anyone.
    pub fn has_pass(&self) -> bool {
        matches!(self.last_result, Some(CheckResult::Pass))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckResult {
    Pass,
    Fail,
}

/// A recursion frame stored on a node.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Frame {
    /// The goal in one sentence, as stated (or as decomposed from a parent).
    pub goal: String,
    /// Constraints this subtree must not violate. Inherited downward: a child
    /// must carry every non-goal of its parent (see [`check_inheritance`]).
    #[serde(default)]
    pub non_goals: Vec<String>,
    /// What must hold for this frame to be considered achieved.
    #[serde(default)]
    pub acceptance: Vec<Acceptance>,
    /// Distance from the root goal. Root is 0.
    #[serde(default)]
    pub depth: u32,
    /// Parent node id. `None` only for the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Speculative node: written to the graph but **not executable**.
    ///
    /// Provisional frames exist so the shape of the work is visible without
    /// committing to it. They are deliberately invisible to the driver's ready
    /// queue — a speculative node that can be picked up is just an
    /// unreviewed decision, which is how a 250-line detour got built once
    /// already (design §3).
    #[serde(default)]
    pub provisional: bool,
    /// Why a provisional frame was rejected. Set when it is dismissed.
    ///
    /// Worth keeping: "we considered X and did not do it because Y" is exactly
    /// the kind of context a repository cannot hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_reason: Option<String>,
    /// Whether `acceptance` was authored by a decomposer model rather than a
    /// human (ISS-087).
    ///
    /// Decides what a re-decomposition may do: model-authored seam criteria
    /// described the *previous* split and are replaced along with it, while
    /// authored criteria are facts the model must not overwrite. Absence (the
    /// serde default) means authored — the conservative reading for frames
    /// from older graphs.
    #[serde(default)]
    pub seam_criteria_from_model: bool,
    /// The leaf only confirms that something already holds ("no dependency
    /// was added") and changes nothing.
    ///
    /// Such a leaf may legitimately pass with checks that held before it ran.
    /// Every other leaf is construction: it exists to change the world, so at
    /// least one of its checks must have failed before its work — otherwise
    /// the checks cannot tell work done from work skipped, and "passed" would
    /// be a false green.
    #[serde(default)]
    pub verifies_only: bool,
}

impl Frame {
    /// A root frame at depth 0.
    pub fn root(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            ..Default::default()
        }
    }

    /// A child frame: inherits the parent's non-goals and sits one level down.
    ///
    /// Inheritance is applied here rather than left to the caller so that the
    /// common path cannot forget it. [`check_inheritance`] then verifies the
    /// invariant held, catching frames built by other means (deserialized from
    /// an older graph, hand-edited, produced by an LLM).
    pub fn child_of(parent: &Frame, parent_id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            non_goals: parent.non_goals.clone(),
            acceptance: Vec::new(),
            depth: parent.depth + 1,
            parent: Some(parent_id.into()),
            provisional: false,
            dismissed_reason: None,
            seam_criteria_from_model: false,
            verifies_only: false,
        }
    }

    /// Whether every acceptance criterion can be decided mechanically.
    ///
    /// This is the recursion's base case: a frame that answers `true` is a
    /// leaf and may be executed. A frame that answers `false` must either be
    /// decomposed further or escalated to a human (design §5).
    ///
    /// An empty criteria list answers `false` — a frame with nothing to check
    /// cannot be verified, so treating it as executable would let unverifiable
    /// work through.
    pub fn is_leaf(&self) -> bool {
        !self.acceptance.is_empty() && self.acceptance.iter().all(|a| a.machine_checkable)
    }

    /// Whether the driver may pick this frame up.
    ///
    /// Provisional frames are excluded regardless of how well-formed they are.
    pub fn is_executable(&self) -> bool {
        !self.provisional && self.is_leaf()
    }

    /// Structural problems that make a frame unusable.
    pub fn validate(&self) -> Vec<FrameError> {
        let mut errs = Vec::new();
        if self.goal.trim().is_empty() {
            errs.push(FrameError::EmptyGoal);
        }
        if self.depth > MAX_DEPTH {
            errs.push(FrameError::DepthExceeded {
                depth: self.depth,
                max: MAX_DEPTH,
            });
        }
        for (i, a) in self.acceptance.iter().enumerate() {
            if a.machine_checkable && a.check.as_ref().is_none_or(|c| c.trim().is_empty()) {
                errs.push(FrameError::MachineCheckableWithoutCheck {
                    index: i,
                    text: a.text.clone(),
                });
            }
        }
        if self.dismissed_reason.is_some() && !self.provisional {
            errs.push(FrameError::DismissedButNotProvisional);
        }
        errs
    }
}

/// Ways a frame can be structurally invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    EmptyGoal,
    DepthExceeded { depth: u32, max: u32 },
    /// Claims to be machine-checkable but carries nothing to run — the most
    /// dangerous shape, because it would be treated as an executable leaf.
    MachineCheckableWithoutCheck { index: usize, text: String },
    DismissedButNotProvisional,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyGoal => write!(f, "frame has an empty goal"),
            Self::DepthExceeded { depth, max } => {
                write!(f, "depth {depth} exceeds cap {max}")
            }
            Self::MachineCheckableWithoutCheck { index, text } => write!(
                f,
                "acceptance[{index}] ({text:?}) is marked machine_checkable but has no check"
            ),
            Self::DismissedButNotProvisional => {
                write!(f, "dismissed_reason set on a non-provisional frame")
            }
        }
    }
}

/// Result of the mechanical half of non-goal inheritance.
///
/// Named `Mechanical` to keep the reader honest about what it proves: the
/// child kept every constraint on paper. Whether the child's *goal* respects
/// those constraints is a separate, semantic question (design §4.1, layer 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MechanicalInheritance {
    Ok,
    /// Constraints present on the parent that the child failed to carry.
    Dropped(Vec<String>),
}

impl MechanicalInheritance {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Assert `child.non_goals ⊇ parent.non_goals`.
///
/// Comparison is on trimmed text: whitespace differences are formatting, not
/// intent, and treating them as dropped constraints would make the check
/// noisy enough to be ignored. Case is *not* normalized — non-goals are
/// free text and case can carry meaning (an identifier, a proper noun).
///
/// Returns the dropped constraints rather than a bool so the caller can tell
/// the user which one went missing.
pub fn check_inheritance(parent: &Frame, child: &Frame) -> MechanicalInheritance {
    let carried: Vec<&str> = child.non_goals.iter().map(|s| s.trim()).collect();
    let dropped: Vec<String> = parent
        .non_goals
        .iter()
        .filter(|p| !carried.contains(&p.trim()))
        .cloned()
        .collect();

    if dropped.is_empty() {
        MechanicalInheritance::Ok
    } else {
        MechanicalInheritance::Dropped(dropped)
    }
}

/// Read a frame off a node, if it has one.
pub fn frame_of(node: &Node) -> Option<Frame> {
    node.metadata
        .get(LOOP_KEY)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// Write a frame onto a node's metadata.
pub fn set_frame(node: &mut Node, frame: &Frame) -> Result<(), serde_json::Error> {
    let value = serde_json::to_value(frame)?;
    node.metadata.insert(LOOP_KEY.to_string(), value);
    Ok(())
}

/// Frames for every node that carries one, keyed by node id.
pub fn frames_in(nodes: &[Node]) -> HashMap<String, Frame> {
    nodes
        .iter()
        .filter_map(|n| frame_of(n).map(|f| (n.id.clone(), f)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent_frame() -> Frame {
        Frame {
            goal: "agent knows what time it is".into(),
            non_goals: vec![
                "no market calendar".into(),
                "no per-message timestamps".into(),
            ],
            ..Default::default()
        }
    }

    // ── inheritance: the mechanical layer ────────────────────────────────

    #[test]
    fn child_of_carries_parent_non_goals() {
        let parent = parent_frame();
        let child = Frame::child_of(&parent, "root", "render a self-state block");
        assert_eq!(child.non_goals, parent.non_goals);
        assert!(check_inheritance(&parent, &child).is_ok());
    }

    #[test]
    fn dropping_a_non_goal_is_reported_by_name() {
        let parent = parent_frame();
        let mut child = Frame::child_of(&parent, "root", "child");
        child.non_goals.retain(|g| g != "no market calendar");

        match check_inheritance(&parent, &child) {
            MechanicalInheritance::Dropped(lost) => {
                assert_eq!(lost, vec!["no market calendar".to_string()]);
            }
            other => panic!("expected the dropped constraint to be named, got {other:?}"),
        }
    }

    #[test]
    fn child_may_add_its_own_non_goals() {
        // Inheritance is a superset requirement, not equality: a child is free
        // to constrain itself further.
        let parent = parent_frame();
        let mut child = Frame::child_of(&parent, "root", "child");
        child.non_goals.push("no new dependencies".into());
        assert!(check_inheritance(&parent, &child).is_ok());
    }

    #[test]
    fn whitespace_differences_are_not_dropped_constraints() {
        let parent = parent_frame();
        let mut child = Frame::child_of(&parent, "root", "child");
        child.non_goals[0] = "  no market calendar  ".into();
        assert!(check_inheritance(&parent, &child).is_ok());
    }

    #[test]
    fn a_child_with_no_constraints_drops_all_of_them() {
        let parent = parent_frame();
        let mut child = Frame::child_of(&parent, "root", "child");
        child.non_goals.clear();

        match check_inheritance(&parent, &child) {
            MechanicalInheritance::Dropped(lost) => assert_eq!(lost.len(), 2),
            other => panic!("expected 2 dropped, got {other:?}"),
        }
    }

    #[test]
    fn mechanical_layer_does_not_catch_a_goal_that_violates_an_inherited_non_goal() {
        // The documented blind spot (design §4.1). The parent forbids a market
        // calendar; the child's goal is to build one. The list was inherited
        // intact, so this layer passes — and must, because deciding it needs
        // semantics. This test exists so nobody later mistakes the mechanical
        // check for sufficient.
        let parent = parent_frame();
        let child = Frame::child_of(&parent, "root", "implement NYSE session open/close logic");

        assert!(
            check_inheritance(&parent, &child).is_ok(),
            "mechanical inheritance passes here by design; catching this is layer 2's job"
        );
    }

    // ── leaf / executability ─────────────────────────────────────────────

    #[test]
    fn all_criteria_machine_checkable_makes_a_leaf() {
        let mut f = Frame::root("g");
        f.acceptance = vec![
            Acceptance::machine("self state block renders", "cargo test self_state"),
            Acceptance::machine("no clippy warnings", "cargo clippy -- -D warnings"),
        ];
        assert!(f.is_leaf());
        assert!(f.is_executable());
    }

    #[test]
    fn one_judgment_criterion_is_enough_to_block_leafhood() {
        let mut f = Frame::root("g");
        f.acceptance = vec![
            Acceptance::machine("tests pass", "cargo test"),
            Acceptance::judgment("the design feels coherent"),
        ];
        assert!(!f.is_leaf(), "a single unverifiable criterion must force further decomposition");
    }

    #[test]
    fn a_frame_with_no_criteria_is_not_a_leaf() {
        // Otherwise "nothing to check" would read as "nothing left to do".
        let f = Frame::root("g");
        assert!(!f.is_leaf());
        assert!(!f.is_executable());
    }

    #[test]
    fn provisional_frames_are_never_executable() {
        let mut f = Frame::root("g");
        f.acceptance = vec![Acceptance::machine("t", "cargo test")];
        f.provisional = true;

        assert!(f.is_leaf(), "provisional says nothing about how well-formed it is");
        assert!(
            !f.is_executable(),
            "a speculative node the driver can pick up is an unreviewed decision"
        );
    }

    // ── validation ───────────────────────────────────────────────────────

    #[test]
    fn machine_checkable_without_a_check_is_rejected() {
        let mut f = Frame::root("g");
        f.acceptance = vec![Acceptance {
            text: "it works".into(),
            machine_checkable: true,
            check: None,
            last_result: None,
            evidence: None,
            baseline: None,
        }];
        assert!(matches!(
            f.validate().as_slice(),
            [FrameError::MachineCheckableWithoutCheck { index: 0, .. }]
        ));
    }

    #[test]
    fn blank_check_string_counts_as_missing() {
        let mut f = Frame::root("g");
        f.acceptance = vec![Acceptance {
            text: "it works".into(),
            machine_checkable: true,
            check: Some("   ".into()),
            last_result: None,
            evidence: None,
            baseline: None,
        }];
        assert_eq!(f.validate().len(), 1);
    }

    #[test]
    fn depth_beyond_the_cap_is_an_error_not_a_base_case() {
        let mut f = Frame::root("g");
        f.depth = MAX_DEPTH + 1;
        assert!(matches!(
            f.validate().as_slice(),
            [FrameError::DepthExceeded { .. }]
        ));
    }

    #[test]
    fn empty_goal_is_rejected() {
        let f = Frame::root("   ");
        assert_eq!(f.validate(), vec![FrameError::EmptyGoal]);
    }

    #[test]
    fn dismissed_reason_requires_provisional() {
        let mut f = Frame::root("g");
        f.dismissed_reason = Some("superseded".into());
        assert_eq!(f.validate(), vec![FrameError::DismissedButNotProvisional]);
    }

    #[test]
    fn a_well_formed_frame_has_no_errors() {
        let mut f = Frame::root("g");
        f.acceptance = vec![Acceptance::machine("t", "cargo test")];
        assert!(f.validate().is_empty());
    }

    // ── depth ────────────────────────────────────────────────────────────

    #[test]
    fn depth_increments_down_the_chain() {
        let root = Frame::root("root goal");
        let a = Frame::child_of(&root, "root", "a");
        let b = Frame::child_of(&a, "a", "b");
        assert_eq!((root.depth, a.depth, b.depth), (0, 1, 2));
        assert_eq!(b.parent.as_deref(), Some("a"));
    }

    // ── node round-trip ──────────────────────────────────────────────────

    #[test]
    fn frame_round_trips_through_node_metadata() {
        let mut node = Node::new("n1", "some task");
        let mut frame = parent_frame();
        frame.acceptance = vec![Acceptance::machine("t", "cargo test")];

        set_frame(&mut node, &frame).unwrap();
        assert_eq!(frame_of(&node).unwrap(), frame);
    }

    #[test]
    fn a_node_without_a_frame_reads_as_none() {
        // Graphs predating the loop engine must stay readable.
        let node = Node::new("n1", "plain old task");
        assert!(frame_of(&node).is_none());
    }

    #[test]
    fn unrelated_metadata_survives_writing_a_frame() {
        let mut node = Node::new("n1", "t");
        node.metadata
            .insert("design_ref".into(), serde_json::json!("3.2"));
        set_frame(&mut node, &Frame::root("g")).unwrap();

        assert_eq!(
            node.metadata.get("design_ref"),
            Some(&serde_json::json!("3.2"))
        );
        assert!(frame_of(&node).is_some());
    }

    #[test]
    fn frames_in_picks_out_only_framed_nodes() {
        let mut framed = Node::new("a", "framed");
        set_frame(&mut framed, &Frame::root("g")).unwrap();
        let plain = Node::new("b", "plain");

        let found = frames_in(&[framed, plain]);
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("a"));
    }

    // ── acceptance results ───────────────────────────────────────────────

    #[test]
    fn has_pass_is_true_only_for_a_recorded_pass() {
        let mut a = Acceptance::machine("t", "cargo test");
        assert!(!a.has_pass(), "unrun criteria have not passed");

        a.last_result = Some(CheckResult::Fail);
        assert!(!a.has_pass());

        a.last_result = Some(CheckResult::Pass);
        assert!(a.has_pass());
    }
}
