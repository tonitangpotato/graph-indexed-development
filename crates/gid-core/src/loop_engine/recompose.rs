//! Recomposition — deciding whether a parent's goal actually holds once every
//! child reports done (ISS-069 design §4.2).
//!
//! # The failure this exists to catch
//!
//! Decomposition can be locally sensible at every step and wrong in aggregate.
//! A real example: "let the agent know what time it is" was split into a data
//! layer, an elapsed-time layer, and a market-calendar module. Each branch was
//! defensible on its own; together they were three times the work actually
//! wanted. Every leaf would have passed its own checks.
//!
//! Green leaves therefore prove nothing about the parent. Recomposition is the
//! only place where a bad split becomes visible, because it is the only place
//! that looks back at the parent's goal after the children are finished.
//!
//! # Why the model is not trusted to answer alone
//!
//! Asking a model "did we achieve the goal?" invites it to agree with itself.
//! The countermeasure, borrowed from engram's two-stage intent classifier, is
//! not a more authoritative judge — it is **hard signals with veto power**:
//!
//! 1. A mechanical stage runs first and can fail on its own. If some acceptance
//!    criterion has no passing result, that settles it; the model is never
//!    asked.
//! 2. When the model *is* asked and says "achieved", its answer is checked
//!    against those same signals. Disagreement is a mismatch, and a mismatch
//!    discards the model's answer rather than the evidence.
//! 3. Every failure mode — timeout, error, mismatch — collapses to "not
//!    achieved". engram's classifier falls back to its heuristic guess because
//!    returning *something* is the point there; here the conservative default
//!    is refusal, because letting an unachieved parent through propagates the
//!    error up the tree, while one extra round of checking costs a cycle.
//!
//! # Context isolation
//!
//! The verifier is given the parent's goal, its non-goals, its acceptance
//! criteria and a summary of child outcomes — and nothing else. In particular
//! it does not see the execution transcript. An executor shown its own work
//! will defend it.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §4.2

use serde::{Deserialize, Serialize};

use super::{Acceptance, Evidence, Frame};

/// How a recomposition verdict was reached.
///
/// Kept on the verdict so that outcomes remain distinguishable after the fact:
/// a mismatch and a timeout both mean "not achieved", but only one of them
/// says the model disagreed with the evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// Mechanical stage failed; no model call was made.
    MechanicalFail,
    /// Mechanical stage passed and the model concurred.
    LlmConfirmed,
    /// The model said achieved while a criterion had no passing result.
    LlmMismatch,
    /// The model said not achieved.
    LlmRejected,
    /// The model did not answer in time.
    LlmTimeout,
    /// The model call failed.
    LlmError,
}

impl Method {
    /// Whether this method represents the model contradicting hard evidence.
    ///
    /// Worth counting separately: a rising mismatch rate means the verifier
    /// prompt has drifted away from what the criteria actually assert.
    pub fn is_mismatch(self) -> bool {
        matches!(self, Self::LlmMismatch)
    }
}

/// The outcome of recomposing one parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub achieved: bool,
    pub method: Method,
    /// Acceptance criteria lacking a passing result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet: Vec<String>,
    /// What the parent still needs, in the verifier's words. Only meaningful
    /// when the model was consulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<String>,
}

impl Verdict {
    fn refused(method: Method, unmet: Vec<String>, gap: Option<String>) -> Self {
        Self {
            achieved: false,
            method,
            unmet,
            gap,
        }
    }
}

/// What the verifier is allowed to see.
///
/// Deliberately narrow. Adding the execution transcript here would let the
/// party that did the work argue for it.
///
/// Evidence (ISS-088) does not breach that: the line is between **what a
/// command prints when the engine runs it at verification time** and **what
/// any model said at any time**. The former is a fact about the world after
/// the work finished; the latter is testimony. Only the former gets in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifierInput {
    pub goal: String,
    pub non_goals: Vec<String>,
    /// Criteria as stated, with whether each currently has a passing result.
    pub criteria: Vec<CriterionStatus>,
    /// One line per child: what it set out to do and how it ended.
    pub child_summaries: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriterionStatus {
    pub text: String,
    pub passing: bool,
    /// What a read-only probe reported about this criterion at verification
    /// time (ISS-088). `Evidence::None` when the criterion declared no probe.
    #[serde(default = "no_evidence")]
    pub evidence: Evidence,
}

