//! Phase artifact contract — declarative post-condition for a skill phase.
//!
//! ISS-063 Phase A. This module introduces the **types and verification
//! function** that close the phantom-state hole in `run_skill`: a skill
//! that *says* it produced a file but didn't will trip
//! `verify_contract` and surface as `SkillFailureReason::ContractInvalid`
//! instead of silently advancing the ritual to `Done`.
//!
//! Phase A is **types-only** — nothing in this module is wired into the
//! executor yet. Phase B does the wiring (and migrates the three review
//! skills). See `.gid/issues/ISS-063/design.md` §7 for phasing.
//!
//! Concepts:
//!
//! - [`PhaseArtifactContract`] — what a phase promises to produce on
//!   disk. Built either from a [`LoadedSkill`] (the common case) or
//!   synthesized for the pre-Start state-persist gate.
//! - [`SubstitutionContext`] — runtime values for `{key}` placeholders
//!   in artifact templates. There is no pre-existing variable
//!   substitution layer in ritual code (see design FINDING-5); this
//!   type is that layer.
//! - [`verify_contract`] — pure-ish function that checks each declared
//!   artifact exists on disk as a non-empty regular file. Bundles
//!   *all* failing paths into a single [`ContractViolation`] so the
//!   caller emits one `SkillFailed` event per violation, not N.
//! - [`ContractViolation`] / [`ContractViolationKind`] — the failure
//!   shape; carried into `SkillFailureReason::ContractInvalid` by the
//!   Phase B wiring in `v2_executor::run_skill`.
//!
//! GUARDs honoured here:
//! - **GUARD-1** — distinguish "no contract" from "empty contract" via
//!   `Option<Vec<_>>` on `LoadedSkill.expected_artifacts`. `from_skill`
//!   returns `None` when the skill declared no contract.
//! - **GUARD-2** — never panic on missing placeholders, never silently
//!   skip them, and never short-circuit on the first failure: collect
//!   all offending paths and bundle them into one violation.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::skill_loader::LoadedSkill;
use super::state_machine::RitualState;
use super::work_unit::WorkUnit;

// ════════════════════════════════════════════════════════════════════════
// Public types
// ════════════════════════════════════════════════════════════════════════

/// What a phase promises to produce on disk after success.
///
/// `artifacts` carries *raw template strings* — placeholders like
/// `{feature}`, `{issue}`, `{r}` are still embedded. Substitution
/// happens inside [`verify_contract`] using the runtime
/// [`SubstitutionContext`]; we deliberately do not pre-substitute at
/// construction time so the same contract can be inspected/printed
/// before a ritual run.
#[derive(Debug, Clone)]
pub struct PhaseArtifactContract {
    /// Template paths (relative to ritual `target_root`); placeholders
    /// not yet substituted.
    pub artifacts: Vec<String>,
    /// Synthetic phase label used in event reporting. For real skills
    /// this is the phase the skill runs in (e.g. `"review-design"`).
    /// For the pre-Start gate it's the synthetic literal
    /// `"<pre-start>"` (design §3.4).
    pub phase_label: String,
}

impl PhaseArtifactContract {
    /// Build from a loaded skill running in a given phase. Returns
    /// `None` when the skill declared no `expected_artifacts:`
    /// frontmatter (GUARD-1: `None` ≠ `Some(vec![])`).
    ///
    /// Notably this returns `Some(self)` for `Some(vec![])` too — an
    /// explicit empty list is a contract that just happens to require
    /// nothing. `verify_contract` is a no-op on it.
    pub fn from_skill(skill: &LoadedSkill, phase_label: &str) -> Option<Self> {
        let artifacts = skill
            .expected_artifacts
            .as_ref()?
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        Some(Self {
            artifacts,
            phase_label: phase_label.to_string(),
        })
    }

