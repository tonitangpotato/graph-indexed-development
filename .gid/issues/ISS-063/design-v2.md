# Design: ISS-063 — Ritual phantom-state root fix

> **v2 (2026-04-29)** — supersedes design-v1.md.
> v1 attacked a narrow surface (artifact-list lying); review FINDING-6 surfaced that the real root cause is deeper: rituals run entirely in memory with no disk-persisted state and no cross-workspace path resolution. v2 redesigns around **state-file-as-ground-truth**.

## §1 Overview

### 1.1 Root cause (from ISS-063 Five Whys)

A ritual reports phase progress and fires the auto-apply timer even when:
- the ritual state file was never written to disk,
- no expected artifact files exist on disk,
- the underlying skill runner was a no-op stub or wrote to a wrong path.

The root cause is **not** a single bug — it's a structural absence:

1. There is no on-disk record that the ritual ever started. State lives in memory.
2. There is no cross-workspace path resolution: when `work_unit.project = "engram"`, the runner has no consistent way to compute `target_root/.gid/runtime/rituals/<id>.json`.
3. There is no phase post-condition that checks disk against the phase's promise. `SkillCompleted` is a runner-self-report, not a fact.
4. The auto-apply timer fires from in-memory state without re-verifying disk.

Each of these alone is harmless; together they produce a "phantom ritual" — user-visible state that has no disk reality.

### 1.2 Goals

- **G1** — Ritual lifecycle is anchored to a state file. No state file = ritual is not running.
- **G2** — Cross-workspace rituals (`work_unit.project = X`) write state and read/verify artifacts under X's project root, not the caller's workspace.
- **G3** — Each phase declares the artifacts it will produce. Phase completion is gated on disk-verifying those artifacts.
- **G4** — The auto-apply timer re-verifies artifact existence at fire time. A vanished artifact aborts auto-apply with a loud error.
- **G5** — There exists an integration test that proves: when a sub-agent silently no-ops, the ritual halts at the phase boundary, does not advance, does not arm the timer.

### 1.3 Non-goals

