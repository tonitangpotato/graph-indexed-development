# Design Review r2 — ISS-063 (Ritual phantom-state root fix, v2)

> **Reviewer:** claude-code sub-agent (review-design skill)
> **Date:** 2026-04-29
> **Target:** .gid/issues/ISS-063/design.md (v2)
> **Requirements:** .gid/issues/ISS-063/issue.md
> **Previous review:** .gid/issues/ISS-063/reviews/design-r1.md (of v1)
> **Method:** 36-check review-design skill, depth=full

## Summary

| Severity   | Count |
|------------|-------|
| Critical   | 4     |
| Important  | 5     |
| Minor      | 2     |
| **Total**  | 11    |

**Recommendation:** Needs major revision before implementation. The four critical findings (FINDING-1 through FINDING-4) all share a common root cause: **the design was written without grounding in the existing codebase's types and infrastructure.** The existing `RitualState`, `WorkUnitResolver`/`resolve_workspace`, `RitualHooks::persist_state`, and embedder-managed approval timer already provide 60-70% of what the design proposes. A v3 should be a surgical extension of these existing systems, not a parallel architecture.

**Implementation confidence:** Low — an implementer following this design literally would create duplicate/conflicting subsystems. The *goals* (G1-G5) are correct and well-motivated; the *components* (§3.1-3.4) need to be rebuilt on top of existing infrastructure.

---

## FINDING-1 🔴 Critical — Design defines a new `RitualState` that conflicts with the existing `RitualState` (40+ fields)

**Check:** #32 (Conflicts with existing architecture), #29 (Ground truth verification)

**Section:** §3.1 `RitualState` definition

The design defines:

```rust
pub struct RitualState {
    pub id: String,
    pub work_unit: WorkUnit,
    pub target_root: PathBuf,
    pub created_at: DateTime<Utc>,
    pub phases: Vec<PhaseRecord>,
    pub current_phase: Option<String>,
}
```

The existing `RitualState` at `state_machine.rs:164` has **~30 fields** including `phase: RitualPhase`, `task`, `target_root: Option<String>`, `work_unit: Option<WorkUnit>`, `project`, `strategy`, `verify_retries`, `phase_retries`, `review_target`, `triage_size`, `phase_tokens`, `review_round`, `transitions`, `adapter_pid`, `status`, `persist_degraded`, etc.

These are **completely incompatible**:

1. The existing `RitualState` is the central data type consumed by `transition()` (state_machine.rs:976), `V2Executor`, `NoopHooks`, `run_ritual()`, and dozens of tests. It has `#[derive(Serialize, Deserialize)]` and existing state files on disk conform to its schema.

2. The design's `RitualState` replaces `phase: RitualPhase` (an enum) with `phases: Vec<PhaseRecord>` (a list) and `current_phase: Option<String>` — a fundamentally different state model (phase-list vs single-active-phase FSM).

3. The design's `RitualState` drops ~25 existing fields (`strategy`, `verify_retries`, `phase_retries`, `review_target`, `review_round`, `transitions`, `adapter_pid`, `status`, `persist_degraded`, etc.) that are actively used throughout the codebase.

4. The `target_root` field changes from `Option<String>` (existing) to `PathBuf` (design), and `work_unit` changes from `Option<WorkUnit>` to `WorkUnit` (non-optional). This breaks serde compat with existing state files.

**Impact:** Implementing this struct as specified would either (a) shadow/replace the existing `RitualState`, breaking all existing state machine logic, or (b) introduce a second struct with the same name, causing confusion. Neither is acceptable.

**Suggested fix:** The design should NOT define a new `RitualState`. Instead:

- Extend the existing `RitualState` with any new fields needed (e.g., `phase_artifacts: HashMap<String, PhaseRecord>` or similar).
- `PhaseRecord` can be a new type, but it should be stored as part of the existing state, not replace it.
- The `RitualStateStore` should wrap the existing `NoopHooks::persist_state` / `RitualHooks::persist_state` pattern, not introduce a parallel persistence path.
- If the intent is that `RitualStateStore` manages a *separate* state file alongside the existing one, that must be stated explicitly — but then the design must explain how two state files stay in sync.