fn no_evidence() -> Evidence {
    Evidence::None
}

/// What the verifier answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifierAnswer {
    pub achieved: bool,
    /// Required when `achieved` is false — a refusal without a stated gap
    /// gives the driver nothing to act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<String>,
}

/// Why a verifier call did not produce an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifierError {
    Timeout,
    Failed(String),
}

/// The pluggable second stage.
///
/// Implementations must be bounded in their own latency; the driver treats a
/// slow verifier as a refusal rather than waiting indefinitely.
pub trait Verifier {
    fn verify(&self, input: &VerifierInput) -> Result<VerifierAnswer, VerifierError>;
}

/// Machine-checkable criteria with no passing result recorded.
///
/// Only mechanical criteria are judged here. A criterion marked as needing
/// judgment has no command to run and so can never carry a passing result —
/// counting it as unmet would make every parent with a judgment criterion fail
/// mechanically, and the model would never be consulted at all. Those criteria
/// are the model's to assess.
pub(super) fn unmet_criteria(acceptance: &[Acceptance]) -> Vec<String> {
    acceptance
        .iter()
        .filter(|a| a.machine_checkable && !a.has_pass())
        .map(|a| a.text.clone())
        .collect()
}

/// Build the verifier's view of a parent.
///
/// `evidence` maps criterion index to what a probe reported (ISS-088).
/// Criteria keep deriving their text and pass state from the frame here —
/// the same single reading that [`unmet_criteria`] uses — so evidence is
/// merged in rather than replacing a status list built elsewhere.
pub fn verifier_input(
    frame: &Frame,
    child_summaries: Vec<String>,
    evidence: &[(usize, Evidence)],
) -> VerifierInput {
    VerifierInput {
        goal: frame.goal.clone(),
        non_goals: frame.non_goals.clone(),
        criteria: frame
            .acceptance
            .iter()
            .enumerate()
            .map(|(i, a)| CriterionStatus {
                text: a.text.clone(),
                passing: a.has_pass(),
                evidence: evidence
                    .iter()
                    .find(|(idx, _)| *idx == i)
                    .map(|(_, e)| e.clone())
                    .unwrap_or(Evidence::None),
            })
            .collect(),
        child_summaries,
    }
}

