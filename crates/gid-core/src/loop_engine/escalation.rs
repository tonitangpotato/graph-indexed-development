//! Escalation — how the loop engine asks a human when it cannot proceed alone
//! (ISS-069 design §5).
//!
//! # The single trigger
//!
//! Escalation happens for exactly one reason: decomposition could not produce
//! children whose acceptance criteria are all machine-checkable. That is not
//! an arbitrary policy — it falls out of the recursion itself. The base case
//! ("this can be decided by running something") and the boundary of what a
//! machine may decide alone are the same line. If it can be written as an
//! assertion it is an execution problem; if it cannot, it is a judgment call,
//! and judgment calls are what humans are for.
//!
//! # Why questions are structured
//!
//! An open question ("how should I handle this?") moves the entire cognitive
//! load onto the person. The point of the loop is to spend their attention
//! sparingly, so a question must arrive with options, with the downstream
//! consequence of each option, and with a recommendation. Answering then costs
//! seconds rather than minutes.
//!
//! # Answers become constraints
//!
//! Picking option A means option B was rejected — and that rejection has to
//! survive, or the next level down is free to reintroduce it. So a resolved
//! question writes the rejected option's content into the node's `non_goals`,
//! where inheritance carries it down the subtree.
//!
//! This is the mechanism that would have prevented a real 250-line detour: had
//! "no market calendar" been recorded as a non-goal at depth 1, the child that
//! proposed building one could not have inherited its way past it.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §5

use serde::{Deserialize, Serialize};

use super::{Frame, MAX_DEPTH};

/// Key under which a pending question lives in `Node.metadata`.
pub const AWAITING_KEY: &str = "awaiting_human";

/// Key under which a resolved decision is recorded.
pub const DECISION_KEY: &str = "human_decision";

/// Label of the escape-hatch option that is always offered.
///
/// Free-form answers cannot be turned into constraints automatically (there is
/// no rejected alternative to record), so this option is handled differently
/// on resolution — see [`Resolution::derived_non_goals`].
pub const OTHER_LABEL: &str = "C";

/// One choice offered to the human.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Option_ {
    /// Short label the human replies with: "A", "B", …
    pub label: String,
    /// What this option means.
    pub text: String,
    /// What decomposing under this option would produce.
    ///
    /// Required for named options: without knowing what each branch expands
    /// into, the human is choosing blind and the question is just noise
    /// wearing a structure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consequence: Option<String>,
}

impl Option_ {
    pub fn new(
        label: impl Into<String>,
        text: impl Into<String>,
        consequence: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            text: text.into(),
            consequence: Some(consequence.into()),
        }
    }

    /// The always-present escape hatch.
    pub fn other() -> Self {
        Self {
            label: OTHER_LABEL.to_string(),
            text: "Something else (please describe)".to_string(),
            consequence: None,
        }
    }

    fn is_other(&self) -> bool {
        self.label == OTHER_LABEL
    }
}

/// A question posed to the human at a semantic fork.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// Node that could not be decomposed.
    pub node_id: String,
    /// That node's goal, restated so the question stands alone.
    pub goal: String,
    /// Constraints already in force — the human should not have to re-derive
    /// what was already decided upstream.
    #[serde(default)]
    pub known_non_goals: Vec<String>,
    /// The specific ambiguity. Not "what should I do", but which judgment
    /// could not be mechanized.
    pub ambiguity: String,
    /// Choices, including the escape hatch.
    pub options: Vec<Option_>,
    /// Which label the engine would pick, and why.
    pub recommendation: Recommendation,
    /// Why the engine had to ask at all.
    pub reason: EscalationReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recommendation {
    pub label: String,
    pub rationale: String,
}

/// Why a node could not proceed without a human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationReason {
    /// Decomposition produced children that still need judgment.
    NotMachineCheckable,
    /// The depth guard tripped. This is a failure to report, not a base case:
    /// recursion is supposed to end when criteria become checkable, so hitting
    /// the cap means the decomposer kept answering "one more level".
    DepthCapReached,
    /// A construction leaf's checks all passed before it did any work, so
    /// they cannot tell its work done from its work skipped. Passing it would
    /// be a false green; the checks need rewriting, or the leaf needs to be
    /// declared verification-only, and both are a human's call.
    NonDiscriminatingChecks,
}