---

## FINDING-2 🔴 Critical — `PathResolver` duplicates existing `WorkUnitResolver` / `RegistryResolver` / `resolve_workspace`

**Check:** #26 (Similar functionality already exists), #32 (Conflicts with existing architecture)

**Section:** §3.2 PathResolver

The design proposes:

```rust
pub struct PathResolver {
    registry: Arc<ProjectRegistry>,
}
impl PathResolver {
    pub fn resolve(&self, work_unit: &WorkUnit) -> Result<ResolvedPaths>;
}
```

The codebase **already has this exact functionality** in two layers:

1. **`WorkUnitResolver` trait + `RegistryResolver` struct** (work_unit.rs:53-91): `RegistryResolver::resolve(&self, unit: &WorkUnit) -> Result<PathBuf>` — looks up project in `ProjectRegistry`, returns the project root path. Production implementation via `RegistryResolver::load_default()`.

2. **`RitualHooks::resolve_workspace(&self, work_unit: &WorkUnit) -> Result<PathBuf, WorkspaceError>`** (hooks.rs:85): the hook that `run_ritual` calls at startup (v2_executor.rs:2209). It resolves workspace, and `run_ritual` caches the result in `state.target_root`.

3. **`validate_resolved_root(root: &Path) -> Result<()>`** (work_unit.rs:95): validates the resolved path exists and has `.gid/`.

The existing flow in `run_ritual()` (v2_executor.rs:2200-2214):
```
hooks.resolve_workspace(&work_unit) → path
state.target_root = Some(path)
```

The design's `PathResolver.resolve()` returns `ResolvedPaths { target_root, state_dir, artifacts_root }` — the extra fields (`state_dir`, `artifacts_root`) are trivially derived from `target_root` and don't justify a new component.

**Impact:**
- Introducing `PathResolver` alongside `WorkUnitResolver`/`RegistryResolver`/`resolve_workspace` creates two parallel path-resolution systems. Callers would need to know which one to use.
- The design's §3.2 rationale ("prevents CWD leaking") is already achieved by the existing `resolve_workspace` → `target_root` cache pattern.

**Suggested fix:**

- Remove §3.2 `PathResolver` entirely.
- State that path resolution uses the existing `WorkUnitResolver` / `resolve_workspace` hook, which already resolves `work_unit → target_root`.
- If `state_dir` and `artifacts_root` derivation is needed, add helper methods on the existing `RitualState` (e.g., `fn state_dir(&self) -> PathBuf { PathBuf::from(self.target_root.as_ref().unwrap()).join(".gid/runtime/rituals") }`).
- Reference the existing code paths by file+line so an implementer knows where to integrate.

---

## FINDING-3 🔴 Critical — `RitualStateStore` duplicates the existing `RitualHooks::persist_state` mechanism

**Check:** #26 (Similar functionality already exists), #32 (Conflicts with existing architecture)

**Section:** §3.1 RitualStateStore

The design proposes `RitualStateStore` with atomic write (serialize → write `.tmp` → rename) pattern. The codebase **already has this exact mechanism**:

`NoopHooks::persist_state` (hooks.rs:255-264):
```rust
async fn persist_state(&self, state: &RitualState) -> std::io::Result<()> {
    std::fs::create_dir_all(&self.persist_dir)?;
    let final_path = self.persist_dir.join(format!("{}.json", state.id));
    let tmp_path = self.persist_dir.join(format!(".{}.json.tmp", state.id));
    let json = serde_json::to_string_pretty(state).map_err(std::io::Error::other)?;
    std::fs::write(&tmp_path, json)?;
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}
```

