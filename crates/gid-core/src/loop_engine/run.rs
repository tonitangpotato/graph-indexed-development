//! The run loop — turning scheduling decisions into actual work
//! (ISS-069 design §2).
//!
//! [`next_step`](super::next_step) decides *what* to do next; this module does
//! it. The split is deliberate: scheduling stays a pure function of the graph
//! and can be tested without a model, a filesystem, or a runtime, while
//! everything that can fail against the outside world lives behind the three
//! traits below.
//!
//! # The three seams
//!
//! - [`Decomposer`] — breaks a goal into children. Needs a model.
//! - [`LeafExecutor`] — does a leaf's work and reports whether its checks pass.
//!   Needs a shell, an agent, a build system.
//! - [`Verifier`](super::Verifier) — judges whether a parent's goal holds.
//!   Needs a model, and deliberately gets a narrow view (see `recompose`).
//!
//! # Every step persists
//!
//! State lives in the graph, and the graph is written after each step rather
//! than at the end. A crash mid-run costs the step in flight, nothing more:
//! the next run reads the same nodes and reaches the same decision. This is
//! the property that makes the stack survive session restarts — the reason it
//! lives in a graph and not in a process.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §2, §4, §5

use crate::graph::{Graph, Node, NodeStatus};

use super::escalation::{decomposition_is_sufficient, EscalationReason, Question};
use super::provisional::{is_pending, settle, Settlement};
use super::recompose::{recompose, unmet_criteria, Verdict, Verifier};
use super::{
    frame_of, next_step, set_frame, Acceptance, CheckResult, Evidence, Frame, Step, StuckReport,
    EVIDENCE_CAP,
};

/// How many times a leaf may fail its checks before it is set aside.
///
/// A leaf that fails repeatedly is not usually a leaf that needs one more
/// attempt — it is a sign the decomposition put the wrong work here. The cap
/// stops the loop from burning turns on it. Per design Q3 the loop does *not*
/// then rewrite the decomposition on its own: an engine that reshapes work
/// after failing to do it is an engine lowering its own bar.
pub const MAX_LEAF_ATTEMPTS: u32 = 3;

/// Metadata key holding a leaf's failed-attempt count.
const ATTEMPTS_KEY: &str = "loop_attempts";

/// Metadata key holding why a node was set aside.
const BLOCK_REASON_KEY: &str = "block_reason";

/// Breaks a goal into children.
pub trait Decomposer {
    /// Propose children for `frame`.
    ///
    /// Implementations must give every child the parent's non-goals — use
    /// [`Frame::child_of`](super::Frame::child_of), which does it — and may
    /// mark some children provisional when their necessity is not yet certain.
    ///
    /// Returning an ambiguity instead of children is a valid answer, and the
    /// loop treats it as such: some judgments are not the engine's to make.
    fn decompose(&self, frame: &Frame) -> Result<Decomposition, DecomposeError>;
}

/// What a decomposer produced.
#[derive(Debug, Clone, PartialEq)]
pub enum Decomposition {
    /// Children, ready to insert, plus how the parent's own goal is checked
    /// once they are all done.
    Children {
        children: Vec<Frame>,
        /// The seam conditions (ISS-087): what must hold *of the parent* after
        /// every child succeeds — integration between the pieces, ordering,
        /// nothing left over. Judgment-type criteria are expected here; if all
        /// of these were machine-checkable the node would have been a leaf.
        ///
        /// Empty is legitimate only when the parent already carries acceptance
        /// criteria (pre-seeded by a human or a resolved escalation);
        /// otherwise `run_decompose` treats it as an insufficient
        /// decomposition, because a parent with no criteria can never be
        /// recomposed — the guard in recompose.rs refuses it by design.
        parent_acceptance: Vec<Acceptance>,
    },
    /// The goal cannot be split without a judgment call.
    NeedsHuman(Question),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecomposeError {
    Timeout,
    Failed(String),
}

/// Does a leaf's work and reports whether its acceptance checks pass.
pub trait LeafExecutor {
    /// Execute `frame`, then run its checks.
    ///
    /// The returned vector must be parallel to `frame.acceptance`. Returning a
    /// different length is treated as a failed attempt rather than a partial
    /// result — a mismatched report cannot be attributed to specific criteria,
    /// and guessing the alignment would record results against the wrong ones.
    fn execute(&self, node_id: &str, frame: &Frame) -> Result<Vec<CheckResult>, ExecuteError>;

    /// Run the frame's checks **without doing any work to make them true**.
    ///
    /// Recomposition uses this to test a parent's seam criteria (ISS-087).
    /// Verification must observe, not act: an executor that changed the world
    /// here would be a judge fixing the match it referees, and the results it
    /// then reports would certify its own interference rather than the
    /// children's work.
    ///
    /// The default delegates to [`execute`](Self::execute), which is correct
    /// for any implementation that is already measurement-only (a shell
    /// runner of check commands, a test double). Implementations that *act*
    /// in `execute` — agentic executors — must override this with their
    /// measurement half.
    fn measure(&self, node_id: &str, frame: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
        self.execute(node_id, frame)
    }

    /// Measure a leaf's checks **before any work on it** — the baseline that
    /// shows whether its checks can tell work done from work skipped.
    ///
    /// Same discipline as [`measure`](Self::measure) (observe, never act), and
    /// that is the default. A separate method only so a test double can tell
    /// the two calls apart.
    fn baseline(&self, node_id: &str, frame: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
        self.measure(node_id, frame)
    }

    /// Run a read-only command and capture its output as evidence for the
    /// verifier (ISS-088).
    ///
    /// This is engine-side measurement, not the worker's account: it runs at
    /// verification time, after the work is done, and reports what the world
    /// prints now. Implementations must observe only — a probe that changed
    /// anything would be manufacturing the evidence it reports.
    ///
    /// Lives on this trait rather than a separate capability because
    /// [`Engine`] holds exactly one executor; threading a second object
    /// through `Engine<D, E, V>` would break every consumer, where a
    /// defaulted method breaks none.
    ///
    /// The default has no probe capability and says so. Returning `None`
    /// makes the engine report the evidence as unavailable, which the
    /// verifier sees — a probe that silently vanished would let "nobody
    /// asked" and "asked and got nothing" look identical.
    fn probe(&self, node_id: &str, command: &str) -> Option<String> {
        let _ = (node_id, command);
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteError {
    Timeout,
    Failed(String),
}

/// What one iteration of the loop did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Executed {
        node_id: String,
        passed: bool,
    },
    Decomposed {
        node_id: String,
        children: Vec<String>,
    },
    Recomposed {
        node_id: String,
        verdict: Verdict,
    },
    SettledProvisional {
        parent_id: String,
        confirmed: Vec<String>,
        dismissed: Vec<String>,
    },
    /// A question for the human. The loop stops here; there is nothing useful
    /// to do while the answer is outstanding.
    NeedsHuman {
        node_id: String,
        question: Option<Question>,
        reason: EscalationReason,
    },
    /// A leaf exhausted its attempts and was set aside.
    LeafBlocked {
        node_id: String,
        attempts: u32,
        reason: String,
    },
    Done,
    Stuck(StuckReport),
}

impl Outcome {
    /// Whether the loop should stop after this outcome.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done | Self::Stuck(_) | Self::NeedsHuman { .. }
        )
    }
}

/// The three seams, bundled.
pub struct Engine<D, E, V> {
    pub decomposer: D,
    pub executor: E,
    pub verifier: V,
}

