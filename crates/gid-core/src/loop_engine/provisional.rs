//! Provisional expansion — recording work the engine suspects it will need,
//! without committing to it (ISS-069 design §3).
//!
//! # The tension this resolves
//!
//! Lazy expansion is correct: what a subtree needs often only becomes clear
//! after its siblings have run. Building the whole tree upfront invents
//! branches that turn out to be unnecessary — and once a node exists, someone
//! will do the work in it.
//!
//! But laziness has a real cost: you cannot see the shape of the work. No
//! estimate, no priorities, no sense of how deep this goes.
//!
//! Provisional nodes take both: the suspected work is written down, so the
//! shape is visible, but marked speculative so the driver will not pick it up.
//! Visibility without commitment.
//!
//! # The rule that makes it safe
//!
//! A provisional node is invisible to the ready queue — enforced in
//! [`Frame::is_executable`](super::Frame::is_executable), not here. That
//! matters more than it sounds: a speculative node the driver *can* pick up is
//! just an unreviewed decision. The 250-line detour that motivated this design
//! began as "I expect we'll need a calendar" and ended as a calendar, with no
//! step in between where anyone agreed to build one.
//!
//! # Dismissal is not deletion
//!
//! A rejected provisional node keeps its reason. "We considered X and did not
//! do it because Y" is precisely the kind of context a repository cannot hold
//! — the code shows what exists, never what was weighed and declined. Deleting
//! the node would throw away the only record that the question was asked.
//!
//! Design ref: `.gid/issues/ISS-069/design.md` §3

use super::Frame;

/// The outcome of settling one provisional node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// Still needed — becomes ordinary work.
    Confirm,
    /// No longer needed. The reason is mandatory.
    Dismiss { reason: String },
}

/// Why a settlement could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleError {
    /// The frame was not provisional; there is nothing to settle.
    NotProvisional,
    /// Already dismissed. Re-settling would silently rewrite a recorded
    /// decision.
    AlreadyDismissed { reason: String },
    /// Dismissal without a reason, which would erase why the branch was
    /// dropped.
    EmptyReason,
}

impl std::fmt::Display for SettleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotProvisional => write!(f, "frame is not provisional"),
            Self::AlreadyDismissed { reason } => {
                write!(f, "already dismissed: {reason}")
            }
            Self::EmptyReason => write!(f, "dismissal requires a reason"),
        }
    }
}

/// A speculative child.
///
/// Inherits the parent's non-goals like any child — a suspicion is not licence
/// to ignore constraints, and this is where a "maybe we need a calendar" node
/// meets a parent that already ruled calendars out.
pub fn provisional_child(
    parent: &Frame,
    parent_id: impl Into<String>,
    goal: impl Into<String>,
) -> Frame {
    Frame {
        provisional: true,
        ..Frame::child_of(parent, parent_id, goal)
    }
}

/// Settle a provisional frame into committed work, or record why not.
pub fn settle(frame: &mut Frame, settlement: Settlement) -> Result<(), SettleError> {
    if !frame.provisional {
        return Err(SettleError::NotProvisional);
    }
    if let Some(reason) = &frame.dismissed_reason {
        return Err(SettleError::AlreadyDismissed {
            reason: reason.clone(),
        });
    }

    match settlement {
        Settlement::Confirm => {
            // Clearing the flag is the whole promotion: the node was already
            // in the graph with its goal and inherited constraints intact, it
            // simply was not allowed to run.
            frame.provisional = false;
            Ok(())
        }
        Settlement::Dismiss { reason } => {
            if reason.trim().is_empty() {
                return Err(SettleError::EmptyReason);
            }
            frame.dismissed_reason = Some(reason);
            Ok(())
        }
    }
}

/// Whether this frame still awaits a decision.
///
/// Used by the driver to hold back recomposition: an unsettled provisional
/// sibling may be exactly the gap the parent would otherwise be faulted for.
pub fn is_pending(frame: &Frame) -> bool {
    frame.provisional && frame.dismissed_reason.is_none()
}