/// Decide whether a parent's goal holds.
///
/// Runs the mechanical stage, then consults `verifier` only if that stage is
/// clean. Never returns `achieved: true` unless both agree.
pub fn recompose<V: Verifier>(
    frame: &Frame,
    child_summaries: Vec<String>,
    evidence: &[(usize, Evidence)],
    verifier: &V,
) -> Verdict {
    // Stage 1 — mechanical. Decidable without asking anyone, and able to
    // refuse on its own.
    let unmet = unmet_criteria(&frame.acceptance);
    if !unmet.is_empty() {
        return Verdict::refused(Method::MechanicalFail, unmet, None);
    }

    // A parent with no criteria at all has nothing to verify against. Treating
    // that as success would let unverifiable goals through on the grounds that
    // there was nothing to check.
    if frame.acceptance.is_empty() {
        return Verdict::refused(
            Method::MechanicalFail,
            vec!["parent has no acceptance criteria".to_string()],
            None,
        );
    }

    // Stage 2 — the model. Criteria pass individually; whether they add up is
    // the question that cannot be mechanized.
    let input = verifier_input(frame, child_summaries, evidence);
    match verifier.verify(&input) {
        Ok(answer) if answer.achieved => {
            // Cross-check. The mechanical stage already passed, so a mismatch
            // here means the model contradicted evidence it was shown — which
            // is exactly the shape of an over-agreeable verifier.
            let recheck = unmet_criteria(&frame.acceptance);
            if recheck.is_empty() {
                Verdict {
                    achieved: true,
                    method: Method::LlmConfirmed,
                    unmet: Vec::new(),
                    gap: None,
                }
            } else {
                Verdict::refused(Method::LlmMismatch, recheck, answer.gap)
            }
        }
        Ok(answer) => Verdict::refused(Method::LlmRejected, Vec::new(), answer.gap),
        Err(VerifierError::Timeout) => Verdict::refused(Method::LlmTimeout, Vec::new(), None),
        Err(VerifierError::Failed(msg)) => {
            Verdict::refused(Method::LlmError, Vec::new(), Some(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_engine::CheckResult;
    use std::cell::Cell;

    fn passing(text: &str) -> Acceptance {
        let mut a = Acceptance::machine(text, "cargo test");
        a.last_result = Some(CheckResult::Pass);
        a
    }

    fn failing(text: &str) -> Acceptance {
        let mut a = Acceptance::machine(text, "cargo test");
        a.last_result = Some(CheckResult::Fail);
        a
    }

    fn parent_with(acceptance: Vec<Acceptance>) -> Frame {
        Frame {
            goal: "agent knows what time it is".into(),
            non_goals: vec!["no market calendar".into()],
            acceptance,
            ..Default::default()
        }
    }

    /// A verifier with a fixed answer that records whether it was consulted.
    struct Stub {
        answer: Result<VerifierAnswer, VerifierError>,
        calls: Cell<usize>,
    }

    impl Stub {
        fn says(achieved: bool, gap: Option<&str>) -> Self {
            Self {
                answer: Ok(VerifierAnswer {
                    achieved,
                    gap: gap.map(str::to_string),
                }),
                calls: Cell::new(0),
            }
        }

        fn fails(err: VerifierError) -> Self {
            Self {
                answer: Err(err),
                calls: Cell::new(0),
            }
        }
    }

    impl Verifier for Stub {
        fn verify(&self, _input: &VerifierInput) -> Result<VerifierAnswer, VerifierError> {
            self.calls.set(self.calls.get() + 1);
            self.answer.clone()
        }
    }

    // ── mechanical stage ─────────────────────────────────────────────────

    #[test]
    fn an_unmet_criterion_settles_it_without_asking() {
        let frame = parent_with(vec![passing("a"), failing("b")]);
        let v = Stub::says(true, None);

        let verdict = recompose(&frame, vec![], &[], &v);

        assert!(!verdict.achieved);
        assert_eq!(verdict.method, Method::MechanicalFail);
        assert_eq!(verdict.unmet, vec!["b".to_string()]);
        assert_eq!(v.calls.get(), 0, "the model must not be consulted");
    }

    #[test]
    fn a_criterion_that_was_never_run_counts_as_unmet() {
        // Absence of a result is not evidence of success.
        let frame = parent_with(vec![passing("a"), Acceptance::machine("b", "cargo test")]);
        let verdict = recompose(&frame, vec![], &[], &Stub::says(true, None));

        assert!(!verdict.achieved);
        assert_eq!(verdict.unmet, vec!["b".to_string()]);
    }

    #[test]
    fn a_parent_with_no_criteria_cannot_be_achieved() {
        // Otherwise "nothing to check" would read as "nothing wrong".
        let frame = parent_with(vec![]);
        let v = Stub::says(true, None);

        let verdict = recompose(&frame, vec![], &[], &v);

        assert!(!verdict.achieved);
        assert_eq!(verdict.method, Method::MechanicalFail);
        assert_eq!(v.calls.get(), 0);
    }

    // ── model stage ──────────────────────────────────────────────────────

    #[test]
    fn both_stages_agreeing_is_the_only_route_to_achieved() {
        let frame = parent_with(vec![passing("a"), passing("b")]);
        let v = Stub::says(true, None);

        let verdict = recompose(&frame, vec!["child a: done".into()], &[], &v);

        assert!(verdict.achieved);
        assert_eq!(verdict.method, Method::LlmConfirmed);
        assert_eq!(v.calls.get(), 1);
    }

    #[test]
    fn the_model_may_refuse_even_when_every_criterion_passes() {
        // The case recomposition exists for: parts all green, whole not built.
        // "each component works but nothing is wired together" is invisible to
        // per-criterion checks.
        let frame = parent_with(vec![passing("a"), passing("b")]);
        let v = Stub::says(false, Some("the pieces are never wired together"));

        let verdict = recompose(&frame, vec![], &[], &v);

        assert!(!verdict.achieved);
        assert_eq!(verdict.method, Method::LlmRejected);
        assert_eq!(verdict.gap.as_deref(), Some("the pieces are never wired together"));
    }

    // ── failure modes all collapse to refusal ────────────────────────────

    #[test]
    fn a_timeout_is_a_refusal_not_a_pass() {
        let frame = parent_with(vec![passing("a")]);
        let verdict = recompose(&frame, vec![], &[], &Stub::fails(VerifierError::Timeout));

        assert!(!verdict.achieved);
        assert_eq!(verdict.method, Method::LlmTimeout);
    }

    #[test]
    fn a_verifier_error_is_a_refusal_and_keeps_the_message() {
        let frame = parent_with(vec![passing("a")]);
        let verdict = recompose(
            &frame,
            vec![],
            &[],
            &Stub::fails(VerifierError::Failed("no credentials".into())),
        );

        assert!(!verdict.achieved);
        assert_eq!(verdict.method, Method::LlmError);
        assert_eq!(verdict.gap.as_deref(), Some("no credentials"));
    }

    #[test]
    fn every_failure_mode_defaults_to_not_achieved() {
        // Conservative by design: letting an unachieved parent through
        // propagates the error upward, whereas an extra round costs a cycle.
        let frame = parent_with(vec![passing("a")]);

        for method in [
            recompose(&frame, vec![], &[], &Stub::fails(VerifierError::Timeout)),
            recompose(
                &frame,
                vec![],
                &[],
                &Stub::fails(VerifierError::Failed("x".into())),
            ),
            recompose(&frame, vec![], &[], &Stub::says(false, Some("gap"))),
        ] {
            assert!(!method.achieved);
        }
    }

    // ── context isolation ────────────────────────────────────────────────

    #[test]
    fn the_verifier_sees_the_goal_constraints_and_criteria() {
        let frame = parent_with(vec![passing("a")]);
        let input = verifier_input(&frame, vec!["child: done".into()], &[]);

        assert_eq!(input.goal, "agent knows what time it is");
        assert_eq!(input.non_goals, vec!["no market calendar".to_string()]);
        assert_eq!(input.criteria.len(), 1);
        assert!(input.criteria[0].passing);
        assert_eq!(input.child_summaries, vec!["child: done".to_string()]);
    }

    #[test]
    fn criterion_status_reflects_actual_results() {
        let frame = parent_with(vec![passing("done one"), failing("not this one")]);
        let input = verifier_input(&frame, vec![], &[]);

        assert!(input.criteria[0].passing);
        assert!(!input.criteria[1].passing);
    }

    // ── method labelling ─────────────────────────────────────────────────

    #[test]
    fn only_mismatch_is_labelled_a_mismatch() {
        // Mismatch rate is the signal that the verifier prompt has drifted
        // from what the criteria assert, so it must stay distinguishable from
        // ordinary refusals.
        assert!(Method::LlmMismatch.is_mismatch());
        for m in [
            Method::MechanicalFail,
            Method::LlmConfirmed,
            Method::LlmRejected,
            Method::LlmTimeout,
            Method::LlmError,
        ] {
            assert!(!m.is_mismatch());
        }
    }

    // ── the motivating case ──────────────────────────────────────────────

    #[test]
    fn over_delivery_is_not_recompositions_job_to_catch() {
        // The 250-line detour achieved its goal — it just did three times the
        // work asked for. Recomposition answers "was the goal met", so it
        // says yes here, correctly. Over-delivery is caught by non-goal
        // inheritance instead. This test pins the division of labour so the
        // two gates do not get conflated again.
        let frame = parent_with(vec![passing("the agent reports the correct time")]);
        let verdict = recompose(
            &frame,
            vec!["built a clock, an elapsed-time layer, and a market calendar".into()],
            &[],
            &Stub::says(true, None),
        );

        assert!(
            verdict.achieved,
            "the goal was met; catching the excess is the non-goal gate's job"
        );
    }
}