impl<D: Decomposer, E: LeafExecutor, V: Verifier> Engine<D, E, V> {
    pub fn new(decomposer: D, executor: E, verifier: V) -> Self {
        Self {
            decomposer,
            executor,
            verifier,
        }
    }

    /// Run one step against `graph`, mutating it in place.
    ///
    /// The caller persists the graph afterwards. Returning after every single
    /// step — rather than looping internally — is what lets the caller save,
    /// stop, or hand control back at any point.
    pub fn step(&self, graph: &mut Graph) -> Outcome {
        match next_step(graph) {
            Step::Done => Outcome::Done,
            Step::Stuck { report } => Outcome::Stuck(report),
            Step::AskHuman { node_id, reason } => {
                mark(graph, &node_id, NodeStatus::NeedsResolution);
                Outcome::NeedsHuman {
                    node_id,
                    question: None,
                    reason,
                }
            }
            Step::Execute { node_id } => self.run_leaf(graph, &node_id),
            Step::Decompose { node_id } => self.run_decompose(graph, &node_id),
            Step::Recompose { node_id } => self.run_recompose(graph, &node_id),
            Step::SettleProvisional {
                parent_id,
                node_ids,
            } => self.run_settle(graph, &parent_id, &node_ids),
        }
    }

    /// Step until the loop reaches a terminal outcome or `max_steps` is spent.
    ///
    /// The step budget is a guard against a decomposer that keeps producing
    /// work; it is not part of the loop's logic. Exhausting it is reported as
    /// its own outcome rather than dressed up as completion.
    pub fn run(&self, graph: &mut Graph, max_steps: usize) -> Vec<Outcome> {
        let mut log = Vec::new();
        for _ in 0..max_steps {
            let outcome = self.step(graph);
            let terminal = outcome.is_terminal();
            log.push(outcome);
            if terminal {
                break;
            }
        }
        log
    }

    fn run_leaf(&self, graph: &mut Graph, node_id: &str) -> Outcome {
        let Some(mut frame) = node_frame(graph, node_id) else {
            return Outcome::Done;
        };

        mark(graph, node_id, NodeStatus::InProgress);

        // Baseline, once, before the first attempt does anything. Later
        // attempts must not re-measure: by then the world holds the previous
        // attempt's work, and the baseline would describe that instead.
        if frame.acceptance.iter().any(|a| a.baseline.is_none()) {
            match self.executor.baseline(node_id, &frame) {
                Ok(r) if r.len() == frame.acceptance.len() => {
                    for (a, res) in frame.acceptance.iter_mut().zip(&r) {
                        a.baseline.get_or_insert(*res);
                    }
                    write_frame(graph, node_id, &frame);
                }
                // Without a baseline nothing can show the checks are able to
                // fail, so a later pass would prove nothing. Count it as a
                // failed attempt rather than carry on unverifiable.
                other => {
                    let why = match other {
                        Ok(r) => format!(
                            "baseline reported {} results for {} criteria",
                            r.len(),
                            frame.acceptance.len()
                        ),
                        Err(ExecuteError::Timeout) => "baseline measurement timed out".to_string(),
                        Err(ExecuteError::Failed(m)) => format!("baseline measurement failed: {m}"),
                    };
                    return self.leaf_failed(graph, node_id, Some(why));
                }
            }
        }

        // A construction leaf whose every check already held cannot be judged
        // by those checks: they pass whether or not its work happens. Stop
        // before doing anything — executing would only end in a false green.
        if !frame.verifies_only
            && frame
                .acceptance
                .iter()
                .all(|a| a.baseline == Some(CheckResult::Pass))
        {
            set_block_reason(
                graph,
                node_id,
                "every acceptance check already passed before this leaf did any work, so the \
                 checks cannot show the work was done — rewrite them so at least one fails \
                 now, or mark the leaf verifies_only if it only confirms an existing fact",
            );
            mark(graph, node_id, NodeStatus::NeedsResolution);
            return Outcome::NeedsHuman {
                node_id: node_id.to_string(),
                question: None,
                reason: EscalationReason::NonDiscriminatingChecks,
            };
        }

        let results = self.executor.execute(node_id, &frame);
        let (results, failure) = match results {
            Ok(r) if r.len() == frame.acceptance.len() => (Some(r), None),
            // A report that does not line up with the criteria cannot be
            // attributed; recording it would put results against the wrong
            // ones.
            Ok(r) => (
                None,
                Some(format!(
                    "executor reported {} results for {} criteria",
                    r.len(),
                    frame.acceptance.len()
                )),
            ),
            Err(ExecuteError::Timeout) => (None, Some("executor timed out".to_string())),
            Err(ExecuteError::Failed(msg)) => (None, Some(msg)),
        };

        let passed = match (&results, &failure) {
            (Some(r), _) => {
                for (a, res) in frame.acceptance.iter_mut().zip(r) {
                    a.last_result = Some(*res);
                }
                r.iter().all(|r| *r == CheckResult::Pass)
            }
            _ => false,
        };

        write_frame(graph, node_id, &frame);

        if passed {
            reset_attempts(graph, node_id);
            mark(graph, node_id, NodeStatus::Done);
            return Outcome::Executed {
                node_id: node_id.to_string(),
                passed: true,
            };
        }

        self.leaf_failed(graph, node_id, failure)
    }

    /// Record one failed attempt; set the leaf aside once attempts run out.
    fn leaf_failed(&self, graph: &mut Graph, node_id: &str, failure: Option<String>) -> Outcome {
        let attempts = bump_attempts(graph, node_id);
        if attempts >= MAX_LEAF_ATTEMPTS {
            let reason = failure.unwrap_or_else(|| "acceptance checks failed".to_string());
            set_block_reason(graph, node_id, &format!("{reason} ({attempts} attempts)"));
            mark(graph, node_id, NodeStatus::Blocked);
            return Outcome::LeafBlocked {
                node_id: node_id.to_string(),
                attempts,
                reason,
            };
        }

        mark(graph, node_id, NodeStatus::Todo);
        Outcome::Executed {
            node_id: node_id.to_string(),
            passed: false,
        }
    }