    /// Synthetic contract for the pre-Start state-persist gate
    /// (design §3.4). The single artifact is the on-disk state file
    /// path; the phase label is the synthetic literal `"<pre-start>"`
    /// (matches the string used in the `SkillFailed` event for this
    /// failure mode).
    pub fn pre_start(state_path: PathBuf) -> Self {
        Self {
            artifacts: vec![state_path.to_string_lossy().into_owned()],
            phase_label: "<pre-start>".to_string(),
        }
    }
}

/// A failed artifact contract check.
///
/// `expected` is the full list of resolved paths the contract checked
/// (for context / debugging); `offending` is the subset that actually
/// failed. `kind` is the *most severe* failure across the offending
/// set, picked by the priority `StateFileMissing > Missing >
/// NotRegularFile > Empty`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractViolation {
    pub kind: ContractViolationKind,
    pub expected: Vec<PathBuf>,
    pub offending: Vec<PathBuf>,
}

/// Why a path failed its contract check.
///
/// Severity (most → least): `StateFileMissing > Missing >
/// NotRegularFile > Empty`. `verify_contract` returns the highest
/// severity present in the offending set so the orchestrator can
/// distinguish phantom-state from "skill produced an empty file".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractViolationKind {
    /// Path does not exist at all.
    Missing,
    /// Path exists but is not a regular file (directory, symlink to
    /// nothing, device node, …).
    NotRegularFile,
    /// Path exists as a regular file but has zero bytes.
    Empty,
    /// Pre-Start–specific: the ritual state file could not be
    /// written / observed. Reserved for the pre-Start gate (Phase B).
    StateFileMissing,
}

/// Runtime values for `{key}` placeholders in artifact templates.
///
/// FINDING-5 (design r4): there is no pre-existing variable
/// substitution layer in ritual code. This type is the new one,
/// scoped narrowly to artifact templates so we don't accidentally
/// build a parallel template engine. Keys are placeholder names
/// without braces (e.g. `"feature"`, `"issue"`, `"r"`); values are
/// their replacements.
#[derive(Debug, Clone, Default)]
pub struct SubstitutionContext {
    map: HashMap<String, String>,
}

impl SubstitutionContext {
    /// Construct an empty context. Used by tests and by the pre-Start
    /// gate (which has no placeholders to substitute).
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or overwrite a single placeholder binding.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.map.insert(key.into(), value.into());
    }

    /// Look up a placeholder. Returns `None` when the key is unknown;
    /// callers must NOT treat this as "skip" — see GUARD-2 (and
    /// `verify_contract`'s handling).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    /// Build a `SubstitutionContext` from the current ritual state.
    ///
    /// Placeholder bindings (ISS-063 design §4.2):
    /// - `{feature}` — set when `state.work_unit` is `Feature { name, .. }`
    /// - `{issue}`   — set when `state.work_unit` is `Issue { id, .. }`
    /// - `{r}`       — review round (`state.review_round`), always set
    ///
    /// Keys that don't apply to the current `WorkUnit` variant are
    /// **left unbound** — `verify_contract` will then treat any
    /// template referencing them as `Missing` (per GUARD-2). This is
    /// the correct shape: a review-tasks contract that references
    /// `{feature}` should fail when run against an Issue, because the
    /// path it implies (`features/None/...`) doesn't exist.
    pub fn from_state(state: &RitualState) -> Self {
        let mut ctx = Self::new();
        ctx.insert("r", state.review_round.to_string());
        if let Some(work_unit) = state.work_unit.as_ref() {
            match work_unit {
                WorkUnit::Feature { name, .. } => {
                    ctx.insert("feature", name);
                }
                WorkUnit::Issue { id, .. } => {
                    ctx.insert("issue", id);
                }
                WorkUnit::Task { task_id, .. } => {
                    // No standard placeholder for task; callers using
                    // {task} in templates can extend this map.
                    ctx.insert("task", task_id);
                }
            }
        }
        ctx
    }
}