/// Problems that make a question unusable — checked before it is ever shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionError {
    /// Fewer than two real choices. A single option is not a decision.
    TooFewOptions { named: usize },
    /// A named option with no stated downstream effect.
    OptionMissingConsequence { label: String },
    /// No escape hatch: the engine's framing may simply be wrong, and the
    /// human needs a way to say so.
    MissingOtherOption,
    /// Recommends something that was not offered.
    RecommendationNotOffered { label: String },
    /// Recommends the escape hatch — an engine that cannot pick among its own
    /// options should not be asking this question yet.
    RecommendsOther,
    DuplicateLabel { label: String },
    EmptyAmbiguity,
}

impl std::fmt::Display for QuestionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooFewOptions { named } => {
                write!(f, "needs at least 2 named options, found {named}")
            }
            Self::OptionMissingConsequence { label } => {
                write!(f, "option {label} does not say what it would expand into")
            }
            Self::MissingOtherOption => write!(f, "no '{OTHER_LABEL}' escape hatch offered"),
            Self::RecommendationNotOffered { label } => {
                write!(f, "recommends {label}, which is not among the options")
            }
            Self::RecommendsOther => {
                write!(f, "recommends the escape hatch instead of a concrete option")
            }
            Self::DuplicateLabel { label } => write!(f, "duplicate option label {label}"),
            Self::EmptyAmbiguity => write!(f, "ambiguity is not stated"),
        }
    }
}

impl Question {
    /// Structural problems with this question.
    pub fn validate(&self) -> Vec<QuestionError> {
        let mut errs = Vec::new();

        if self.ambiguity.trim().is_empty() {
            errs.push(QuestionError::EmptyAmbiguity);
        }

        let mut seen: Vec<&str> = Vec::new();
        for o in &self.options {
            if seen.contains(&o.label.as_str()) {
                errs.push(QuestionError::DuplicateLabel {
                    label: o.label.clone(),
                });
            }
            seen.push(&o.label);
        }

        let named: Vec<&Option_> = self.options.iter().filter(|o| !o.is_other()).collect();
        if named.len() < 2 {
            errs.push(QuestionError::TooFewOptions { named: named.len() });
        }
        for o in &named {
            if o.consequence.as_ref().is_none_or(|c| c.trim().is_empty()) {
                errs.push(QuestionError::OptionMissingConsequence {
                    label: o.label.clone(),
                });
            }
        }

        if !self.options.iter().any(|o| o.is_other()) {
            errs.push(QuestionError::MissingOtherOption);
        }

        if self.recommendation.label == OTHER_LABEL {
            errs.push(QuestionError::RecommendsOther);
        } else if !self
            .options
            .iter()
            .any(|o| o.label == self.recommendation.label)
        {
            errs.push(QuestionError::RecommendationNotOffered {
                label: self.recommendation.label.clone(),
            });
        }

        errs
    }

    /// Render for a human. Plain text: this is read in a chat window, not a UI.
    pub fn render(&self) -> String {
        let mut out = format!("Node: {} — {}\n", self.node_id, self.goal);

        if !self.known_non_goals.is_empty() {
            out.push_str("Already ruled out:\n");
            for g in &self.known_non_goals {
                out.push_str(&format!("  - {g}\n"));
            }
        }

        out.push_str(&format!("\nCannot be decided mechanically:\n  {}\n\nOptions:\n", self.ambiguity));
        for o in &self.options {
            out.push_str(&format!("  {}) {}", o.label, o.text));
            if let Some(c) = &o.consequence {
                out.push_str(&format!("\n     → {c}"));
            }
            out.push('\n');
        }

        out.push_str(&format!(
            "\nRecommend {}: {}\n",
            self.recommendation.label, self.recommendation.rationale
        ));
        out
    }