    fn run_decompose(&self, graph: &mut Graph, node_id: &str) -> Outcome {
        let Some(frame) = node_frame(graph, node_id) else {
            return Outcome::Done;
        };

        match self.decomposer.decompose(&frame) {
            Ok(Decomposition::Children {
                children,
                parent_acceptance,
            }) if !children.is_empty() => {
                // A proposal that leaves judgment with nowhere to go is not
                // usable — pushing it into the graph would only defer the
                // question to a node that cannot ask it either.
                if !decomposition_is_sufficient(&children) {
                    mark(graph, node_id, NodeStatus::NeedsResolution);
                    return Outcome::NeedsHuman {
                        node_id: node_id.to_string(),
                        question: None,
                        reason: EscalationReason::NotMachineCheckable,
                    };
                }

                // Seam criteria (ISS-087). A parent with no acceptance can
                // never be recomposed — the guard in recompose.rs refuses it —
                // so a split that provides none, for a parent that has none,
                // is insufficient in the same way as an unsplittable child:
                // it defers an unanswerable question to a later stage.
                //
                // Authored criteria are never overwritten. Criteria this
                // engine wrote during an earlier decomposition described the
                // *previous* split and are replaced along with it.
                let mut frame = frame;
                let may_write =
                    frame.acceptance.is_empty() || frame.seam_criteria_from_model;
                if may_write && !parent_acceptance.is_empty() {
                    frame.acceptance = parent_acceptance;
                    frame.seam_criteria_from_model = true;
                    write_frame(graph, node_id, &frame);
                } else if frame.acceptance.is_empty() {
                    mark(graph, node_id, NodeStatus::NeedsResolution);
                    return Outcome::NeedsHuman {
                        node_id: node_id.to_string(),
                        question: None,
                        reason: EscalationReason::NotMachineCheckable,
                    };
                }

                let mut ids = Vec::new();
                for (i, child) in children.iter().enumerate() {
                    let child_id = format!("{node_id}.{}", i + 1);
                    let mut node = Node::new(&child_id, &child.goal);
                    let mut child = child.clone();
                    child.parent = Some(node_id.to_string());
                    let _ = set_frame(&mut node, &child);
                    graph.add_node(node);
                    // The parent link lives in the frame; the edge makes the
                    // same tree visible to every graph tool (validate,
                    // query deps/impact, visual), which read edges only.
                    graph.add_edge(crate::graph::Edge::new(&child_id, node_id, "subtask_of"));
                    ids.push(child_id);
                }
                mark(graph, node_id, NodeStatus::InProgress);
                Outcome::Decomposed {
                    node_id: node_id.to_string(),
                    children: ids,
                }
            }
            Ok(Decomposition::Children { .. }) => {
                // Empty split: the decomposer had nothing to offer, which is
                // a judgment gap rather than a completed decomposition.
                mark(graph, node_id, NodeStatus::NeedsResolution);
                Outcome::NeedsHuman {
                    node_id: node_id.to_string(),
                    question: None,
                    reason: EscalationReason::NotMachineCheckable,
                }
            }
            Ok(Decomposition::NeedsHuman(mut question)) => {
                // A decomposer works from a frame and has no idea what the
                // node is called, so it cannot fill this in. Stamping it here
                // is what makes the rendered question say which node it is
                // about — without it the human is asked to decide something
                // unidentified.
                question.node_id = node_id.to_string();
                mark(graph, node_id, NodeStatus::NeedsResolution);
                Outcome::NeedsHuman {
                    node_id: node_id.to_string(),
                    question: Some(question),
                    reason: EscalationReason::NotMachineCheckable,
                }
            }
            Err(e) => {
                let reason = match e {
                    DecomposeError::Timeout => "decomposer timed out".to_string(),
                    DecomposeError::Failed(m) => m,
                };
                set_block_reason(graph, node_id, &reason);
                mark(graph, node_id, NodeStatus::Blocked);
                Outcome::LeafBlocked {
                    node_id: node_id.to_string(),
                    attempts: 0,
                    reason,
                }
            }
        }
    }

    fn run_recompose(&self, graph: &mut Graph, node_id: &str) -> Outcome {
        let Some(mut frame) = node_frame(graph, node_id) else {
            return Outcome::Done;
        };

        // A parent's own machine-checkable criteria have to be run before they
        // can be judged. Children each verified their own slice; the parent's
        // criteria are what tests the seam between them, and nothing has
        // executed them yet — leaves only ever run their own.
        //
        // Without this the mechanical stage fails every parent for want of
        // results nobody was ever going to produce.
        //
        // `measure`, not `execute`: this is verification, and verification
        // observes. An acting executor here would hold the whole subtree's
        // goal with license to redo the children's work, and its results
        // would certify its own interference (ISS-087).
        if frame.acceptance.iter().any(|a| a.machine_checkable) {
            match self.executor.measure(node_id, &frame) {
                Ok(results) if results.len() == frame.acceptance.len() => {
                    for (a, r) in frame.acceptance.iter_mut().zip(&results) {
                        a.last_result = Some(*r);
                    }
                    write_frame(graph, node_id, &frame);
                }
                // Leave results as they stand: the mechanical stage will then
                // refuse, which is the correct outcome when the seam could not
                // be tested.
                _ => {}
            }
        }

        let summaries = child_summaries(graph, node_id);

        // Evidence probes (ISS-088), in this order deliberately:
        //
        // The mechanical stage below refuses on its own when a machine
        // criterion lacks a pass, and the verifier is never consulted in that
        // case — so probing first would spend a timeout per criterion
        // gathering evidence for a conversation that will not happen. Probe
        // only on the path that actually reaches stage 2.
        //
        // Nothing here is written back to the frame. Evidence describes the
        // world at this consultation; persisting it would carry a past
        // world's answer into a later verdict, which is precisely the
        // testimony this channel exists to avoid.
        let evidence: Vec<(usize, Evidence)> = if unmet_criteria(&frame.acceptance).is_empty() {
            frame
                .acceptance
                .iter()
                .enumerate()
                .filter_map(|(i, a)| a.evidence.as_deref().map(|cmd| (i, cmd)))
                .map(|(i, cmd)| {
                    let e = match self.executor.probe(node_id, cmd) {
                        Some(out) => Evidence::Output(cap_evidence(&out)),
                        None => Evidence::Unavailable(format!("probe produced nothing: {cmd}")),
                    };
                    (i, e)
                })
                .collect()
        } else {
            Vec::new()
        };

        let verdict = recompose(&frame, summaries, &evidence, &self.verifier);

        if verdict.achieved {
            mark(graph, node_id, NodeStatus::Done);
        } else {
            // Per design Q3 the loop does not rewrite a decomposition it just
            // failed to satisfy; it stops and says what is missing. Adding
            // sibling nodes here would let the engine keep redefining the work
            // until it happened to succeed.
            let gap = verdict
                .gap
                .clone()
                .unwrap_or_else(|| format!("unmet: {}", verdict.unmet.join(", ")));
            set_block_reason(graph, node_id, &format!("recomposition failed — {gap}"));
            mark(graph, node_id, NodeStatus::Blocked);
        }

        Outcome::Recomposed {
            node_id: node_id.to_string(),
            verdict,
        }
    }

    /// Settle every pending speculative child of `parent_id`.
    ///
    /// The decision is always dismissal. That is not a placeholder for a
    /// smarter rule: a speculative node still pending once its committed
    /// siblings have finished is, by definition, work nobody re-confirmed —
    /// the exact shape of the detour that made `provisional` necessary. If it
    /// turns out to be needed, the next decomposition proposes it again, this
    /// time as committed work with a stated reason. Promoting it here would
    /// mean the engine deciding, on its own, to do something nobody asked for.
    ///
    /// `Outcome::SettledProvisional` still carries a `confirmed` list because
    /// confirmation belongs to whoever answers a question — it just never
    /// originates here.
    fn run_settle(&self, graph: &mut Graph, parent_id: &str, node_ids: &[String]) -> Outcome {
        let mut dismissed = Vec::new();

        for id in node_ids {
            let Some(mut frame) = node_frame(graph, id) else {
                continue;
            };
            if !is_pending(&frame) {
                continue;
            }

            let settlement = Settlement::Dismiss {
                reason: "not confirmed as needed once its committed siblings finished".to_string(),
            };
            if settle(&mut frame, settlement).is_ok() {
                write_frame(graph, id, &frame);
                // Dismissed is final (settle refuses to settle it again), so
                // the node is no longer work. Left as Todo it read as ready
                // in every graph view.
                mark(graph, id, NodeStatus::Cancelled);
                dismissed.push(id.clone());
            }
        }

        Outcome::SettledProvisional {
            parent_id: parent_id.to_string(),
            confirmed: Vec::new(),
            dismissed,
        }
    }
}

// ── graph helpers ────────────────────────────────────────────────────────