// ════════════════════════════════════════════════════════════════════════
// Verification
// ════════════════════════════════════════════════════════════════════════

/// Verify that every declared artifact exists on disk as a non-empty
/// regular file.
///
/// Behaviour (GUARD-2):
///
/// 1. Each template in `contract.artifacts` is run through
///    placeholder substitution against `ctx`. If a `{key}` has **no
///    value** in `ctx`, we DO NOT panic and DO NOT silently drop the
///    template — we treat the un-substituted path as a `Missing`
///    failure and surface it through `offending`. (Reasoning: a
///    template with an unbound placeholder can never be a real path,
///    so it's missing by construction.)
/// 2. Substituted templates are joined with `target_root` to yield
///    absolute paths. Templates that are already absolute keep their
///    absolute prefix (`PathBuf::join` semantics).
/// 3. Each resolved path is checked: must exist, must be a regular
///    file, must be non-empty. Failures are collected into the
///    `offending` set; the most severe kind wins (`StateFileMissing >
///    Missing > NotRegularFile > Empty`).
/// 4. If `offending` ends up empty, returns `Ok(())`. Otherwise
///    returns one `ContractViolation` carrying the full `expected`
///    list and the failing subset.
///
/// `Ok(())` is also the result for an empty `contract.artifacts` —
/// `Some(vec![])` is a valid (vacuously satisfied) contract.
pub fn verify_contract(
    contract: &PhaseArtifactContract,
    target_root: &Path,
    ctx: &SubstitutionContext,
) -> Result<(), ContractViolation> {
    let mut expected: Vec<PathBuf> = Vec::with_capacity(contract.artifacts.len());
    let mut offending: Vec<PathBuf> = Vec::new();
    let mut kinds: Vec<ContractViolationKind> = Vec::new();

    for template in &contract.artifacts {
        match substitute_placeholders(template, ctx) {
            Ok(resolved_rel) => {
                let resolved = target_root.join(&resolved_rel);
                expected.push(resolved.clone());
                match classify_path(&resolved) {
                    Some(kind) => {
                        offending.push(resolved);
                        kinds.push(kind);
                    }
                    None => { /* OK: exists, is file, non-empty */ }
                }
            }
            Err(unsubstituted) => {
                // Unknown placeholder → treat as Missing per GUARD-2 /
                // FINDING-5. The unsubstituted path is recorded in both
                // `expected` and `offending` so the diagnostic surfaces
                // *which* template failed to bind.
                let p = PathBuf::from(unsubstituted);
                expected.push(p.clone());
                offending.push(p);
                kinds.push(ContractViolationKind::Missing);
            }
        }
    }

    if offending.is_empty() {
        return Ok(());
    }

    let kind = pick_severest_kind(&kinds);
    Err(ContractViolation {
        kind,
        expected,
        offending,
    })
}

// ════════════════════════════════════════════════════════════════════════
// Internals
// ════════════════════════════════════════════════════════════════════════

/// Substitute `{key}` placeholders in `template` using `ctx`.
///
/// On success returns the substituted string. On failure (any
/// placeholder has no binding in `ctx`) returns `Err(template_as_is)`
/// — the caller treats this as a Missing violation rather than a
/// panic or silent skip (GUARD-2).
///
/// Substitution is deliberately simple: scan for `{` … `}`, treat the
/// inner text as a key. There is no escape syntax (no `{{` literal
/// brace), no nested expressions. If we ever need richer templating
/// it should live in a separate crate, not grow into this one.
fn substitute_placeholders(template: &str, ctx: &SubstitutionContext) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let close = match after_open.find('}') {
            Some(idx) => idx,
            None => {
                // Unbalanced `{` — treat as literal text. We don't
                // fail the whole template here; that would be hostile
                // to skill authors who legitimately want a literal
                // brace in a path (rare but possible).
                out.push('{');
                rest = after_open;
                continue;
            }
        };
        let key = &after_open[..close];
        match ctx.get(key) {
            Some(value) => out.push_str(value),
            None => {
                // Bail with the original (unsubstituted) template so
                // the caller can record it verbatim in `offending`.
                return Err(template.to_string());
            }
        }
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Classify a resolved path. Returns `None` when the path passes
/// (exists, is a regular file, non-empty); otherwise returns the
/// reason it failed.
fn classify_path(path: &Path) -> Option<ContractViolationKind> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return Some(ContractViolationKind::Missing),
    };
    if !meta.is_file() {
        return Some(ContractViolationKind::NotRegularFile);
    }
    if meta.len() == 0 {
        return Some(ContractViolationKind::Empty);
    }
    None
}