Additionally:
- `V2Executor::persist_state` (v2_executor.rs:246) wraps this with retry logic and emits `StatePersistFailed` on exhaustion.
- The `run_ritual` entry point (v2_executor.rs:2200+) already calls `persist_state` after workspace resolution and state setup.
- The existing pattern writes to `<persist_dir>/<ritual_id>.json` — where `persist_dir` is hook-configurable (embedders choose the directory).

The design's `RitualStateStore` introduces a **parallel persistence path** (`RitualStateStore::create` / `RitualStateHandle::update`) that doesn't go through `RitualHooks::persist_state`. This means:

1. The `V2Executor`'s retry wrapper (ISS-050/ISS-052) would be bypassed.
2. The `StatePersistFailed` event (and its two-mode Boundary/Periodic handling) would never fire.
3. Embedders that override `persist_state` (e.g., for network-backed storage) would not see `RitualStateStore`'s writes.
4. The Mutex on `RitualStateHandle` conflicts with the existing single-threaded executor loop (executor acquires no lock; state is passed by mutable reference through the transition function).

**Suggested fix:**

- Remove `RitualStateStore` and `RitualStateHandle` as new types.
- State Goal G1 ("state file anchored to disk") is **already achieved** by the existing `persist_state` pattern — `run_ritual` calls `persist_state` after every transition.
- If the design's intent is to ensure `persist_state` is called **before any phase runs** (not just after transitions), add that as a new step in `run_ritual` between workspace resolution and the first transition — using the existing `persist_state` call, not a new subsystem.
- If the concern is that `persist_state` can silently fail (and the executor degrades instead of halting), the fix is to tighten the existing `StatePersistFailed` handling for initial-write failures — not to create a parallel path.

---

## FINDING-4 🔴 Critical — `AutoApplyTimer` does not exist in gid-core; design modifies a phantom component

**Check:** #29 (Ground truth verification), #1 (Every type fully defined)

**Section:** §3.4 AutoApplyTimer

The design says: *"existing component, modified"* and provides pseudocode for `AutoApplyTimer::fire()` with `self.state_store.reload()`, `self.review_phase`, `self.apply_inner()`.

**There is no `AutoApplyTimer` anywhere in gid-core.** Verified:
```
grep -rn "AutoApplyTimer\|auto_apply_timer\|struct.*Timer\|timer.*fire" crates/gid-core/src/ritual/ → 0 hits
```

The "auto-apply after 3 minutes" behavior is implemented as:
1. The state machine transitions `(Reviewing, SkillCompleted)` → `WaitingApproval` and emits `Notify` with the "3 minutes" message (state_machine.rs:1205).
2. The **embedder** (rustclaw, not gid-core) manages the 3-minute timeout externally and then feeds `UserApproval { approved }` back into the state machine.
3. The state machine transitions `(WaitingApproval, UserApproval)` → emits `ApplyReview { approved }` action.
4. The executor handles `ApplyReview` in its action dispatch loop (v2_executor.rs:403).

There is no `fire()` method, no `reload()`, no `apply_inner()`, no `self.state_store` on a timer. The timer lives entirely outside gid-core's boundary.

**Impact:**
- §3.4's modification target doesn't exist — the implementation cannot be applied.
- The design's G4 (re-verify artifacts at timer fire time) cannot be implemented where the design says. The re-verification would need to happen either:
  (a) in the embedder's timer callback (before sending `UserApproval`), or
  (b) in the state machine's `(WaitingApproval, UserApproval)` transition, or
  (c) in the executor's `ApplyReview` action handler (v2_executor.rs:403).

**Suggested fix:**

- Remove §3.4 `AutoApplyTimer` entirely.
- Replace with a description of where re-verification actually goes. The cleanest option is (c): in the executor's `ApplyReview` action handler, before applying, verify that the review file still exists on disk. If missing, emit a `SkillFailed`-equivalent event instead of applying. Show the actual code location (v2_executor.rs:403) and the modification.
- Update §6 GUARD-2 to reference the actual code path, not a phantom component.

---