fn node_frame(graph: &Graph, id: &str) -> Option<Frame> {
    graph.get_node(id).and_then(frame_of)
}

fn write_frame(graph: &mut Graph, id: &str, frame: &Frame) {
    if let Some(node) = graph.get_node_mut(id) {
        let _ = set_frame(node, frame);
    }
}

fn mark(graph: &mut Graph, id: &str, status: NodeStatus) {
    graph.update_status(id, status);
}

fn bump_attempts(graph: &mut Graph, id: &str) -> u32 {
    let Some(node) = graph.get_node_mut(id) else {
        return 0;
    };
    let next = node
        .metadata
        .get(ATTEMPTS_KEY)
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32
        + 1;
    node.metadata
        .insert(ATTEMPTS_KEY.to_string(), serde_json::json!(next));
    next
}

fn reset_attempts(graph: &mut Graph, id: &str) {
    if let Some(node) = graph.get_node_mut(id) {
        node.metadata.remove(ATTEMPTS_KEY);
    }
}

fn set_block_reason(graph: &mut Graph, id: &str, reason: &str) {
    if let Some(node) = graph.get_node_mut(id) {
        node.metadata
            .insert(BLOCK_REASON_KEY.to_string(), serde_json::json!(reason));
    }
}

/// One line per child, for the verifier.
///
/// Includes dismissed provisional siblings with their reasons: a parent
/// missing something nobody considered is a different failure from a parent
/// missing something deliberately cut, and the verifier can only tell them
/// apart if both are visible.
fn child_summaries(graph: &Graph, parent_id: &str) -> Vec<String> {
    graph
        .nodes
        .iter()
        .filter_map(|n| frame_of(n).map(|f| (n, f)))
        .filter(|(_, f)| f.parent.as_deref() == Some(parent_id))
        .map(|(n, f)| {
            if let Some(reason) = &f.dismissed_reason {
                // A provisional node's goal is a *hypothesis* the decomposer
                // wrote, and it may assert things about the world that were
                // never established — one such node claimed a file "turned
                // out to be tracked by git", and a verifier reasoned from it
                // as though it were a finding (ISS-088). Label it so
                // speculation cannot be read in the same voice as work.
                format!(
                    "{}: unconfirmed hypothesis, never executed (dropped: {reason}) — \"{}\"",
                    n.id, f.goal
                )
            } else {
                format!("{}: \"{}\" — {:?}", n.id, f.goal, n.status)
            }
        })
        .collect()
}