/// Whether this frame was considered and rejected.
pub fn is_dismissed(frame: &Frame) -> bool {
    frame.provisional && frame.dismissed_reason.is_some()
}

/// One line per dismissed branch: what was considered, and why it was dropped.
///
/// Feeds the verifier's child summaries, so recomposition can tell "this was
/// weighed and declined" apart from "this was never thought of" — a parent
/// missing something nobody considered is a different failure from a parent
/// missing something deliberately cut.
pub fn dismissal_log(frames: &[(String, Frame)]) -> Vec<String> {
    frames
        .iter()
        .filter(|(_, f)| is_dismissed(f))
        .map(|(id, f)| {
            format!(
                "{id}: considered \"{}\" — dropped: {}",
                f.goal,
                f.dismissed_reason.as_deref().unwrap_or("(no reason)")
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loop_engine::Acceptance;

    fn parent() -> Frame {
        Frame {
            goal: "agent knows what time it is".into(),
            non_goals: vec!["no market calendar".into()],
            ..Default::default()
        }
    }

    // ── creation ─────────────────────────────────────────────────────────

    #[test]
    fn a_provisional_child_is_marked_and_undismissed() {
        let p = provisional_child(&parent(), "root", "maybe we need X");
        assert!(p.provisional);
        assert!(p.dismissed_reason.is_none());
        assert!(is_pending(&p));
    }

    #[test]
    fn a_provisional_child_still_inherits_constraints() {
        // A suspicion is not licence to ignore what was already ruled out.
        let p = provisional_child(&parent(), "root", "maybe a calendar");
        assert_eq!(p.non_goals, vec!["no market calendar".to_string()]);
    }

    #[test]
    fn a_provisional_child_sits_one_level_down() {
        let p = provisional_child(&parent(), "root", "g");
        assert_eq!(p.depth, 1);
        assert_eq!(p.parent.as_deref(), Some("root"));
    }

    #[test]
    fn a_well_formed_provisional_leaf_is_still_not_executable() {
        // The rule that makes the whole mechanism safe.
        let mut p = provisional_child(&parent(), "root", "g");
        p.acceptance = vec![Acceptance::machine("t", "cargo test")];

        assert!(p.is_leaf(), "it is well formed");
        assert!(!p.is_executable(), "but the driver must not be able to pick it up");
    }

    // ── confirming ───────────────────────────────────────────────────────

    #[test]
    fn confirming_makes_it_ordinary_work() {
        let mut p = provisional_child(&parent(), "root", "g");
        p.acceptance = vec![Acceptance::machine("t", "cargo test")];

        settle(&mut p, Settlement::Confirm).unwrap();

        assert!(!p.provisional);
        assert!(p.is_executable());
    }

    #[test]
    fn confirming_preserves_everything_else() {
        // Promotion clears a flag; it does not rebuild the node.
        let mut p = provisional_child(&parent(), "root", "specific goal");
        p.acceptance = vec![Acceptance::machine("t", "cargo test")];

        settle(&mut p, Settlement::Confirm).unwrap();

        assert_eq!(p.goal, "specific goal");
        assert_eq!(p.non_goals, vec!["no market calendar".to_string()]);
        assert_eq!(p.depth, 1);
        assert_eq!(p.acceptance.len(), 1);
    }

    // ── dismissing ───────────────────────────────────────────────────────

    #[test]
    fn dismissing_records_the_reason() {
        let mut p = provisional_child(&parent(), "root", "maybe a calendar");
        settle(
            &mut p,
            Settlement::Dismiss {
                reason: "the model infers market hours on its own".into(),
            },
        )
        .unwrap();

        assert_eq!(
            p.dismissed_reason.as_deref(),
            Some("the model infers market hours on its own")
        );
        assert!(is_dismissed(&p));
        assert!(!is_pending(&p));
    }

    #[test]
    fn a_dismissed_node_stays_provisional() {
        // It is a record, not live work. Flipping the flag would make it look
        // like ordinary unfinished work to anyone reading the graph later.
        let mut p = provisional_child(&parent(), "root", "g");
        settle(&mut p, Settlement::Dismiss { reason: "no".into() }).unwrap();

        assert!(p.provisional);
        assert!(!p.is_executable());
    }

    #[test]
    fn dismissal_without_a_reason_is_refused() {
        // The reason is the entire value of keeping the node.
        let mut p = provisional_child(&parent(), "root", "g");
        assert_eq!(
            settle(&mut p, Settlement::Dismiss { reason: "   ".into() }),
            Err(SettleError::EmptyReason)
        );
        assert!(is_pending(&p), "a refused settlement must change nothing");
    }

    // ── settling twice ───────────────────────────────────────────────────

    #[test]
    fn a_dismissed_node_cannot_be_quietly_resurrected() {
        let mut p = provisional_child(&parent(), "root", "g");
        settle(
            &mut p,
            Settlement::Dismiss {
                reason: "covered elsewhere".into(),
            },
        )
        .unwrap();

        let err = settle(&mut p, Settlement::Confirm).unwrap_err();
        assert_eq!(
            err,
            SettleError::AlreadyDismissed {
                reason: "covered elsewhere".into()
            }
        );
        assert!(p.provisional, "the recorded decision must survive");
    }

    #[test]
    fn settling_a_committed_node_is_an_error() {
        let mut ordinary = Frame::child_of(&parent(), "root", "g");
        assert_eq!(
            settle(&mut ordinary, Settlement::Confirm),
            Err(SettleError::NotProvisional)
        );
    }

    #[test]
    fn confirming_twice_is_an_error_not_a_silent_noop() {
        let mut p = provisional_child(&parent(), "root", "g");
        settle(&mut p, Settlement::Confirm).unwrap();
        assert_eq!(
            settle(&mut p, Settlement::Confirm),
            Err(SettleError::NotProvisional)
        );
    }

    // ── pending vs dismissed ─────────────────────────────────────────────

    #[test]
    fn only_provisional_frames_are_ever_pending() {
        let ordinary = Frame::child_of(&parent(), "root", "g");
        assert!(!is_pending(&ordinary));
        assert!(!is_dismissed(&ordinary));
    }

    #[test]
    fn a_confirmed_frame_is_neither_pending_nor_dismissed() {
        let mut p = provisional_child(&parent(), "root", "g");
        settle(&mut p, Settlement::Confirm).unwrap();
        assert!(!is_pending(&p));
        assert!(!is_dismissed(&p));
    }

    // ── the dismissal record ─────────────────────────────────────────────

    #[test]
    fn the_log_captures_what_was_weighed_and_why_it_was_dropped() {
        let mut dropped = provisional_child(&parent(), "root", "build a market calendar");
        settle(
            &mut dropped,
            Settlement::Dismiss {
                reason: "the model already knows markets close on Friday".into(),
            },
        )
        .unwrap();

        let log = dismissal_log(&[("cal".into(), dropped)]);

        assert_eq!(log.len(), 1);
        assert!(log[0].contains("build a market calendar"));
        assert!(log[0].contains("markets close on Friday"));
    }

    #[test]
    fn the_log_ignores_pending_and_committed_nodes() {
        let pending = provisional_child(&parent(), "root", "undecided");
        let ordinary = Frame::child_of(&parent(), "root", "committed");
        let mut dropped = provisional_child(&parent(), "root", "dropped");
        settle(&mut dropped, Settlement::Dismiss { reason: "no".into() }).unwrap();

        let log = dismissal_log(&[
            ("a".into(), pending),
            ("b".into(), ordinary),
            ("c".into(), dropped),
        ]);

        assert_eq!(log.len(), 1);
        assert!(log[0].starts_with("c:"));
    }

    #[test]
    fn an_empty_graph_yields_an_empty_log() {
        assert!(dismissal_log(&[]).is_empty());
    }
}