## FINDING-5 🟡 Important — `PhaseArtifactContract` doesn't specify integration point with existing `run_skill` / `file_policy` / `file_snapshot` pipeline

**Check:** #21 (Ambiguous prose), #32 (Conflicts with existing architecture)

**Section:** §3.3 PhaseArtifactContract

The `PhaseArtifactContract` fills a genuine gap: the existing `file_policy` mechanism checks "did the runner produce *some* file changes?" but not "did it produce the *specific expected* artifacts?" (e.g., review-r1.md). This is a valid new component.

However, the design doesn't specify how it integrates with the existing pipeline:

1. **Where is the contract declared?** The design says "each phase declares the artifacts it will produce" but doesn't show where this declaration comes from. Is it hardcoded per phase? Derived from `SkillDefinition`? Computed from `work_unit` + phase name? The existing `skill_loader` has `SkillFilePolicy` but no per-artifact expectations.

2. **Where does verification run?** The architecture diagram shows "3. PhaseArtifactContract::verify()" after "2. Run skill" — but `run_skill` already contains the `file_snapshot::diff` + `file_policy` check (v2_executor.rs:770-840) that produces `SkillCompleted` or `SkillFailed`. Does `PhaseArtifactContract::verify` run:
   - Inside `run_skill`, after the snapshot diff? (Then it's part of the same function)
   - After `run_skill` returns, before the event reaches the state machine? (Then who calls it?)
   - In the executor's action dispatch loop? (Then it wraps a different layer)

3. **Two-verification-path risk:** If `PhaseArtifactContract::verify` runs alongside `file_snapshot::diff`, there are now two parallel verification systems. If they disagree (snapshot says changes exist, contract says expected artifact is missing), which takes precedence?

4. **The `observed` parameter source is unclear.** The `verify(&self, observed: &[PathBuf])` signature takes observed paths — but where do they come from? From `SkillCompleted.artifacts`? From the file_snapshot diff? The design says both "runner reported" and "SkillCompleted set" but these may differ (see v1 FINDING-6: `SkillCompleted.artifacts` comes from disk diff when file_policy=Required, from runner self-report when Optional).

**Suggested fix:**

- Add a "§3.3.1 Integration point" subsection that shows the exact code flow:
  ```
  run_skill():
    1. Take file snapshot (existing)
    2. Call LLM (existing)
    3. Diff snapshot (existing) → produces artifact list
    4. file_policy check (existing) → may produce SkillFailed
    5. NEW: PhaseArtifactContract::verify(expected, diff_artifacts)
       → may produce SkillFailed { reason: ArtifactsMissingOnDisk }
    6. Construct SkillCompleted (existing)
  ```
- Specify where `expected_artifacts` comes from. One clean option: add an `expected_artifacts: Vec<String>` field to `SkillDefinition` (alongside `file_policy`), populated from the skill YAML frontmatter.
- Clarify the `observed` parameter: it should be the `artifact_strings(&diff)` output from step 3, not the runner's `artifacts_created`.

---

## FINDING-6 🟡 Important — Design says "ritual halts" on artifact mismatch, but existing state machine retries SkillFailed before escalating

**Check:** #5 (State machine invariants), #33 (Simplification vs completeness)

**Section:** §3.3 Outcome routing, §4 Failure modes table

The design repeatedly states that `MissingOnDisk` → "ritual halts" / "No timer arm" / "Ritual aborted." But the existing state machine handles `SkillFailed` with a retry loop:

```rust
(Reviewing, SkillFailed { error, .. }) => { /* retry logic */ }
(WritingRequirements, SkillFailed { error, .. }) if state.retries_for("requirements") < 2 => { /* retry */ }
// ... etc for each phase
(phase, SkillFailed { error, .. }) => { /* retries exhausted → Escalated */ }
```

So the actual behavior when `PhaseArtifactContract::verify` fails and produces `SkillFailed`:

1. **First failure**: state machine retries the skill phase (up to 2 retries).
2. **After 2 retries**: state machine transitions to `Escalated` (not `Failed` — there is no `Failed` terminal state in the current FSM; it uses `Escalated`).
3. During retries, the skill runs again — if the underlying runner is a persistent no-op, all retries will fail identically, wasting 2 LLM calls.

This is not wrong — retrying makes sense for transient failures (e.g., network glitch during write). But:
- The design should acknowledge the retry behavior instead of claiming "halts."
- For the `ArtifactsMissingOnDisk` failure reason specifically, retrying may be wasteful (the runner will likely no-op again). The design could add `ArtifactsMissingOnDisk` to a "no-retry" exception list, or accept that 2 retries are cheap insurance.
- The §5 test must account for this: the no-op runner will be called 3 times (1 initial + 2 retries) before the phase status is `Escalated`, not `Failed`.

**Suggested fix:**

- In §3.3 outcome routing, replace "ritual halts" with "ritual retries the skill phase per existing retry policy (up to 2 retries), then escalates if all attempts fail."
- In §4 failure modes table, update "Ritual halts at phase boundary" to "Ritual retries, then escalates."
- In §5 test, assert `PhaseStatus::Escalated` (or whatever the existing terminal state is), not `PhaseStatus::Failed`.
- Optionally: recommend that `ArtifactsMissingOnDisk` be treated as a non-retriable failure (add to the state machine as a fast-path to Escalated), since retrying a no-op is pointless. But this is a design choice, not a bug.

---

## FINDING-7 🟡 Important — §5 test plan references non-existent types and helpers (`NoOpSkillRunner`, `run_phase`, `timer_was_armed`, `test_registry_with`)

**Check:** #22 (Missing helpers), #29 (Ground truth verification)

**Section:** §5 Integration test plan

The test fixtures reference types/functions that don't exist in the codebase:

- `NoOpSkillRunner` — no such type exists (verified: `grep -rn "NoOp.*Runner\|noop.*runner" crates/gid-core/` → 0 hits). The existing test infrastructure uses `MockLlmClient` / `NoopHooks` with configurable `llm_script` closures (v2_executor.rs:3034+), not standalone runner types.
- `run_phase(&runner, &contract, &state_store)` — no such function. Phases are run through the `V2Executor`'s internal `run_skill` method, which is not public.
- `timer_was_armed(&state)` — no such function. Timer arming is an embedder concern (see FINDING-4).
- `test_registry_with("fake-proj", target.path())` — no such helper. The existing `StubResolver` (work_unit.rs:162) takes a fixed path, not a project→path mapping.
- `state_store.reload()` — `RitualStateStore` doesn't exist (FINDING-3).

The test assertions (`PhaseStatus::Failed`, `phase.failure_reason`) reference the design's new `PhaseRecord` type, not existing types.

**Suggested fix:** Rewrite §5 tests to use the existing test infrastructure:
- Use `NoopHooks` with a `llm_script` that returns empty output (simulating a no-op runner).
- Call `run_ritual()` (the existing public entry point) with appropriate initial state.
- Assert on the existing `RitualState.phase` (should be `Escalated` after retries exhausted) and `RitualState.status`.
- For the cross-workspace test, use `StubResolver` or a custom `WorkUnitResolver` impl pointing to a tempdir.

---

## FINDING-8 🟡 Important — v2 drops v1's FINDING-7 (acceptance criteria #3-4: cross-workspace state file location) without resolving it

**Check:** #33 (Simplification vs completeness), #35 (Purpose alignment)

**Section:** §1.2 Goals, §7 Out of scope

ISS-063 acceptance criteria #3-4:
> - Ritual state file (`<project>/.gid/runtime/rituals/r-<id>.json`) is created at ritual start
> - Cross-workspace ritual writes state file under the **target project's** `.gid/runtime/rituals/`

v1 review FINDING-7 flagged that NG1 silently dropped these criteria. v2 §3.1 adds `RitualStateStore` writing to `<target_root>/.gid/runtime/rituals/<id>.json`, which appears to address the criteria.

**However**, the existing `persist_state` in `NoopHooks` (hooks.rs:255) already writes to `<persist_dir>/<ritual_id>.json`, and `run_ritual` (v2_executor.rs:2214) already caches `target_root` from `resolve_workspace`. The cross-workspace path bug (state file written to caller's dir instead of target's) is a `persist_dir` configuration issue — `NoopHooks` is initialized with whatever `persist_dir` the embedder provides.

The design should:
1. Verify whether `persist_dir` is currently set to the caller's workspace or the resolved `target_root`. If the former, the fix is to derive `persist_dir` from `state.target_root` instead of the constructor argument.
2. This is a one-line fix in the hooks initialization, not a new `RitualStateStore` subsystem.

**Suggested fix:** Add a ground-truth check: grep for where `NoopHooks::new` / `persist_dir` is set by the embedder. If it's hardcoded to `caller_workspace/.gid/runtime/rituals/`, change it to derive from the resolved `target_root`. Document this as the cross-workspace fix.

---

## FINDING-9 🟡 Important — v2 removal of v1's `verify_artifacts_or_fail` is architecturally correct but `PhaseArtifactContract` re-introduces the same idea under a different name without acknowledging v1 FINDING-6

**Check:** #31 (Root fix vs patch), #30 (Technical debt)

**Section:** §1 Overview (v2 rationale), §3.3

v1 proposed `verify_artifacts_or_fail` — a post-hoc stat check wrapping `SkillCompleted`. v1 FINDING-6 questioned whether this was root-fixing or patching, since `SkillCompleted.artifacts` already comes from disk diff for `file_policy: Required` skills.

v2 addresses this by reframing as "upfront declaration + post-condition verification" (PhaseArtifactContract). This is architecturally better — but v2 doesn't resolve FINDING-6's core question: **for `file_policy: Required` skills, the disk diff already guarantees artifact presence. The contract is redundant for this path.**

The gap is in the `file_policy: Optional` path (v2_executor.rs ~line 843), where `SkillCompleted.artifacts` comes from `result.artifacts_created` (runner self-report, not disk truth). The PhaseArtifactContract's real value is closing THIS path — but the design doesn't distinguish the two cases.

**Suggested fix:** Add a subsection explaining:
- For `file_policy: Required` — contract is defense-in-depth (snapshot diff already ensures disk truth)
- For `file_policy: Optional` — contract is the primary gate (runner self-report is untrusted)
- For the review skill specifically — what is its `file_policy`? If `Required`, FINDING-6's concern is already handled by existing code and the contract is belt-and-suspenders.

---

## FINDING-10 🟢 Minor — `PhaseStatus` enum referenced but never defined

**Check:** #1 (Every type fully defined)

**Section:** §3.1 PhaseRecord

`PhaseRecord.status: PhaseStatus` mentions variants `Pending, Running, Done, Failed` in a comment but never provides a formal definition. This is a small doc gap — an implementer would define it from context, but for completeness it should have an explicit enum block.

**Suggested fix:** Add:
```rust
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum PhaseStatus { Pending, Running, Done, Failed }
```

---

## FINDING-11 🟢 Minor — §3.3 `VerificationOutcome::NotReportedByRunner` treats file-exists-but-unreported as failure, which may be too strict

**Check:** #33 (Simplification vs completeness)

**Section:** §3.3 Outcome routing

If an expected artifact exists on disk but the runner didn't include it in its reported list, the design treats this as a failure (`NotReportedByRunner → same as MissingOnDisk`). But the file IS on disk — the phase's post-condition ("expected artifacts exist") is satisfied. Failing here means a runner that writes the correct file but has a reporting bug causes the ritual to halt, even though the work was done.

**Suggested fix:** Consider treating `NotReportedByRunner` as a warning (like `UndeclaredButReported`) rather than a hard failure. The ground truth is disk state, not runner reports. If the design intentionally wants contract strictness, document why runner-reporting accuracy matters beyond disk truth.

---

## ✅ Passed Checks

- **Check #0** (Document size): 4 components in §3 — well under the 8-component threshold ✅
- **Check #2** (References resolve): All §-references (§3.x, §5, §6, §7, §8) resolve to existing sections ✅
- **Check #3** (Dead definitions): All defined types are referenced in logic/tests ✅
- **Check #4** (Naming consistency): `target_root`, `state_file`, `PhaseArtifactContract` used consistently throughout ✅
- **Check #6** (Data flow): Fields written upstream are read downstream; no stale-data issues in the proposed flow ✅
- **Check #7** (Error handling): Every operation has an explicit failure path; no silent swallowing ✅
- **Check #8** (String operations): No string slicing on user/LLM text ✅
- **Check #9** (Integer overflow): No counter increments without bounds ✅
- **Check #10** (Option/None): No `.unwrap()` on optional values ✅
- **Check #11** (Match exhaustiveness): VerificationOutcome 4 variants all handled ✅
- **Check #12** (Ordering sensitivity): No guard-order-dependent chains ✅
- **Check #13** (Separation of concerns): IO isolated to verify/store; logic is pure ✅
- **Check #14** (Coupling): Events carry observed data, not derived state ✅
- **Check #15** (Config vs hardcoding): State file path matches existing convention in `NoopHooks::persist_state` ✅
- **Check #16** (API surface): Only `PhaseArtifactContract` + `VerificationOutcome` are truly new public types (given FINDINGs 1-4) — minimal ✅
- **Check #17** (Goals/non-goals): G1-G5 and NG1-NG4 are explicit and properly scoped ✅
- **Check #18** (Trade-offs): §1.4 documents 3 trade-offs with clear rationale ✅
- **Check #19** (Cross-cutting): §4 failure modes + §6 guards cover security/observability ✅
- **Check #20** (Abstraction level): Pseudocode is at appropriate design-level detail ✅
- **Check #23** (Dependency assumptions): chrono, tokio, serde — all already in the dependency tree ✅
- **Check #25** (Testability): Test plan uses real filesystem (tempdir), amenable to unit testing ✅
- **Check #28** (Feature flag/rollout): §8 implementation phases are independently shippable ✅
- **Check #30** (Technical debt): No "clean up later" / "temporary solution" phrasing. Design is presented as permanent ✅
- **Check #34** (Breaking-change risk): v2 does not add new enum variants to existing types (unlike v1). No breaking changes to external matchers ✅

---

## 📋 Path Traces

**Happy path**: start_ritual → PathResolver.resolve → RitualStateStore.create (writes state file) → Phase 1: declare contract → run skill → PhaseArtifactContract.verify → Ok → state file updated to Done → advance to next phase → ... → all phases done → timer fires → re-verify → apply ✅

**Phantom-state path** (the ISS-063 bug): start_ritual → PathResolver.resolve → RitualStateStore.create → Phase: declare contract (expected: review-r1.md) → run skill (no-op runner) → PhaseArtifactContract.verify → MissingOnDisk → SkillFailed → retry (x2) → Escalated. Timer never armed because phase never reached WaitingApproval ✅

**Cross-workspace path**: work_unit.project="engram" → PathResolver resolves to /engram/ → state file written at /engram/.gid/runtime/rituals/<id>.json → artifacts verified under /engram/ ✅ (correct in design; but PathResolver duplicates existing mechanism — FINDING-2)

**State file write failure**: RitualStateStore.create → IO error → start_ritual returns Err → no ritual starts → no phantom state possible ✅

**Artifact vanishes before timer**: Phase completes → timer armed → 3 min passes → timer.fire() → re-verify → artifact missing → abort with error ✅ (but AutoApplyTimer doesn't exist — FINDING-4)

---

<!-- FINDINGS -->

## Applied

(None — awaiting human approval before apply phase.)
