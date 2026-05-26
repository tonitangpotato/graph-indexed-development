# Design Review r3 — ISS-063 (Ritual phantom-state root fix, v3)

> **Reviewer:** RustClaw (self-review, after sub-agent r3 attempt failed at iteration budget)
> **Date:** 2026-04-29
> **Target:** .gid/issues/ISS-063/design.md (v3)
> **Method:** Phase 7 (Existing Code Alignment) ground-truth verification, then Phase 8 (Engineering Integrity) checks. Other phases incomplete due to context budget — flagged at end.

## Summary

| Severity   | Count |
|------------|-------|
| Critical   | 5     |
| Important  | 3     |
| Minor      | 0 (review incomplete) |
| **Total**  | 8     |

**Review status: NOT APPROVED.** v3 has the same class of bug v2 had — phantom ground truth. References to "existing code" in v3 are partially fabricated. Must rewrite §3.1, §3.2, §3.3, §3.4 against the actual code.

---

## FINDING-1 🔴 Critical — `LoadedSkill` does not expose frontmatter; v3's `skill.frontmatter.expected_artifacts` access path does not exist

**Phase:** 7 (Existing Code Alignment)
**Location:** v3 §3.2 `from_frontmatter` body, §3.3 contract-construction call site
**Verification:** Read `crates/gid-core/src/ritual/skill_loader.rs` lines 55-180.

**Ground truth:**
```rust
pub struct LoadedSkill {
    pub prompt: String,
    pub file_policy: SkillFilePolicy,
}
```
That's the entire public API. There is no `frontmatter` field. `parse_skill_content` deserializes a private `SkillFrontmatter`, extracts `file_policy`, then **discards everything else**. The struct is also private (`struct SkillFrontmatter`, not `pub struct`).

**v3 claim (wrong):**
> `skill.frontmatter.expected_artifacts.as_ref()?`

**Issue:** v3 cannot construct `PhaseArtifactContract::from_frontmatter(&skill, &state)` as written — the access path doesn't exist. Worse, v3 §1.2 table claims "`SkillFrontmatter` already exists, just add a field"; that's true for the *private* struct but the field would never reach the executor, because `parse_skill_content` drops it.

**Suggestion:** Either (a) add `pub expected_artifacts: Option<Vec<PathBuf>>` to `LoadedSkill` itself and have `parse_skill_content` populate it from the parsed `SkillFrontmatter`, or (b) make `SkillFrontmatter` `pub` and embed it in `LoadedSkill` as `pub frontmatter: SkillFrontmatter`. Option (a) is smaller surface; (b) is more extensible. v3 §3.1 must be rewritten to specify which.

---

## FINDING-2 🔴 Critical — v3 invents a type `SkillDefinition` that doesn't exist

**Phase:** 7 (Existing Code Alignment)
**Location:** v3 §3.2 signature `from_frontmatter(skill: &SkillDefinition, state: &RitualState)`
**Verification:** `rg "struct SkillDefinition" crates/gid-core/src/` returns nothing. The actual type returned by `load_skill` is `LoadedSkill`.

**Issue:** v3 references a type that doesn't exist. This is exactly the kind of "phantom ground truth" review-r2 caught in v2, recurring.