- **NG1** — Fixing the upstream sub-agent path propagation (covered by ISS-062). v2 ensures the ritual *detects* path mismatches; it does not eliminate them at the sub-agent layer.
- **NG2** — Redesigning the SkillRunner trait or file_policy semantics (FINDING-6 confirmed they're sound for `required` skills). v2 builds on top of them.
- **NG3** — Generalized "trust no runner" verification for all skill kinds. v2 only adds the disk-verification gate; runners with `file_policy: required` continue to use disk-diff snapshots, which already cannot lie.
- **NG4** — UI/notification redesign. v2 fixes the data layer; user-facing messages will be correct as a consequence.

### 1.4 Trade-offs

- **State file write on every phase transition vs in-memory only**: v2 chooses disk persistence. Cost: ~2-5ms per transition on local SSD; rituals do not run in hot loops. Benefit: state is recoverable, inspectable, and auditable.
- **Phase declares expected artifacts upfront vs runner reports them after**: v2 chooses upfront declaration (in `PhaseArtifactContract`). Cost: phase definitions become slightly more verbose. Benefit: post-condition check has something to verify against; runners cannot retroactively redefine what they were supposed to produce.
- **Strict halt on artifact mismatch vs continue-with-warning**: v2 chooses strict halt. Cost: noisy failures during development. Benefit: phantom rituals become impossible — the symptom that motivated this issue.

## §2 Architecture

```
                    ┌─────────────────────────────────────────────────┐
                    │              start_ritual(work_unit)             │
                    └──────────────────────┬──────────────────────────┘
                                           │
                            ┌──────────────▼───────────────┐
                            │   PathResolver               │
                            │   work_unit → target_root    │
                            │   target_root → state_path   │
                            └──────────────┬───────────────┘
                                           │
                            ┌──────────────▼───────────────┐
                            │   RitualStateStore::create   │
                            │   - writes state file        │  ← if this fails,
                            │   - returns Handle           │     ritual does not start
                            └──────────────┬───────────────┘
                                           │
                                           ▼
                            ┌──────────────────────────────┐
                            │   For each phase:            │
                            │                              │
                            │   1. Declare contract        │
                            │      (expected_artifacts)    │
                            │      → write to state file   │
                            │                              │
                            │   2. Run skill               │
                            │      (existing path,         │
                            │       file_policy enforced)  │
                            │                              │
                            │   3. PhaseArtifactContract   │
                            │      ::verify()              │
                            │      → fs::metadata each     │
                            │        expected artifact     │
                            │      → match against         │
                            │        SkillCompleted set    │
                            │                              │
                            │   4. State file: phase=done  │
                            └──────────────┬───────────────┘
                                           │
                                           ▼
                            ┌──────────────────────────────┐
                            │   AutoApplyTimer::fire       │
                            │   - re-read state file       │
                            │   - re-verify artifacts      │
                            │   - apply OR halt loudly     │
                            └──────────────────────────────┘
```

### 2.1 Component boundary

- **PathResolver** (§3.2) — pure function. Input: `work_unit`. Output: `target_root` and derived paths. No IO except registry lookup.
- **RitualStateStore** (§3.1) — owns the state file lifecycle. Atomic write, fsync, rename pattern.
- **PhaseArtifactContract** (§3.3) — small value type. Carries `expected_artifacts: Vec<PathBuf>` per phase. Verification method does `fs::metadata` checks.
- **AutoApplyTimer** (§3.4) — existing component, modified. Adds re-verification step before firing.

The four pieces are sequenced strictly. `RitualStateStore::create` cannot be skipped; if it returns Err, `start_ritual` returns Err. There is no in-memory fallback.

## §3 Components

### 3.1 RitualStateStore

**Purpose**: own the on-disk state file that is the ground truth for "ritual is running."

**Type**:

```rust
pub struct RitualStateStore {
    path: PathBuf,  // <target_root>/.gid/runtime/rituals/<id>.json
}

pub struct RitualStateHandle {
    store: Arc<RitualStateStore>,
    state: Mutex<RitualState>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct RitualState {
    pub id: String,
    pub work_unit: WorkUnit,
    pub target_root: PathBuf,
    pub created_at: DateTime<Utc>,
    pub phases: Vec<PhaseRecord>,
    pub current_phase: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PhaseRecord {
    pub name: String,
    pub status: PhaseStatus,  // Pending, Running, Done, Failed
    pub expected_artifacts: Vec<PathBuf>,
    pub observed_artifacts: Vec<PathBuf>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub failure_reason: Option<String>,
}
```

**Lifecycle**:

- `RitualStateStore::create(target_root, ritual_id, initial_state) -> Result<RitualStateHandle>`
  - Computes `path = target_root.join(".gid/runtime/rituals").join(format!("{ritual_id}.json"))`
  - `tokio::fs::create_dir_all(parent)` — creates `runtime/rituals/` if missing.
  - Atomic write: serialize state → write to `<path>.tmp` → fsync → rename to `<path>`.
  - Returns Err if any step fails. **Caller (start_ritual) must propagate this Err and not start the ritual.**

- `RitualStateHandle::update<F>(&self, f: F) -> Result<()>` where `F: FnOnce(&mut RitualState)`
  - Acquires the mutex, applies the closure, atomic-writes the new state.
  - Used for every transition (phase start, phase end, artifact observation).

- `RitualStateStore::load(path) -> Result<RitualStateHandle>`
  - Reads existing state file. Used for ritual recovery and timer re-verification.

**Failure modes**:

- `target_root/.gid/runtime/rituals/` cannot be created (permission, disk full): `create` returns Err. `start_ritual` returns "Cannot start ritual: failed to write state file at <path>: <io_error>". User-visible.
- Atomic rename fails mid-update: previous state file is intact (rename is atomic on POSIX). Caller sees Err and can retry the transition.

### 3.2 PathResolver

**Purpose**: deterministically map `work_unit` to `target_root` and all derived paths.

**Type**:

```rust
pub struct PathResolver {
    registry: Arc<ProjectRegistry>,
}

impl PathResolver {
    pub fn resolve(&self, work_unit: &WorkUnit) -> Result<ResolvedPaths>;
}

pub struct ResolvedPaths {
    pub target_root: PathBuf,         // /Users/potato/clawd/projects/engram
    pub state_dir: PathBuf,            // <target_root>/.gid/runtime/rituals
    pub artifacts_root: PathBuf,       // <target_root>  (artifacts are relative to this)
}
```

**Behavior**:

- `WorkUnit::Issue { project, id }` or `Feature { project, .. }` or `Task { project, .. }`:
  - Looks up `project` in `~/.config/gid/projects.yml` via `ProjectRegistry`.
  - If not found → `Err("project '{project}' not in registry; add it via `gid project add`")`.
  - On success → returns `ResolvedPaths` with `target_root` from registry.

- All path consumers (state store, artifact verification, auto-apply) **must** use `ResolvedPaths` — no path is constructed ad-hoc from `std::env::current_dir()` or the caller's workspace.

**Why a separate component**: prevents "the caller's CWD leaking into ritual state" (Five Whys #4 — runner takes a fallback codepath under cross-workspace conditions). With PathResolver, there is exactly one place that decides "where does this ritual live", and it's deterministic from `work_unit`.

### 3.3 PhaseArtifactContract

**Purpose**: phase-level pre/post-condition. Each phase declares what it will produce; the executor verifies on completion.

**Type**:

```rust
pub struct PhaseArtifactContract {
    pub phase_name: String,
    pub expected_artifacts: Vec<PathBuf>,  // absolute paths under target_root
}

impl PhaseArtifactContract {
    pub async fn verify(
        &self,
        observed: &[PathBuf],
    ) -> Result<VerificationOutcome>;
}

pub enum VerificationOutcome {
    Ok,
    MissingOnDisk(Vec<PathBuf>),       // declared, runner reported, but fs::metadata fails
    NotReportedByRunner(Vec<PathBuf>), // declared, exists on disk, but runner didn't list it
    UndeclaredButReported(Vec<PathBuf>), // runner reported a path not in expected set
}
```

**Verification logic**:

```
for each path in self.expected_artifacts:
    if !tokio::fs::metadata(path).await.is_ok():
        → MissingOnDisk
    else if path not in observed:
        → NotReportedByRunner (still a failure: contract violated)

for each path in observed:
    if path not in self.expected_artifacts:
        → UndeclaredButReported (warning: phase produced unplanned artifacts)
```

**Outcome routing**:

- `Ok` → phase completes, state file updated to `Done`, executor advances.
- `MissingOnDisk` → phase fails, state file updated to `Failed { reason: "expected artifact missing: <path>" }`, ritual halts. **No timer arm.**
- `NotReportedByRunner` → same as `MissingOnDisk` (treat as contract violation).
- `UndeclaredButReported` → phase completes (`Ok`), but emits a warning log + records the surprise paths in `observed_artifacts`. Does not halt.

**Why declare expected upfront**: FINDING-6 showed that `SkillCompleted.artifacts` for `file_policy: required` skills is disk-derived and cannot lie. But a runner can still produce *zero* artifacts (no diff = empty list) and report success. The contract closes that gap: zero observed where N expected = halt.

### 3.4 AutoApplyTimer

**Purpose** (existing component, modified): when a review phase completes, arm a timer that auto-applies findings after N minutes unless cancelled. v2 adds a re-verification step before firing.

**Modification**:

```rust
async fn fire(&self) -> Result<()> {
    // 1. Re-load state from disk
    let state = self.state_store.reload().await?;

    // 2. Verify expected artifacts still exist
    let phase = state.phases.iter()
        .find(|p| p.name == self.review_phase)
        .ok_or_else(|| anyhow!("phase {} no longer in state", self.review_phase))?;

    for path in &phase.expected_artifacts {
        if !tokio::fs::metadata(path).await.is_ok() {
            return Err(anyhow!(
                "auto-apply aborted: artifact {} disappeared between review and apply",
                path.display()
            ));
        }
    }

    // 3. Proceed with apply
    self.apply_inner().await
}
```

**Why**: between phase completion and timer fire (3 min default), an external process can delete/move the artifact. Without re-verification, auto-apply would patch a non-existent file or, worse, recreate it from a stale prompt. Re-verification makes the timer self-correcting.

**Failure surface**: when re-verification fails, the timer logs loudly and emits a user-visible notification ("auto-apply aborted: <reason>; please re-run review or apply manually"). It does **not** silently skip.

## §4 Failure modes & error visibility

| Failure | Detected by | User sees |
|---|---|---|
| target_root not in registry | PathResolver | `start_ritual` returns Err: "project '{project}' not in registry; add it via `gid project add`" |
| Cannot create state dir | RitualStateStore::create | `start_ritual` returns Err: "Cannot start ritual: failed to write state file at <path>: <io_error>" |
| Phase produces no artifacts (silent no-op) | PhaseArtifactContract::verify → MissingOnDisk | Ritual halts at phase boundary. Notification: "phase '{phase}' failed: expected artifact <path> not found on disk. Ritual aborted." |
| Phase produces wrong files (path mismatch) | NotReportedByRunner | Same as above. |
| Artifact deleted between review and timer fire | AutoApplyTimer::fire re-verify | Notification: "auto-apply aborted: artifact <path> disappeared between review and apply" |
| State file corrupted on reload | RitualStateStore::load | Timer fire returns Err; ritual must be restarted manually. |

**Logging**: every state file write logs at `info` with `ritual_id`, `phase`, `event`. Every verification failure logs at `error` with `ritual_id`, `phase`, `expected`, `observed`. No silent path.

## §5 Integration test plan

Acceptance criterion #5 from ISS-063: "test with a fake-failing sub-agent that silently no-ops, prove ritual halts."

**Fixture**: `tests/ritual_phantom_state.rs`

```rust
#[tokio::test]
async fn phantom_state_blocked_by_artifact_contract() {
    // 1. Set up a temp dir as fake target_root, register it.
    let target = tempdir().unwrap();
    let registry = test_registry_with(("fake-proj", target.path()));

    // 2. Define a phase whose contract declares one expected artifact.
    let contract = PhaseArtifactContract {
        phase_name: "implement".into(),
        expected_artifacts: vec![target.path().join("src/foo.rs")],
    };

    // 3. Use a NoOpSkillRunner that returns Ok with empty artifacts_created.
    let runner = NoOpSkillRunner::default();

    // 4. Run the phase.
    let result = run_phase(&runner, &contract, &state_store).await;

    // 5. Assert: phase status is Failed, state file reflects it, no timer was armed.
    assert!(matches!(result, Err(_)));
    let state = state_store.reload().await.unwrap();
    assert_eq!(state.phases[0].status, PhaseStatus::Failed);
    assert!(state.phases[0].failure_reason.as_ref().unwrap()
        .contains("expected artifact"));
    assert!(!timer_was_armed(&state).await);
}

#[tokio::test]
async fn happy_path_writes_state_then_verifies() {
    // Symmetric: a runner that DOES write the file should pass.
    // Verifies the contract isn't a false-positive trap.
}

#[tokio::test]
async fn auto_apply_aborts_when_artifact_vanishes() {
    // 1. Run phase happily, arm timer.
    // 2. Delete the artifact file.
    // 3. Trigger timer fire.
    // 4. Assert: fire returns Err, user notification dispatched.
}

#[tokio::test]
async fn cross_workspace_state_file_lands_under_target_root() {
    // work_unit.project = "fake-proj", caller CWD = unrelated dir.
    // Assert: state file at <target.path()>/.gid/runtime/rituals/<id>.json,
    //         NOT at caller's CWD.
}
```

These four tests cover the four core invariants. They use real filesystem (tempdir), real PathResolver (fake registry), real RitualStateStore.

## §6 Guard checks (cross-cutting)

- **GUARD-1** — No code path advances ritual phase without a successful state file write. Enforced by: every transition goes through `RitualStateHandle::update`, which atomic-writes; on Err, the transition is rolled back in memory and the caller halts.
- **GUARD-2** — No timer fires without re-reading state from disk. Enforced by: `AutoApplyTimer::fire` calls `reload()` before any other action.
- **GUARD-3** — No path is constructed inside ritual code except via `PathResolver`. Enforced by: `RitualStateStore` and `PhaseArtifactContract` accept paths only as `PathBuf` arguments derived from `ResolvedPaths`. Reviewer rule, not a static check — but contract-tested via the cross-workspace test in §5.
- **GUARD-4** — User-facing notifications never claim "phase complete" without an `Ok` from `PhaseArtifactContract::verify`. Enforced by: notification dispatcher subscribes to `RitualEvent::PhaseDone`, which is only emitted on the `Ok` branch of the verify match.

## §7 Out of scope (and where it goes)

- **ISS-062 — sub-agent artifact path propagation**: v2 ensures the ritual catches path mismatches at the phase boundary. The deeper fix (sub-agents always receiving correct workspace paths via prompt or env) is ISS-062's territory. The two issues are complementary; ISS-063's fix makes ISS-062's bugs *visible* instead of silent.
- **Ritual recovery / resume**: v2 lays the groundwork (state file is durable) but does not implement `gid ritual resume <id>`. Tracked as a future enhancement.
- **State file schema versioning**: v2 ships v1 schema. Migration is a future concern.
- **Timer re-arm semantics on partial verify**: if some artifacts vanish but others remain, v2 aborts. A more nuanced "partial apply" mode is future work.

## §8 Implementation phases

1. **Phase A — PathResolver + RitualStateStore (foundation)**: pure data plumbing, no behavior change yet. Tests: cross-workspace path resolution, atomic-write state file.
2. **Phase B — wire start_ritual through PathResolver + state file create**: `start_ritual` returns Err when state cannot be written. Tests: phantom-state pre-check (start_ritual on read-only dir → Err, no in-memory ritual leaks).
3. **Phase C — PhaseArtifactContract + verify gate**: wrap each phase with declare → run → verify. Tests: §5 fixtures.
4. **Phase D — AutoApplyTimer re-verify**: modify timer to reload + re-check. Tests: artifact-vanishes-between-review-and-apply.
5. **Phase E — wire user-visible notifications to verified events only**: ensure `PhaseDone` only emits on verify Ok.

Each phase is independently testable and shippable. Phase A and B together already eliminate the most severe phantom-state symptom (ritual running with no disk record). C–E close the remaining gaps.