    fn option(&self, label: &str) -> Option<&Option_> {
        self.options.iter().find(|o| o.label == label)
    }
}

/// A human's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    /// Chosen label.
    pub chosen: String,
    /// Free text, required when the escape hatch is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Resolution {
    pub fn choose(label: impl Into<String>) -> Self {
        Self {
            chosen: label.into(),
            note: None,
        }
    }

    pub fn other(note: impl Into<String>) -> Self {
        Self {
            chosen: OTHER_LABEL.to_string(),
            note: Some(note.into()),
        }
    }

    /// Non-goals implied by this answer.
    ///
    /// Choosing A rejects B, and that rejection becomes a constraint on the
    /// subtree. Only *named* options yield constraints: the escape hatch has
    /// no rejected alternative to record, so a free-form answer produces
    /// nothing here and the note has to be handled by the decomposer, which
    /// may propose candidate non-goals for the human to confirm later. It does
    /// not get to invent constraints on their behalf.
    pub fn derived_non_goals(&self, q: &Question) -> Vec<String> {
        if self.chosen == OTHER_LABEL {
            return Vec::new();
        }
        q.options
            .iter()
            .filter(|o| !o.is_other() && o.label != self.chosen)
            .map(|o| o.text.clone())
            .collect()
    }

    /// Whether this answer is usable for the question asked.
    pub fn validate_against(&self, q: &Question) -> Result<(), ResolutionError> {
        match q.option(&self.chosen) {
            None => Err(ResolutionError::UnknownOption {
                label: self.chosen.clone(),
            }),
            Some(o) if o.is_other() && self.note.as_ref().is_none_or(|n| n.trim().is_empty()) => {
                Err(ResolutionError::OtherWithoutNote)
            }
            Some(_) => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionError {
    UnknownOption { label: String },
    /// The escape hatch without an explanation leaves the engine exactly where
    /// it was — unable to decompose, and now without a recommendation either.
    OtherWithoutNote,
}

impl std::fmt::Display for ResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownOption { label } => write!(f, "option {label} was not offered"),
            Self::OtherWithoutNote => write!(f, "choosing '{OTHER_LABEL}' requires an explanation"),
        }
    }
}

/// Apply a resolution to a frame: record the rejected options as constraints.
///
/// Constraints are appended rather than replacing, and duplicates are skipped,
/// so applying the same resolution twice is harmless.
pub fn apply_resolution(frame: &mut Frame, q: &Question, r: &Resolution) -> Result<(), ResolutionError> {
    r.validate_against(q)?;
    for ng in r.derived_non_goals(q) {
        if !frame.non_goals.iter().any(|existing| existing.trim() == ng.trim()) {
            frame.non_goals.push(ng);
        }
    }
    Ok(())
}

/// Decide whether a frame must be escalated before any decomposition happens.
///
/// Returns `None` when the engine may proceed on its own.
pub fn escalation_needed(frame: &Frame) -> Option<EscalationReason> {
    if frame.depth >= MAX_DEPTH && !frame.is_leaf() {
        return Some(EscalationReason::DepthCapReached);
    }
    None
}