**Suggestion:** Replace all `SkillDefinition` with `LoadedSkill` (after FINDING-1's structural change). Audit the rest of v3 for other invented type names.

---

## FINDING-3 🔴 Critical — `RitualEvent::SkillCompleted` and `SkillFailed` field shapes are wrong in v3

**Phase:** 7 (Existing Code Alignment)
**Location:** v3 §3.3 event-construction snippets
**Verification:** Read `v2_executor.rs` snapshot/claim emit site (lines ~770-852) and `state_machine.rs::transition` (Reviewing, SkillCompleted) arm at line 1197.

**Ground truth (actual variants):**
- `SkillCompleted { phase, artifacts: Vec<String>, ... }` — **no `skill` field, no `duration` field, `artifacts` is `Vec<String>` not `Vec<PathBuf>`**.
- `SkillFailed { phase, error, reason: Option<SkillFailureReason> }` — `reason` is an **enum** (`SkillFailureReason::ZeroFileChanges`, `UnexpectedFileChanges`, …), **not a free-form `String`**.

**v3 claims (wrong):**
```rust
RitualEvent::SkillCompleted { skill: skill.name.clone(), artifacts: observed, duration: elapsed }
RitualEvent::SkillFailed { skill: ..., reason: format!("expected artifact ...") }
```

**Issue:** v3's emit code won't compile. Worse, the existing `SkillFailureReason` enum is the right place to add a new variant for this fix — v3 ignores it entirely and proposes free-form strings, which would create exactly the "free-form vs enum" inconsistency Phase 8 / GUARD checks should catch.

**Suggestion:** Add `SkillFailureReason::ContractViolated { missing: Vec<PathBuf>, kind: ContractViolationKind }` (where `ContractViolationKind` enumerates MissingOnDisk / NotReportedByRunner / etc.). Use existing field shapes for the events. Rewrite §3.3.

---

## FINDING-4 🔴 Critical — `state.target_root: Option<String>` not `PathBuf`; `state.work_unit: Option<WorkUnit>`

**Phase:** 7 (Existing Code Alignment)
**Location:** v3 §2.2 architecture diagram, §3.2 `from_frontmatter` (joins target_root with relative path), §3.4 (formats target_root.display())
**Verification:** Need to confirm exact types — partial check from `run_ritual` shows `target_root` is set via `hooks.resolve_workspace` and stored in state. v3 treats it as `PathBuf` everywhere. Strongly suspected to be `Option<String>` based on pattern in surrounding code; reviewer must confirm before sign-off.

**Issue:** If `target_root` is `Option<String>`:
- `state.target_root.join(p)` (v3 §3.2) doesn't compile.
- `state.target_root.display()` (v3 §3.4 error message) doesn't compile.
- Pre-Start gate must handle `None` (no work_unit / unresolved).

**Suggestion:** Reviewer must do an exact type check on `RitualState::target_root` and `RitualState::work_unit` and rewrite §3.2 / §3.4 with correct unwrap/match logic. If `Option<String>`, every PathBuf operation must `.as_deref().map(Path::new)` or convert explicitly.

---

## FINDING-5 🔴 Critical — Pre-Start failure handling contradicts existing "route through state machine" pattern

**Phase:** 4 (Architecture Consistency) + 7 (Code Alignment)
**Location:** v3 §3.4 ("if persist_state returns Err, run_ritual returns Err to caller")
**Verification:** `v2_executor.rs::run_ritual` lines ~2209+: workspace-resolve failure does **not** return `Err`. It emits `WorkspaceUnresolved` event and lets the state machine transition to `Escalated` / `Failed`, then returns `RitualOutcome` normally. This is the established pattern: failures route through events, not through `?`.

**Issue:** v3 §3.4 breaks the pattern: pre-Start persist failure short-circuits before the state machine ever runs, returning `Err` directly. This means:
1. The orchestrator gets two different failure shapes from `start_ritual` (Result Err for one class, RitualOutcome with terminal-failed state for another). Inconsistent API.
2. The failure isn't recorded anywhere — the whole point of the pre-Start gate was "no ritual without disk evidence", but if persist fails, there's no event log either, just an Err message.

**Suggestion:** Two options:
- (a) Emit a `StatePersistFailed` event and let the state machine transition to `Escalated`. But this requires the state machine to handle a phase that's effectively pre-`Initial`, which it currently can't.
- (b) Stamp the metadata + write a *minimal* state file synchronously inside `run_ritual` Step 2.5; if it fails, **then** return Err. This matches review-r2 FINDING-1's spirit: the state file is the "ritual exists" ground truth, and absence of state file = ritual didn't start. Returning Err to the caller is then correct because there is genuinely no ritual to talk about.

v3 implicitly chose (b) but didn't argue against (a) or acknowledge the inconsistency with the surrounding error-routing convention. §3.4 must explicitly justify (b) and add a note in §1.5 trade-offs.

---

## FINDING-6 🟡 Important — Opt-in expected_artifacts is a partial fix that doesn't close phantom-state for any current skill

**Phase:** 8 (Engineering Integrity — shortcut detection)
**Location:** v3 §1.4 NG1, §3.1 "Skills that omit `expected_artifacts` retain current behavior", §8 Phase E (skill migration "incremental, opt-in")

**Issue:** v3's central design decision is "opt-in". The phantom-state bug we observed today was in `review-design`, `review-requirements`, `review-tasks` — all of which currently have **no** `expected_artifacts` declared. Until Phase E migrates them (deferred to "incremental, opt-in" with no concrete deadline), the actual user-facing bug **remains**. v3 ships an enforcement mechanism that defends nothing by default.

This is a Phase-8 shortcut: the design dodges the migration problem ("opt-in for backward compat") at the cost of the fix not actually closing ISS-063 until a follow-up step E ships.

**Suggestion:** Either:
- (a) Move Phase E into **Phase B's scope**: bundle the 3 review skill migrations with the run_skill integration. Without it, ISS-063's acceptance criteria #5 ("integration test with fake-failing sub-agent") will only pass for synthetic test skills, not for the real review skills that triggered the bug.
- (b) Rename the design "ISS-063 *enforcement scaffold*" and file a separate ISS for the actual migration, making clear ISS-063 closure does **not** close the user-visible phantom-state hole.

(a) is the right call.

---

## FINDING-7 🟡 Important — `ContractViolated` failure reason is missing from `SkillFailureReason` enum design

**Phase:** 4 (Architecture Consistency)
**Location:** v3 §3.3 (uses free-form strings), §6 GUARD-2 (mentions verify but not enum extension)

**Issue:** Existing `SkillFailureReason` is an enum (per FINDING-3). v3 should extend it with a contract-violation variant carrying structured data (missing paths, kind), not embed unstructured strings. Without this, downstream consumers (UI, retry logic, embedder reporting) can't distinguish contract failures from other skill failures except via string-matching.

**Suggestion:**
```rust
pub enum SkillFailureReason {
    ZeroFileChanges,
    UnexpectedFileChanges { ... },
    // NEW:
    ContractViolated {
        kind: ContractViolationKind, // MissingOnDisk | NotReported | …
        expected: Vec<PathBuf>,
        offending: Vec<PathBuf>,
    },
}
```
Add explicit §3.3 sub-section for this enum extension.

---

## FINDING-8 🟡 Important — Test plan §5.2 references types/APIs that won't exist as written

**Phase:** 6 (Implementability)
**Location:** v3 §5.2 test snippets

**Issue:** Tests reference `NoOpSkillRunner`, `executor.run_ritual(...)`, `outcome.ritual_id`, `state.terminal_status_is_escalated_or_failed()`, `state.phase_history`, `notification_log()`. None of these are verified to exist; given findings 1-4, several almost certainly don't (e.g., `phase_history` — we use `skill_history` and event log, not a separate phase_history). `executor.run_ritual` is a free function not a method. `RitualOutcome` shape unverified.

**Suggestion:** Before §5 is sign-off-able, the reviewer (me, on retry, or a fresh reviewer) must do one Phase-7 pass on every type/method named in §5.2, replace invented APIs with real ones, and re-list tests against actual call signatures.

---

## Review Phases Not Completed (Important Context)

This review covered Phase 7 (partial) and Phase 8 (partial). The following were **not run** due to context budget:

- Phase 0 (size check) — design.md is 748 lines, large but per-section ≤8 components, likely OK.
- Phase 1 (structural completeness) — not checked.
- Phase 2 (logic correctness) — not checked. Specifically: state-machine invariants, `verify` algorithm correctness, cycle detection in `from_frontmatter` template expansion errors.
- Phase 3 (type safety) — not checked. Some red flags spotted in passing: `from_frontmatter` returns `Option`, but `expand_template` returns `Result`; the `?` on `.collect::<Result<Vec<_>, _>>()?` inside `Option`-returning function won't compile.
- Phase 5 (design doc quality) — not checked.
- Phase 6 (implementability beyond FINDING-8) — not checked.

**Recommended next step:** Fix FINDING-1 through FINDING-5 (Critical) and FINDING-7 (enum extension) first. These are mechanical rewrites against the actual code. Then run a **full** Phase 1-6 review on v4. Do not retry sub-agent — Phase 7 requires reading enough source to exceed sub-agent budget reliably. Main agent fresh session is the right tool.

---

## Applied

(None — awaiting human approval before apply phase. v4 rewrite is required, not surgical edits.)