/// Keep evidence output within [`EVIDENCE_CAP`], preserving the tail.
///
/// The end of a probe's output is where the answer usually is: the last line
/// of a file, the final status of a command. Truncating from the front loses
/// preamble; truncating from the back would lose the point.
fn cap_evidence(out: &str) -> String {
    if out.chars().count() <= EVIDENCE_CAP {
        return out.to_string();
    }
    let tail: String = out
        .chars()
        .skip(out.chars().count() - EVIDENCE_CAP)
        .collect();
    format!("…(truncated)\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_engine::escalation::{Option_, Recommendation};
    use crate::loop_engine::provisional::provisional_child;
    use crate::loop_engine::{Acceptance, VerifierAnswer, VerifierError, VerifierInput};
    use std::cell::RefCell;

    // ── test doubles ─────────────────────────────────────────────────────

    struct FixedDecomposer(RefCell<Vec<Decomposition>>);

    impl FixedDecomposer {
        fn once(d: Decomposition) -> Self {
            Self(RefCell::new(vec![d]))
        }
        fn never() -> Self {
            Self(RefCell::new(vec![]))
        }
    }

    impl Decomposer for FixedDecomposer {
        fn decompose(&self, _frame: &Frame) -> Result<Decomposition, DecomposeError> {
            self.0
                .borrow_mut()
                .pop()
                .ok_or_else(|| DecomposeError::Failed("no more scripted splits".into()))
        }
    }

    /// Scripted `execute` results. The baseline is a separate, fixed answer
    /// (default: every check fails before the work — an ordinary
    /// construction leaf) so it never consumes a scripted execute result.
    struct ScriptedExecutor(
        RefCell<Vec<Result<Vec<CheckResult>, ExecuteError>>>,
        Option<CheckResult>,
        RefCell<u32>,
    );

    impl ScriptedExecutor {
        fn always(result: CheckResult) -> Self {
            Self(RefCell::new(vec![Ok(vec![result]); 16]), Some(CheckResult::Fail), RefCell::new(0))
        }
        fn script(mut steps: Vec<Result<Vec<CheckResult>, ExecuteError>>) -> Self {
            steps.reverse();
            Self(RefCell::new(steps), Some(CheckResult::Fail), RefCell::new(0))
        }
        /// Every check reports `b` before any work; `None` = baseline errors.
        fn with_baseline(mut self, b: Option<CheckResult>) -> Self {
            self.1 = b;
            self
        }
        fn baseline_calls(&self) -> u32 {
            *self.2.borrow()
        }
    }

    impl LeafExecutor for ScriptedExecutor {
        fn execute(&self, _id: &str, _f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
            self.0
                .borrow_mut()
                .pop()
                .unwrap_or(Err(ExecuteError::Failed("script exhausted".into())))
        }
        fn baseline(&self, _id: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
            *self.2.borrow_mut() += 1;
            match self.1 {
                Some(r) => Ok(vec![r; f.acceptance.len()]),
                None => Err(ExecuteError::Failed("baseline unavailable".into())),
            }
        }
    }

    struct FixedVerifier(bool);

    impl Verifier for FixedVerifier {
        fn verify(&self, _i: &VerifierInput) -> Result<VerifierAnswer, VerifierError> {
            Ok(VerifierAnswer {
                achieved: self.0,
                gap: if self.0 {
                    None
                } else {
                    Some("not wired together".into())
                },
            })
        }
    }

    fn leaf(parent: Option<&str>, depth: u32) -> Frame {
        Frame {
            goal: "do the thing".into(),
            acceptance: vec![Acceptance::machine("it works", "cargo test")],
            depth,
            parent: parent.map(str::to_string),
            ..Default::default()
        }
    }

    fn branch(depth: u32) -> Frame {
        Frame {
            goal: "achieve something".into(),
            depth,
            ..Default::default()
        }
    }

    fn push(graph: &mut Graph, id: &str, frame: &Frame) {
        let mut node = Node::new(id, id);
        set_frame(&mut node, frame).unwrap();
        graph.add_node(node);
    }

    fn engine_with(
        d: FixedDecomposer,
        e: ScriptedExecutor,
        v: FixedVerifier,
    ) -> Engine<FixedDecomposer, ScriptedExecutor, FixedVerifier> {
        Engine::new(d, e, v)
    }

    // ── executing leaves ─────────────────────────────────────────────────

    #[test]
    fn a_passing_leaf_is_marked_done_and_records_its_result() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert_eq!(
            out,
            Outcome::Executed {
                node_id: "leaf".into(),
                passed: true
            }
        );
        assert_eq!(g.get_node("leaf").unwrap().status, NodeStatus::Done);
        let f = node_frame(&g, "leaf").unwrap();
        assert_eq!(f.acceptance[0].last_result, Some(CheckResult::Pass));
    }

    // ── false green: checks that cannot fail (2026-11-29 acceptance) ──────

    /// The real case: "add a test" whose checks (`grep -- --version src/`,
    /// `cargo test`) already held because a sibling's code matched the grep
    /// and zero tests pass `cargo test`. It was marked Done with no test.
    #[test]
    fn a_construction_leaf_whose_checks_already_pass_is_not_marked_done() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass).with_baseline(Some(CheckResult::Pass)),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert_eq!(
            out,
            Outcome::NeedsHuman {
                node_id: "leaf".into(),
                question: None,
                reason: EscalationReason::NonDiscriminatingChecks,
            }
        );
        let n = g.get_node("leaf").unwrap();
        assert_eq!(n.status, NodeStatus::NeedsResolution);
        assert!(n.metadata["block_reason"].as_str().unwrap().contains("already passed"));
        // and it is never picked up again as if it were runnable
        assert!(!matches!(next_step(&g), Step::Execute { .. }));
    }

    #[test]
    fn one_check_failing_at_baseline_is_enough_to_discriminate() {
        let mut f = leaf(None, 0);
        f.acceptance.push(Acceptance::machine("still builds", "cargo build"));
        let mut g = Graph::new();
        push(&mut g, "leaf", &f);
        // baseline: first check fails, second passes — mixed is fine
        struct Mixed;
        impl LeafExecutor for Mixed {
            fn execute(&self, _: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                Ok(vec![CheckResult::Pass; f.acceptance.len()])
            }
            fn baseline(&self, _: &str, _: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                Ok(vec![CheckResult::Fail, CheckResult::Pass])
            }
        }
        let eng = Engine::new(FixedDecomposer::never(), Mixed, FixedVerifier(true));
        assert_eq!(
            eng.step(&mut g),
            Outcome::Executed { node_id: "leaf".into(), passed: true }
        );
        let fr = node_frame(&g, "leaf").unwrap();
        assert_eq!(fr.acceptance[0].baseline, Some(CheckResult::Fail));
        assert_eq!(fr.acceptance[1].baseline, Some(CheckResult::Pass));
    }

    #[test]
    fn a_verification_only_leaf_may_pass_on_checks_that_already_held() {
        let mut f = leaf(None, 0);
        f.verifies_only = true;
        let mut g = Graph::new();
        push(&mut g, "leaf", &f);
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass).with_baseline(Some(CheckResult::Pass)),
            FixedVerifier(true),
        );
        assert_eq!(
            eng.step(&mut g),
            Outcome::Executed { node_id: "leaf".into(), passed: true }
        );
    }

    /// Retries must not re-baseline: by the second attempt the world holds
    /// the first attempt's partial work, which would read as "already true".
    #[test]
    fn the_baseline_is_measured_once_and_kept_across_retries() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let exec = ScriptedExecutor::script(vec![
            Ok(vec![CheckResult::Fail]),
            Ok(vec![CheckResult::Pass]),
        ]);
        let eng = engine_with(FixedDecomposer::never(), exec, FixedVerifier(true));
        assert_eq!(eng.step(&mut g), Outcome::Executed { node_id: "leaf".into(), passed: false });
        assert_eq!(eng.step(&mut g), Outcome::Executed { node_id: "leaf".into(), passed: true });
        assert_eq!(eng.executor.baseline_calls(), 1);
        assert_eq!(node_frame(&g, "leaf").unwrap().acceptance[0].baseline, Some(CheckResult::Fail));
    }

    #[test]
    fn an_unmeasurable_baseline_is_a_failed_attempt_not_a_pass() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass).with_baseline(None),
            FixedVerifier(true),
        );
        assert_eq!(eng.step(&mut g), Outcome::Executed { node_id: "leaf".into(), passed: false });
        assert_ne!(g.get_node("leaf").unwrap().status, NodeStatus::Done);
    }

    /// A frame persisted before baselines existed still gets one measured on
    /// its next run instead of skipping the check.
    #[test]
    fn a_frame_from_before_baselines_is_baselined_on_its_next_run() {
        let json = r#"{"goal":"g","acceptance":[{"text":"t","machine_checkable":true,"check":"true"}]}"#;
        let f: Frame = serde_json::from_str(json).unwrap();
        assert_eq!(f.acceptance[0].baseline, None);
        assert!(!f.verifies_only);
        let mut g = Graph::new();
        push(&mut g, "leaf", &f);
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass).with_baseline(Some(CheckResult::Pass)),
            FixedVerifier(true),
        );
        assert!(matches!(eng.step(&mut g), Outcome::NeedsHuman { .. }));
    }

    // ── the tree is visible to graph tools (2026-11-29 acceptance) ──────

    #[test]
    fn decomposing_links_each_child_to_its_parent_with_an_edge() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));
        let root = node_frame(&g, "root").unwrap();
        let mut kid = Frame::child_of(&root, "root", "one");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let mut kid2 = Frame::child_of(&root, "root", "two");
        kid2.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid, kid2],
                parent_acceptance: vec![Acceptance::judgment("whole")],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );
        eng.step(&mut g);
        for c in ["root.1", "root.2"] {
            assert!(
                g.edges.iter().any(|e| e.from == c && e.to == "root" && e.relation == "subtask_of"),
                "{c} must have a subtask_of edge to root: {:?}",
                g.edges
            );
        }
        assert!(crate::validator::Validator::new(&g).find_orphan_nodes().is_empty());
    }

    #[test]
    fn a_dismissed_provisional_node_is_cancelled_not_left_ready() {
        let mut g = Graph::new();
        let mut root = branch(0);
        root.acceptance = vec![Acceptance::judgment("whole")];
        push(&mut g, "root", &root);
        let mut done = Frame::child_of(&root, "root", "done kid");
        done.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.1", &done);
        g.update_status("root.1", NodeStatus::Done);
        let mut maybe = provisional_child(&root, "root", "maybe");
        maybe.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.2", &maybe);
        g.update_status("root", NodeStatus::InProgress);

        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );
        assert!(matches!(eng.step(&mut g), Outcome::SettledProvisional { .. }));
        assert_eq!(g.get_node("root.2").unwrap().status, NodeStatus::Cancelled);
        assert!(g.ready_tasks().iter().all(|n| n.id != "root.2"));
    }

    #[test]
    fn a_failing_leaf_returns_to_todo_for_another_attempt() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Fail),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        assert_eq!(g.get_node("leaf").unwrap().status, NodeStatus::Todo);
    }

    #[test]
    fn a_leaf_is_set_aside_after_the_attempt_cap() {
        // Repeated failure usually means the decomposition put the wrong work
        // here, not that one more try would land it.
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Fail),
            FixedVerifier(true),
        );

        for _ in 0..MAX_LEAF_ATTEMPTS - 1 {
            eng.step(&mut g);
        }
        let last = eng.step(&mut g);

        assert!(matches!(last, Outcome::LeafBlocked { attempts, .. } if attempts == MAX_LEAF_ATTEMPTS));
        assert_eq!(g.get_node("leaf").unwrap().status, NodeStatus::Blocked);
    }

    #[test]
    fn a_passing_attempt_clears_the_failure_count() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::script(vec![
                Err(ExecuteError::Failed("flaky".into())),
                Ok(vec![CheckResult::Pass]),
            ]),
            FixedVerifier(true),
        );

        eng.step(&mut g);
        eng.step(&mut g);

        assert_eq!(g.get_node("leaf").unwrap().status, NodeStatus::Done);
        assert!(g
            .get_node("leaf")
            .unwrap()
            .metadata
            .get(ATTEMPTS_KEY)
            .is_none());
    }

    #[test]
    fn a_result_count_mismatch_is_a_failed_attempt_not_a_partial_record() {
        // Attributing three results to one criterion would record outcomes
        // against criteria that were never run.
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::script(vec![Ok(vec![CheckResult::Pass, CheckResult::Pass])]),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        assert_eq!(g.get_node("leaf").unwrap().status, NodeStatus::Todo);
        let f = node_frame(&g, "leaf").unwrap();
        assert!(f.acceptance[0].last_result.is_none(), "nothing may be recorded");
    }

    #[test]
    fn an_executor_error_counts_as_an_attempt() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::script(vec![Err(ExecuteError::Timeout)]),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        assert_eq!(
            g.get_node("leaf")
                .unwrap()
                .metadata
                .get(ATTEMPTS_KEY)
                .and_then(|v| v.as_u64()),
            Some(1)
        );
    }

    // ── decomposition ────────────────────────────────────────────────────

    #[test]
    fn decomposing_inserts_children_that_inherit_constraints() {
        let mut root = branch(0);
        root.non_goals = vec!["no calendar".into()];
        let mut g = Graph::new();
        push(&mut g, "root", &root);

        let child = {
            let mut c = Frame::child_of(&root, "root", "sub goal");
            c.acceptance = vec![Acceptance::machine("t", "cargo test")];
            c
        };
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![child],
                parent_acceptance: vec![Acceptance::judgment("subtree makes sense")],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert!(matches!(out, Outcome::Decomposed { .. }));
        let kid = node_frame(&g, "root.1").expect("child should exist");
        assert_eq!(kid.non_goals, vec!["no calendar".to_string()]);
        assert_eq!(kid.parent.as_deref(), Some("root"));
    }

    #[test]
    fn an_insufficient_split_asks_a_human_instead_of_being_stored() {
        // Children with nowhere left to push judgment would only defer the
        // question to nodes that cannot ask it either.
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let mut stuck_child = Frame::root("still needs judgment");
        stuck_child.depth = super::super::MAX_DEPTH;
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![stuck_child],
                parent_acceptance: vec![],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert!(matches!(out, Outcome::NeedsHuman { .. }));
        assert_eq!(
            g.get_node("root").unwrap().status,
            NodeStatus::NeedsResolution
        );
        assert!(g.get_node("root.1").is_none(), "nothing may be stored");
    }

    #[test]
    fn an_empty_split_is_a_judgment_gap() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![],
                parent_acceptance: vec![],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        assert!(matches!(eng.step(&mut g), Outcome::NeedsHuman { .. }));
    }

    // ── seam criteria (ISS-087) ──────────────────────────────────────────

    /// G1: a parent with no acceptance gets the decomposer's seam criteria,
    /// marked as model-authored so a later re-decomposition may replace them.
    #[test]
    fn seam_criteria_land_on_an_empty_parent() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let mut kid = Frame::root("sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![Acceptance::judgment("seams hold")],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        let parent = frame_of(g.get_node("root").unwrap()).unwrap();
        assert_eq!(parent.acceptance.len(), 1);
        assert_eq!(parent.acceptance[0].text, "seams hold");
        assert!(parent.seam_criteria_from_model);
    }

    /// G2a: authored criteria are facts — a model must not overwrite them.
    #[test]
    fn authored_parent_criteria_are_not_overwritten() {
        let mut root = branch(0);
        root.acceptance = vec![Acceptance::judgment("the human's own bar")];
        // seam_criteria_from_model defaults to false = authored.
        let mut g = Graph::new();
        push(&mut g, "root", &root);

        let mut kid = Frame::root("sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![Acceptance::judgment("model's idea")],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        let parent = frame_of(g.get_node("root").unwrap()).unwrap();
        assert_eq!(parent.acceptance[0].text, "the human's own bar");
        assert!(!parent.seam_criteria_from_model);
    }

    /// G2b: criteria this engine wrote during an earlier decomposition
    /// described the previous split; a re-decomposition replaces them.
    #[test]
    fn model_authored_criteria_are_replaced_on_redecompose() {
        let mut root = branch(0);
        root.acceptance = vec![Acceptance::judgment("stale seam from split #1")];
        root.seam_criteria_from_model = true;
        let mut g = Graph::new();
        push(&mut g, "root", &root);

        let mut kid = Frame::root("sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![Acceptance::judgment("fresh seam for split #2")],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        let parent = frame_of(g.get_node("root").unwrap()).unwrap();
        assert_eq!(parent.acceptance[0].text, "fresh seam for split #2");
    }

    /// G3: a split that leaves a bare parent with nothing to verify against
    /// is insufficient — the parent could never be recomposed, so accepting
    /// the split would defer an unanswerable question.
    #[test]
    fn a_split_without_seam_criteria_for_a_bare_parent_escalates() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let mut kid = Frame::root("sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert!(matches!(out, Outcome::NeedsHuman { .. }));
        assert_eq!(
            g.get_node("root").unwrap().status,
            NodeStatus::NeedsResolution
        );
        assert!(g.get_node("root.1").is_none(), "nothing may be stored");
    }

    /// G5: recomposition MEASURES seam criteria; it must never call the
    /// acting path. Pinned with a double whose execute panics: if this test
    /// panics, run_recompose regressed to execute.
    #[test]
    fn recompose_measures_and_never_acts() {
        struct MeasureOnly;
        impl LeafExecutor for MeasureOnly {
            fn execute(&self, id: &str, _f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                // Leaves are allowed to execute; the parent is not.
                if id == "root" {
                    panic!("recompose called execute on the parent");
                }
                Ok(vec![CheckResult::Pass])
            }
            fn measure(&self, _id: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                Ok(vec![CheckResult::Pass; f.acceptance.len()])
            }
            // The child leaf's work is real: its check fails before it runs.
            fn baseline(&self, _id: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                Ok(vec![CheckResult::Fail; f.acceptance.len()])
            }
        }

        let mut root = branch(0);
        root.acceptance = vec![
            Acceptance::machine("seam wired", "true"),
            Acceptance::judgment("goal met"),
        ];
        let mut g = Graph::new();
        push(&mut g, "root", &root);

        let mut kid = Frame::child_of(&root, "root", "sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        let eng = Engine::new(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![],
            }),
            MeasureOnly,
            FixedVerifier(true),
        );

        let log = eng.run(&mut g, 10);

        assert!(matches!(log.last(), Some(Outcome::Done)));
        assert_eq!(g.get_node("root").unwrap().status, NodeStatus::Done);
    }

    // ── evidence probes (ISS-088) ────────────────────────────────────────

    /// An executor that records what it was asked to probe and answers with a
    /// canned line. `probe_calls` is what makes "did not probe" testable.
    struct ProbingExecutor {
        answer: Option<String>,
        probe_calls: RefCell<Vec<String>>,
    }

    impl ProbingExecutor {
        fn answering(answer: &str) -> Self {
            Self {
                answer: Some(answer.into()),
                probe_calls: RefCell::new(Vec::new()),
            }
        }
        fn incapable() -> Self {
            Self {
                answer: None,
                probe_calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl LeafExecutor for ProbingExecutor {
        fn execute(&self, _id: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
            Ok(vec![CheckResult::Pass; f.acceptance.len()])
        }
        fn probe(&self, _id: &str, command: &str) -> Option<String> {
            self.probe_calls.borrow_mut().push(command.to_string());
            self.answer.clone()
        }
    }

    /// A verifier that captures what it was shown, so the test can assert on
    /// the evidence the model would actually have read.
    struct CapturingVerifier(RefCell<Option<VerifierInput>>);

    impl Verifier for CapturingVerifier {
        fn verify(&self, input: &VerifierInput) -> Result<VerifierAnswer, VerifierError> {
            *self.0.borrow_mut() = Some(input.clone());
            Ok(VerifierAnswer {
                achieved: true,
                gap: None,
            })
        }
    }

    fn parent_with_evidence() -> Frame {
        let mut root = branch(0);
        root.acceptance = vec![
            Acceptance::machine("seam holds", "true"),
            Acceptance::judgment_with_evidence("the file was untracked", "cat tracked.txt"),
        ];
        root
    }

    /// E1 / AC-1: a judgment criterion's probe output reaches the verifier
    /// attached to that criterion.
    #[test]
    fn probe_output_reaches_the_verifier() {
        let mut g = Graph::new();
        push(&mut g, "root", &parent_with_evidence());
        let mut kid = Frame::child_of(&parent_with_evidence(), "root", "do it");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.1", &kid);
        mark(&mut g, "root.1", NodeStatus::Done);

        let verifier = CapturingVerifier(RefCell::new(None));
        let eng = Engine::new(
            FixedDecomposer::never(),
            ProbingExecutor::answering("untracked"),
            verifier,
        );

        eng.step(&mut g);

        let seen = eng.verifier.0.borrow().clone().expect("verifier consulted");
        assert_eq!(
            seen.criteria[1].evidence,
            Evidence::Output("untracked".into())
        );
        assert_eq!(seen.criteria[0].evidence, Evidence::None, "no probe declared");
    }

    /// E2 / AC-3: a declared probe that yields nothing is reported as
    /// unavailable. Silence would make "nobody asked" and "asked, got
    /// nothing" indistinguishable.
    #[test]
    fn an_unanswerable_probe_is_reported_not_hidden() {
        let mut g = Graph::new();
        push(&mut g, "root", &parent_with_evidence());
        let mut kid = Frame::child_of(&parent_with_evidence(), "root", "do it");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.1", &kid);
        mark(&mut g, "root.1", NodeStatus::Done);

        let eng = Engine::new(
            FixedDecomposer::never(),
            ProbingExecutor::incapable(),
            CapturingVerifier(RefCell::new(None)),
        );

        eng.step(&mut g);

        let seen = eng.verifier.0.borrow().clone().expect("verifier consulted");
        assert!(matches!(seen.criteria[1].evidence, Evidence::Unavailable(_)));
    }

    /// E6: when the mechanical stage will refuse, no probe runs — the
    /// verifier is never consulted, so evidence would be gathered for a
    /// conversation that does not happen.
    #[test]
    fn no_probe_runs_when_the_mechanical_stage_refuses() {
        let mut root = branch(0);
        root.acceptance = vec![
            // Never measured to a pass, so stage 1 refuses.
            Acceptance::machine("seam holds", "false"),
            Acceptance::judgment_with_evidence("would need a fact", "cat tracked.txt"),
        ];
        let mut g = Graph::new();
        push(&mut g, "root", &root);
        let mut kid = Frame::child_of(&root, "root", "do it");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.1", &kid);
        mark(&mut g, "root.1", NodeStatus::Done);

        // measure reports Fail for the machine criterion, keeping stage 1 unmet.
        struct FailingMeasure(RefCell<Vec<String>>);
        impl LeafExecutor for FailingMeasure {
            fn execute(&self, _id: &str, f: &Frame) -> Result<Vec<CheckResult>, ExecuteError> {
                Ok(vec![CheckResult::Fail; f.acceptance.len()])
            }
            fn probe(&self, _id: &str, cmd: &str) -> Option<String> {
                self.0.borrow_mut().push(cmd.to_string());
                Some("should never be asked".into())
            }
        }

        let eng = Engine::new(
            FixedDecomposer::never(),
            FailingMeasure(RefCell::new(Vec::new())),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        assert!(
            eng.executor.0.borrow().is_empty(),
            "probes must not run when the mechanical stage refuses"
        );
    }

    /// E7: evidence describes the world at one consultation and must not be
    /// written back — a persisted probe result would carry a past world's
    /// answer into a later verdict.
    #[test]
    fn evidence_is_not_persisted_to_the_frame() {
        let mut g = Graph::new();
        push(&mut g, "root", &parent_with_evidence());
        let mut kid = Frame::child_of(&parent_with_evidence(), "root", "do it");
        kid.acceptance = vec![Acceptance::machine("t", "true")];
        push(&mut g, "root.1", &kid);
        mark(&mut g, "root.1", NodeStatus::Done);

        let eng = Engine::new(
            FixedDecomposer::never(),
            // Distinctive so it cannot be confused with any authored text.
            ProbingExecutor::answering("PROBE_OUTPUT_SENTINEL_9f3a"),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        let stored = frame_of(g.get_node("root").unwrap()).unwrap();
        // The probe command survives (it is authored); its output does not.
        assert_eq!(
            stored.acceptance[1].evidence.as_deref(),
            Some("cat tracked.txt")
        );
        let json = serde_json::to_string(&stored).unwrap();
        assert!(
            !json.contains("PROBE_OUTPUT_SENTINEL_9f3a"),
            "probe output must not be persisted, got: {json}"
        );
    }

    /// E4 / AC-4: a dropped provisional child is a hypothesis that was never
    /// executed. Rendering it in the same voice as completed work let a
    /// verifier reason from an unestablished claim (ISS-088).
    #[test]
    fn a_dismissed_hypothesis_is_labelled_as_unconfirmed() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let mut dropped = Frame::child_of(&branch(0), "root", "the file turned out to be TRACKED");
        dropped.provisional = true;
        dropped.dismissed_reason = Some("not needed once siblings finished".into());
        push(&mut g, "root.1", &dropped);

        let summaries = child_summaries(&g, "root");

        assert!(summaries[0].contains("unconfirmed hypothesis"));
        assert!(summaries[0].contains("never executed"));
    }

    #[test]
    fn a_decomposer_question_reaches_the_caller_intact() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let q = Question {
            node_id: "root".into(),
            goal: "achieve something".into(),
            known_non_goals: vec![],
            ambiguity: "how far should this go?".into(),
            options: vec![
                Option_::new("A", "narrow", "one leaf"),
                Option_::new("B", "broad", "three leaves"),
                Option_::other(),
            ],
            recommendation: Recommendation {
                label: "A".into(),
                rationale: "smaller".into(),
            },
            reason: EscalationReason::NotMachineCheckable,
        };
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::NeedsHuman(q.clone())),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        match eng.step(&mut g) {
            Outcome::NeedsHuman { question, .. } => assert_eq!(question, Some(q)),
            other => panic!("expected a question, got {other:?}"),
        }
    }

    #[test]
    fn an_escalated_question_is_stamped_with_the_node_it_is_about() {
        // The decomposer sees a frame, not a node id, so it cannot fill this
        // in itself. If the loop does not stamp it, the human is asked to
        // decide something unidentified.
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));

        let q = Question {
            node_id: String::new(),
            goal: "achieve something".into(),
            known_non_goals: vec![],
            ambiguity: "how far?".into(),
            options: vec![
                Option_::new("A", "narrow", "one leaf"),
                Option_::new("B", "broad", "three leaves"),
                Option_::other(),
            ],
            recommendation: Recommendation {
                label: "A".into(),
                rationale: "smaller".into(),
            },
            reason: EscalationReason::NotMachineCheckable,
        };
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::NeedsHuman(q)),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        match eng.step(&mut g) {
            Outcome::NeedsHuman { question: Some(q), .. } => {
                assert_eq!(q.node_id, "root");
                assert!(q.render().contains("root"), "the rendering must name it");
            }
            other => panic!("expected a question, got {other:?}"),
        }
    }

    #[test]
    fn a_decomposer_failure_blocks_rather_than_retrying_forever() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        eng.step(&mut g);

        assert_eq!(g.get_node("root").unwrap().status, NodeStatus::Blocked);
    }

    // ── recomposition ────────────────────────────────────────────────────

    #[test]
    fn a_confirmed_parent_completes() {
        let mut g = Graph::new();
        let mut root = branch(0);
        root.acceptance = vec![{
            let mut a = Acceptance::machine("whole thing works", "cargo test");
            a.last_result = Some(CheckResult::Pass);
            a
        }];
        push(&mut g, "root", &root);
        push(&mut g, "kid", &leaf(Some("root"), 1));
        g.update_status("kid", NodeStatus::Done);

        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert!(matches!(out, Outcome::Recomposed { verdict, .. } if verdict.achieved));
        assert_eq!(g.get_node("root").unwrap().status, NodeStatus::Done);
    }

    #[test]
    fn a_rejected_parent_blocks_and_does_not_rewrite_itself() {
        // Design Q3: an engine that reshapes work after failing to satisfy it
        // is an engine lowering its own bar.
        let mut g = Graph::new();
        let mut root = branch(0);
        root.acceptance = vec![{
            let mut a = Acceptance::machine("whole thing works", "cargo test");
            a.last_result = Some(CheckResult::Pass);
            a
        }];
        push(&mut g, "root", &root);
        push(&mut g, "kid", &leaf(Some("root"), 1));
        g.update_status("kid", NodeStatus::Done);

        let before = g.nodes.len();
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(false),
        );

        eng.step(&mut g);

        assert_eq!(g.get_node("root").unwrap().status, NodeStatus::Blocked);
        assert_eq!(g.nodes.len(), before, "no nodes may be invented");
        let reason = g
            .get_node("root")
            .unwrap()
            .metadata
            .get(BLOCK_REASON_KEY)
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert!(reason.contains("not wired together"));
    }

    #[test]
    fn the_verifier_sees_dismissed_branches_with_their_reasons() {
        // "weighed and declined" must be distinguishable from "never thought
        // of" — they are different failures.
        let mut g = Graph::new();
        let root = branch(0);
        push(&mut g, "root", &root);

        let mut dropped = provisional_child(&root, "root", "build a calendar");
        settle(
            &mut dropped,
            Settlement::Dismiss {
                reason: "the model infers it".into(),
            },
        )
        .unwrap();
        push(&mut g, "dropped", &dropped);

        let summaries = child_summaries(&g, "root");

        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].contains("build a calendar"));
        assert!(summaries[0].contains("the model infers it"));
    }

    // ── provisional settlement ───────────────────────────────────────────

    #[test]
    fn an_unconfirmed_provisional_sibling_is_dismissed_with_a_reason() {
        // Defaulting to dismissal is the safe direction: speculative work
        // nobody re-confirmed is work nobody asked for.
        let mut g = Graph::new();
        let root = branch(0);
        push(&mut g, "root", &root);
        push(&mut g, "done", &leaf(Some("root"), 1));
        g.update_status("done", NodeStatus::Done);

        let spec = provisional_child(&root, "root", "maybe needed");
        push(&mut g, "maybe", &spec);

        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let out = eng.step(&mut g);

        assert!(matches!(out, Outcome::SettledProvisional { .. }));
        let f = node_frame(&g, "maybe").unwrap();
        assert!(f.dismissed_reason.is_some(), "the reason must be recorded");
    }

    // ── the loop ─────────────────────────────────────────────────────────

    #[test]
    fn a_two_level_tree_runs_to_completion() {
        let mut g = Graph::new();
        let mut root = branch(0);
        // A node whose criteria are *all* machine-checkable is by definition a
        // leaf — that is the termination condition — so a parent must carry at
        // least one judgment criterion, which is precisely why it needs
        // decomposing. The mechanical criterion alongside it is the seam test
        // that the children's individual passes cannot establish.
        root.acceptance = vec![
            Acceptance::machine("the pieces are wired together", "cargo test --test integration"),
            Acceptance::judgment("the stated goal is actually met"),
        ];
        push(&mut g, "root", &root);

        let mut kid = Frame::child_of(&root, "root", "sub goal");
        kid.acceptance = vec![Acceptance::machine("t", "cargo test")];

        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![kid],
                parent_acceptance: vec![],
            }),
            ScriptedExecutor::script(vec![
                Ok(vec![CheckResult::Pass]),                       // the leaf
                Ok(vec![CheckResult::Pass, CheckResult::Pass]),    // the parent's seam test
            ]),
            FixedVerifier(true),
        );

        let log = eng.run(&mut g, 10);

        assert!(matches!(log.last(), Some(Outcome::Done)));
        assert_eq!(g.get_node("root").unwrap().status, NodeStatus::Done);
        assert_eq!(g.get_node("root.1").unwrap().status, NodeStatus::Done);
    }

    #[test]
    fn the_run_stops_when_a_human_is_needed() {
        let mut g = Graph::new();
        push(&mut g, "root", &branch(0));
        let eng = engine_with(
            FixedDecomposer::once(Decomposition::Children {
                children: vec![],
                parent_acceptance: vec![],
            }),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );

        let log = eng.run(&mut g, 10);

        assert!(matches!(log.last(), Some(Outcome::NeedsHuman { .. })));
        assert_eq!(log.len(), 1, "there is nothing useful to do meanwhile");
    }

    #[test]
    fn the_step_budget_is_reported_not_disguised_as_completion() {
        let mut g = Graph::new();
        push(&mut g, "leaf", &leaf(None, 0));
        let eng = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Fail),
            FixedVerifier(true),
        );

        let log = eng.run(&mut g, 2);

        assert_eq!(log.len(), 2);
        assert!(!matches!(log.last(), Some(Outcome::Done)));
    }

    #[test]
    fn a_run_resumed_from_a_saved_graph_continues_where_it_left_off() {
        // The property the whole design exists for: the stack is in the graph,
        // so a fresh engine picks up mid-flight.
        let mut g = Graph::new();
        let mut root = branch(0);
        root.acceptance = vec![
            Acceptance::machine("holds", "cargo test"),
            Acceptance::judgment("the goal is met"),
        ];
        push(&mut g, "root", &root);
        let mut kid = Frame::child_of(&root, "root", "sub");
        kid.acceptance = vec![Acceptance::machine("t", "cargo test")];
        push(&mut g, "root.1", &kid);

        // First engine runs one step, then goes away.
        let first = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::always(CheckResult::Pass),
            FixedVerifier(true),
        );
        first.step(&mut g);
        assert_eq!(g.get_node("root.1").unwrap().status, NodeStatus::Done);

        // Serialize and reload, as a restart would.
        let yaml = serde_yaml::to_string(&g).unwrap();
        let mut reloaded: Graph = serde_yaml::from_str(&yaml).unwrap();

        let second = engine_with(
            FixedDecomposer::never(),
            ScriptedExecutor::script(vec![Ok(vec![CheckResult::Pass, CheckResult::Pass])]),
            FixedVerifier(true),
        );
        let log = second.run(&mut reloaded, 5);

        assert!(matches!(log.last(), Some(Outcome::Done)));
        assert_eq!(reloaded.get_node("root").unwrap().status, NodeStatus::Done);
    }
}