/// Pick the most severe kind from a non-empty list, per the priority
/// `StateFileMissing > Missing > NotRegularFile > Empty`.
fn pick_severest_kind(kinds: &[ContractViolationKind]) -> ContractViolationKind {
    use ContractViolationKind::*;
    // First applicable in priority order.
    for target in [StateFileMissing, Missing, NotRegularFile, Empty] {
        if kinds.iter().any(|k| *k == target) {
            return target;
        }
    }
    // Unreachable in practice — caller only invokes on non-empty
    // offending → kinds is non-empty → one of the four matches. Use
    // Missing as a safe fallback rather than panicking.
    Missing
}

// ════════════════════════════════════════════════════════════════════════
// Tests
// ════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ritual::skill_loader::{LoadedSkill, SkillFilePolicy};
    use tempfile::TempDir;

    fn skill_with_artifacts(artifacts: Option<Vec<&str>>) -> LoadedSkill {
        LoadedSkill::with_expected_artifacts(
            "prompt body".to_string(),
            SkillFilePolicy::Optional,
            artifacts.map(|v| v.into_iter().map(PathBuf::from).collect()),
        )
    }

    // ───────────────────────────────────────────────────────────────────
    // PhaseArtifactContract construction
    // ───────────────────────────────────────────────────────────────────

    #[test]
    fn from_skill_returns_none_when_no_contract() {
        let skill = skill_with_artifacts(None);
        assert!(PhaseArtifactContract::from_skill(&skill, "review-design").is_none());
    }

    #[test]
    fn from_skill_returns_some_for_empty_contract() {
        // Some(vec![]) is a valid contract — distinct from None.
        let skill = skill_with_artifacts(Some(vec![]));
        let c = PhaseArtifactContract::from_skill(&skill, "review-design")
            .expect("Some(vec![]) → Some(contract)");
        assert!(c.artifacts.is_empty());
        assert_eq!(c.phase_label, "review-design");
    }

    #[test]
    fn from_skill_carries_templates_and_label() {
        let skill = skill_with_artifacts(Some(vec![
            ".gid/features/{feature}/reviews/design-r{r}.md",
            ".gid/features/{feature}/reviews/design-r{r}.json",
        ]));
        let c = PhaseArtifactContract::from_skill(&skill, "review-design").unwrap();
        assert_eq!(c.phase_label, "review-design");
        assert_eq!(c.artifacts.len(), 2);
        assert!(c.artifacts[0].contains("{feature}"));
    }

    #[test]
    fn pre_start_uses_synthetic_phase_label() {
        let c = PhaseArtifactContract::pre_start(PathBuf::from("/tmp/state.json"));
        assert_eq!(c.phase_label, "<pre-start>");
        assert_eq!(c.artifacts, vec!["/tmp/state.json".to_string()]);
    }

    // ───────────────────────────────────────────────────────────────────
    // SubstitutionContext basics
    // ───────────────────────────────────────────────────────────────────

    #[test]
    fn substitution_context_basic_get_insert() {
        let mut ctx = SubstitutionContext::new();
        assert_eq!(ctx.get("feature"), None);
        ctx.insert("feature", "ISS-063");
        assert_eq!(ctx.get("feature"), Some("ISS-063"));
        ctx.insert("feature", "ISS-099"); // overwrite
        assert_eq!(ctx.get("feature"), Some("ISS-099"));
    }

    // ───────────────────────────────────────────────────────────────────
    // U2 — placeholder substitution behaviour
    // ───────────────────────────────────────────────────────────────────

    #[test]
    fn substitute_known_placeholders_succeeds() {
        let mut ctx = SubstitutionContext::new();
        ctx.insert("feature", "ISS-063");
        ctx.insert("r", "1");
        let out = substitute_placeholders(
            ".gid/features/{feature}/reviews/design-r{r}.md",
            &ctx,
        )
        .expect("known placeholders substitute cleanly");
        assert_eq!(out, ".gid/features/ISS-063/reviews/design-r1.md");
    }

    #[test]
    fn substitute_unknown_placeholder_returns_unsubstituted() {
        // GUARD-2: unknown placeholder must not panic, must not
        // silently skip — bail with the original template so the
        // caller can record it as a Missing violation.
        let ctx = SubstitutionContext::new();
        let err = substitute_placeholders(
            ".gid/features/{feature}/x.md",
            &ctx,
        )
        .unwrap_err();
        assert_eq!(err, ".gid/features/{feature}/x.md");
    }

    #[test]
    fn verify_contract_unknown_placeholder_yields_missing_violation() {
        // U2 (second half): the integrated verify_contract path —
        // unknown placeholder → ContractViolation { kind: Missing,
        // offending: [unsubstituted_path] }. We use a tempdir as
        // target_root so the test doesn't depend on the host fs.
        let tmp = TempDir::new().unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec!["{feature}/foo.md".to_string()],
            phase_label: "review-design".to_string(),
        };
        let ctx = SubstitutionContext::new();
        let err = verify_contract(&contract, tmp.path(), &ctx).unwrap_err();
        assert_eq!(err.kind, ContractViolationKind::Missing);
        // The offending path is the unsubstituted template — NOT
        // joined with target_root, because we never resolved it.
        assert_eq!(err.offending, vec![PathBuf::from("{feature}/foo.md")]);
        assert_eq!(err.expected, vec![PathBuf::from("{feature}/foo.md")]);
    }

    // ───────────────────────────────────────────────────────────────────
    // U3 — verify_contract success / failure modes
    // ───────────────────────────────────────────────────────────────────

    #[test]
    fn verify_contract_ok_when_all_files_present_and_nonempty() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("a.md");
        std::fs::write(&path, b"hello").unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec!["a.md".to_string()],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        assert!(verify_contract(&contract, tmp.path(), &ctx).is_ok());
    }

    #[test]
    fn verify_contract_ok_when_contract_is_empty() {
        // Some(vec![]) is vacuously satisfied.
        let tmp = TempDir::new().unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec![],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        assert!(verify_contract(&contract, tmp.path(), &ctx).is_ok());
    }

    #[test]
    fn verify_contract_missing_file_yields_missing() {
        let tmp = TempDir::new().unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec!["does-not-exist.md".to_string()],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        let err = verify_contract(&contract, tmp.path(), &ctx).unwrap_err();
        assert_eq!(err.kind, ContractViolationKind::Missing);
        assert_eq!(err.offending, vec![tmp.path().join("does-not-exist.md")]);
    }

    #[test]
    fn verify_contract_directory_at_path_yields_not_regular_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("oops");
        std::fs::create_dir(&dir).unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec!["oops".to_string()],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        let err = verify_contract(&contract, tmp.path(), &ctx).unwrap_err();
        assert_eq!(err.kind, ContractViolationKind::NotRegularFile);
        assert_eq!(err.offending, vec![dir]);
    }

    #[test]
    fn verify_contract_empty_file_yields_empty() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("zero.md");
        std::fs::write(&path, b"").unwrap();
        let contract = PhaseArtifactContract {
            artifacts: vec!["zero.md".to_string()],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        let err = verify_contract(&contract, tmp.path(), &ctx).unwrap_err();
        assert_eq!(err.kind, ContractViolationKind::Empty);
        assert_eq!(err.offending, vec![path]);
    }

    #[test]
    fn verify_contract_bundles_multiple_violations_into_one() {
        // GUARD-2: don't return on first failure. Three distinct
        // failure modes must all show up in `offending`, and the
        // returned kind is the most severe one (Missing > NotRegular
        // > Empty here).
        let tmp = TempDir::new().unwrap();
        // a.md: missing
        // b: directory (NotRegularFile)
        // c.md: empty file
        let dir_b = tmp.path().join("b");
        std::fs::create_dir(&dir_b).unwrap();
        let empty_c = tmp.path().join("c.md");
        std::fs::write(&empty_c, b"").unwrap();

        let contract = PhaseArtifactContract {
            artifacts: vec![
                "a.md".to_string(),
                "b".to_string(),
                "c.md".to_string(),
            ],
            phase_label: "p".to_string(),
        };
        let ctx = SubstitutionContext::new();
        let err = verify_contract(&contract, tmp.path(), &ctx).unwrap_err();

        // Most severe present = Missing (no StateFileMissing in this
        // mix).
        assert_eq!(err.kind, ContractViolationKind::Missing);
        // All three paths are recorded in offending.
        assert_eq!(err.offending.len(), 3);
        assert!(err.offending.contains(&tmp.path().join("a.md")));
        assert!(err.offending.contains(&dir_b));
        assert!(err.offending.contains(&empty_c));
        // expected mirrors the full resolved set.
        assert_eq!(err.expected.len(), 3);
    }

    #[test]
    fn verify_contract_severity_priority_state_file_missing_wins() {
        // Direct unit test of pick_severest_kind: StateFileMissing
        // beats Missing beats NotRegularFile beats Empty.
        use ContractViolationKind::*;
        assert_eq!(pick_severest_kind(&[Empty, Missing]), Missing);
        assert_eq!(pick_severest_kind(&[Empty, NotRegularFile]), NotRegularFile);
        assert_eq!(
            pick_severest_kind(&[Empty, Missing, NotRegularFile, StateFileMissing]),
            StateFileMissing,
        );
        assert_eq!(pick_severest_kind(&[Empty]), Empty);
    }

    #[test]
    fn verify_contract_substitutes_then_checks_disk() {
        // End-to-end: a real placeholder with a real binding resolves
        // to a real on-disk file → Ok.
        let tmp = TempDir::new().unwrap();
        let feature_dir = tmp.path().join("ISS-063");
        std::fs::create_dir_all(&feature_dir).unwrap();
        let target = feature_dir.join("design-r1.md");
        std::fs::write(&target, b"non-empty").unwrap();

        let contract = PhaseArtifactContract {
            artifacts: vec!["{feature}/design-r{r}.md".to_string()],
            phase_label: "review-design".to_string(),
        };
        let mut ctx = SubstitutionContext::new();
        ctx.insert("feature", "ISS-063");
        ctx.insert("r", "1");
        assert!(verify_contract(&contract, tmp.path(), &ctx).is_ok());
    }

    // ───────────────────────────────────────────────────────────────────
    // U4 — SkillFailureReason::ContractInvalid serde round-trip
    //
    // Skipped: the existing `SkillFailureReason` enum in
    // `state_machine.rs` does not derive `serde::Serialize` /
    // `serde::Deserialize` (only `Clone, Debug, PartialEq, Eq`). Per
    // task instructions, when other variants don't have serde we
    // skip the round-trip test rather than introduce serde derives
    // unilaterally. A round-trip test will be added when the enum
    // gains serde support (likely as part of an event-log persistence
    // issue, not ISS-063).
    // ───────────────────────────────────────────────────────────────────
}