/// Whether a set of proposed children is good enough to accept without asking.
///
/// A decomposition is acceptable when every child is either an executable leaf
/// or can itself be decomposed further. The failing shape is a child that is
/// neither: not machine-checkable, and already at the depth cap, so there is
/// nowhere left to push the judgment.
pub fn decomposition_is_sufficient(children: &[Frame]) -> bool {
    !children.is_empty()
        && children
            .iter()
            .all(|c| c.is_leaf() || c.depth < MAX_DEPTH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_engine::Acceptance;

    fn question() -> Question {
        Question {
            node_id: "iss-083".into(),
            goal: "agent knows what time it is".into(),
            known_non_goals: vec!["no per-message timestamps".into()],
            ambiguity: "how far should \"compare against reality\" go?".into(),
            options: vec![
                Option_::new(
                    "A",
                    "Supply an accurate clock; leave inference to the model",
                    "one leaf: render a self-state block",
                ),
                Option_::new(
                    "B",
                    "Build a market calendar module",
                    "three leaves: session rules, holiday table, annual upkeep",
                ),
                Option_::other(),
            ],
            recommendation: Recommendation {
                label: "A".into(),
                rationale: "the model already knows markets close on Friday".into(),
            },
            reason: EscalationReason::NotMachineCheckable,
        }
    }

    // ── question shape ───────────────────────────────────────────────────

    #[test]
    fn a_well_formed_question_validates() {
        assert!(question().validate().is_empty());
    }

    #[test]
    fn one_named_option_is_not_a_decision() {
        let mut q = question();
        q.options.retain(|o| o.label != "B");
        assert!(q
            .validate()
            .contains(&QuestionError::TooFewOptions { named: 1 }));
    }

    #[test]
    fn a_named_option_must_say_what_it_expands_into() {
        // Without this the human is choosing blind, and the structure is
        // decoration rather than help.
        let mut q = question();
        q.options[1].consequence = None;
        assert!(q.validate().contains(&QuestionError::OptionMissingConsequence {
            label: "B".into()
        }));
    }

    #[test]
    fn blank_consequence_counts_as_missing() {
        let mut q = question();
        q.options[1].consequence = Some("   ".into());
        assert_eq!(q.validate().len(), 1);
    }

    #[test]
    fn an_escape_hatch_is_mandatory() {
        // The engine's framing may be wrong; the human needs to be able to
        // reject the question itself.
        let mut q = question();
        q.options.retain(|o| o.label != OTHER_LABEL);
        assert!(q.validate().contains(&QuestionError::MissingOtherOption));
    }

    #[test]
    fn recommending_the_escape_hatch_is_rejected() {
        let mut q = question();
        q.recommendation.label = OTHER_LABEL.into();
        assert!(q.validate().contains(&QuestionError::RecommendsOther));
    }

    #[test]
    fn recommending_an_unoffered_option_is_rejected() {
        let mut q = question();
        q.recommendation.label = "Z".into();
        assert!(q
            .validate()
            .contains(&QuestionError::RecommendationNotOffered { label: "Z".into() }));
    }

    #[test]
    fn duplicate_labels_are_rejected() {
        let mut q = question();
        q.options[1].label = "A".into();
        assert!(q
            .validate()
            .contains(&QuestionError::DuplicateLabel { label: "A".into() }));
    }

    #[test]
    fn the_ambiguity_must_be_stated() {
        let mut q = question();
        q.ambiguity = "  ".into();
        assert!(q.validate().contains(&QuestionError::EmptyAmbiguity));
    }

    // ── rendering ────────────────────────────────────────────────────────

    #[test]
    fn rendering_carries_everything_needed_to_answer() {
        let out = question().render();
        assert!(out.contains("agent knows what time it is"));
        assert!(out.contains("no per-message timestamps"), "prior constraints must be visible");
        assert!(out.contains("A)") && out.contains("B)") && out.contains("C)"));
        assert!(out.contains("three leaves"), "consequences must be visible");
        assert!(out.contains("Recommend A"));
    }

    // ── resolution → constraints ─────────────────────────────────────────

    #[test]
    fn choosing_a_turns_b_into_a_constraint() {
        // The whole point: had this existed, the 250-line detour could not
        // have been inherited past.
        let q = question();
        let ngs = Resolution::choose("A").derived_non_goals(&q);
        assert_eq!(ngs, vec!["Build a market calendar module".to_string()]);
    }

    #[test]
    fn the_escape_hatch_yields_no_automatic_constraints() {
        // A free-form answer has no rejected alternative to record. Inventing
        // one would put words in the human's mouth.
        let q = question();
        assert!(Resolution::other("do something else entirely")
            .derived_non_goals(&q)
            .is_empty());
    }

    #[test]
    fn constraints_from_an_answer_are_inherited_downward() {
        let q = question();
        let mut frame = Frame::root("agent knows what time it is");
        apply_resolution(&mut frame, &q, &Resolution::choose("A")).unwrap();

        let child = Frame::child_of(&frame, "root", "render the block");
        assert!(child
            .non_goals
            .contains(&"Build a market calendar module".to_string()));
    }

    #[test]
    fn applying_the_same_resolution_twice_is_harmless() {
        let q = question();
        let mut frame = Frame::root("g");
        apply_resolution(&mut frame, &q, &Resolution::choose("A")).unwrap();
        apply_resolution(&mut frame, &q, &Resolution::choose("A")).unwrap();
        assert_eq!(frame.non_goals.len(), 1);
    }

    #[test]
    fn existing_constraints_are_preserved() {
        let q = question();
        let mut frame = Frame::root("g");
        frame.non_goals.push("no new dependencies".into());
        apply_resolution(&mut frame, &q, &Resolution::choose("A")).unwrap();
        assert_eq!(frame.non_goals.len(), 2);
    }

    #[test]
    fn an_unoffered_answer_is_refused() {
        let q = question();
        let mut frame = Frame::root("g");
        let err = apply_resolution(&mut frame, &q, &Resolution::choose("Z")).unwrap_err();
        assert_eq!(err, ResolutionError::UnknownOption { label: "Z".into() });
        assert!(frame.non_goals.is_empty(), "a refused answer must change nothing");
    }

    #[test]
    fn the_escape_hatch_requires_an_explanation() {
        let q = question();
        let bare = Resolution {
            chosen: OTHER_LABEL.into(),
            note: None,
        };
        assert_eq!(
            bare.validate_against(&q).unwrap_err(),
            ResolutionError::OtherWithoutNote
        );
    }

    // ── when to escalate ─────────────────────────────────────────────────

    #[test]
    fn a_shallow_frame_does_not_escalate_on_its_own() {
        assert!(escalation_needed(&Frame::root("g")).is_none());
    }

    #[test]
    fn hitting_the_depth_cap_escalates_rather_than_terminating() {
        // The cap is a guard, not a base case: reaching it means the
        // decomposer kept deferring, which is a thing to report.
        let mut f = Frame::root("g");
        f.depth = MAX_DEPTH;
        assert_eq!(
            escalation_needed(&f),
            Some(EscalationReason::DepthCapReached)
        );
    }

    #[test]
    fn a_leaf_at_the_cap_is_fine() {
        let mut f = Frame::root("g");
        f.depth = MAX_DEPTH;
        f.acceptance = vec![Acceptance::machine("t", "cargo test")];
        assert!(escalation_needed(&f).is_none());
    }

    // ── judging a proposed decomposition ─────────────────────────────────

    #[test]
    fn all_leaf_children_are_sufficient() {
        let mut c = Frame::root("c");
        c.depth = 1;
        c.acceptance = vec![Acceptance::machine("t", "cargo test")];
        assert!(decomposition_is_sufficient(&[c]));
    }

    #[test]
    fn a_non_leaf_child_with_room_left_is_sufficient() {
        // It is allowed not to bottom out in one step — that is what the next
        // round of decomposition is for.
        let mut c = Frame::root("c");
        c.depth = 2;
        assert!(decomposition_is_sufficient(&[c]));
    }

    #[test]
    fn a_non_leaf_child_at_the_cap_is_insufficient() {
        // Nowhere left to push the judgment: this is the shape that has to be
        // escalated instead of accepted.
        let mut c = Frame::root("c");
        c.depth = MAX_DEPTH;
        assert!(!decomposition_is_sufficient(&[c]));
    }

    #[test]
    fn an_empty_decomposition_is_insufficient() {
        assert!(!decomposition_is_sufficient(&[]));
    }

    #[test]
    fn one_bad_child_spoils_the_decomposition() {
        let mut good = Frame::root("good");
        good.depth = 1;
        good.acceptance = vec![Acceptance::machine("t", "cargo test")];
        let mut bad = Frame::root("bad");
        bad.depth = MAX_DEPTH;
        assert!(!decomposition_is_sufficient(&[good, bad]));
    }
}
