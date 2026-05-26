# ISS-063 Design: Disk-Truth Verification for Ritual Phase Outputs

> Defensive layer that catches the broader class of "phase reports
> success without producing disk artifacts". ISS-062 fixed one specific
> cause (self-review prompt missing paths); this issue ensures that
> *whatever* the cause, ritual cannot lie to the user.

**Status:** draft (2026-04-29)
**Author:** rustclaw (main agent)
**Issue:** [.gid/issues/ISS-063/issue.md](./issue.md)
**Reviewer artifacts:** to be written by review-design skill into
`.gid/issues/ISS-063/reviews/design-r1.md`

---

## §1 Goals & Non-Goals

### §1.1 Goals

G1. **Disk-truth gate after every artifact-producing action.** When
    `RunSkill`, `RunHarness`, or any future action emits a "completed"
    event with a non-empty `artifacts: Vec<String>`, the executor MUST
    `stat` every path before forwarding the event downstream. If any
    declared artifact is missing from disk, the event is converted to
    `SkillFailed { reason: ArtifactsMissingOnDisk }` (or the
    action-specific failure variant) and the ritual aborts the phase.

G2. **No silent state-file failures.** `save_state` errors are already
    surfaced as `Notify` events (ISS-050 fix); this design extends that
    contract: every successful phase completion event MUST have an
    accompanying `state_persisted=true` invariant. If `persist_state`
    failed and was not subsequently retried-and-succeeded, the executor
    emits `RitualEvent::StatePersistFailed` and the phase does not
    advance.

G3. **Skill stub auditability.** The `SkillRunner` trait already exists;
    we do not delete stubs. But any stub that returns an `artifacts_created`
    list whose paths do not exist on disk MUST be caught by G1.
    Concretely: G1 is the only line of defence — we do not need a
    separate "is-this-runner-a-stub" check, because the disk verification
    treats stubs and real runners identically.

G4. **Self-test coverage.** Add unit tests proving:
    - SkillCompleted with phantom artifact path → SkillFailed.
    - SkillCompleted with all real paths → passthrough unchanged.
    - HarnessCompleted with mixed real/phantom outputs → HarnessFailed.
    - persist_state failure during a phase boundary → StatePersistFailed,
      phase does not advance.

### §1.2 Non-Goals

NG1. **Not changing state file path.** Current implementation writes to
     `<project>/.gid/ritual-state.json` (single file per project). The
     ISS-063 issue text references `.gid/runtime/rituals/r-<id>.json`,
     but that path belongs to the legacy `state_machine.rs` daemon path,
     not the current `V2Executor`. We keep the current path; multi-instance
     state files are a separate redesign (out of scope).

NG2. **Not adding new SkillRunner implementations.** Test stubs that
     intentionally return fake paths to drive failure tests are still
     allowed — they're how we verify G1.

NG3. **Not adding artifact provenance / hashing.** We only verify
     existence + that the path is a regular file (not a dir). Content
     verification is out of scope.

NG4. **Not redesigning Notify dispatch.** ISS-050 already handles the
     "save_state failure → notify user" path; we build on top of it,
     not replace it.

NG5. **Not policing `file_policy=optional` skills that legitimately
     produce zero artifacts.** A skill that returns
     `artifacts_created=vec![]` is fine — there's nothing to verify.
     This design only catches lying about paths, not legitimately
     no-op skills.

---

## §2 Architecture Overview

```
┌────────────────────────────────────────────────────────────┐
│  V2Executor::execute_inner                                 │
│                                                            │
│   RunSkill → run_skill ──────┐                             │
│   RunHarness → run_harness ──┼──► event with artifacts     │
│   RunShell → run_shell ──────┘                             │
│                              │                             │
│                              ▼                             │
│                  ┌────────────────────────┐                │
│                  │ verify_artifacts_or_   │  ← NEW (§3.1)  │
│                  │ fail (G1)              │                │
│                  └────────────┬───────────┘                │
│                               │                            │
│                               ▼                            │
│                  ┌────────────────────────┐                │
│                  │ maybe_run_self_review  │                │
│                  └────────────┬───────────┘                │
│                               │                            │
│                               ▼                            │
│                       (event returned to caller)           │
└────────────────────────────────────────────────────────────┘

Persistence path (orthogonal):

   state-machine transition ──► persist_state hook ──► save_state
                                       │
                              ┌────────┴────────┐
                          success              failure
                              │                  │
                              ▼                  ▼
                       StatePersisted      StatePersistFailed   ← NEW (§3.2)
                                                  │
                                                  ▼
                                            phase aborts
```

The two changes are **independent surfaces**: §3.1 wraps the action
event-producing layer; §3.2 lives in the state-machine persistence
boundary. Either can be merged before the other.

---

## §3 Components

### §3.1 `verify_artifacts_or_fail` — disk-truth gate

#### Purpose
Convert event with declared artifacts into either the same event (all
paths exist) or a typed failure (any path missing/non-file).

#### Signature

```rust
/// Verify every artifact path in `event` exists on disk as a regular
/// file under `project_root`. If all paths resolve, returns the event
/// unchanged. If any path is missing, returns a typed failure event
/// with the offending paths enumerated.
///
/// Pure-ish: only side effect is `tokio::fs::metadata` per artifact.
/// Path resolution: artifacts may be absolute or relative to
/// `project_root`. Relative paths are joined to `project_root` before
/// stat. Symlinks are followed (we want the target to exist).
fn verify_artifacts_or_fail(
    event: RitualEvent,
    project_root: &Path,
) -> RitualEvent;
```

This is a **free function**, not a method, so it's trivial to unit-test
without a full `V2Executor`.

#### Behaviour matrix

| Input event                                | All paths exist? | Output                                     |
|--------------------------------------------|------------------|--------------------------------------------|
| `SkillCompleted { artifacts: [] }`         | n/a              | passthrough (no paths to verify)           |
| `SkillCompleted { artifacts: [p1, p2] }`   | yes              | passthrough                                |
| `SkillCompleted { artifacts: [p1, p2] }`   | p2 missing       | `SkillFailed { reason: ArtifactsMissingOnDisk, error: "phase X declared 2 artifacts but 1 missing on disk: [p2]" }` |
| `SkillCompleted { artifacts: [p1] }`       | p1 is a dir      | `SkillFailed { reason: ArtifactsMissingOnDisk, error: "...path is a directory: [p1]" }` |
| `HarnessCompleted { ... artifacts ... }`   | mixed            | `HarnessFailed { reason: ArtifactsMissingOnDisk, ... }` |
| `ShellCompleted { ... }`                   | n/a              | passthrough (shell events do not carry an artifacts list in current schema) |
| `SkillFailed { ... }`                      | n/a              | passthrough (already a failure)            |
| `SelfReviewCompleted { ... }`              | n/a              | passthrough (verifies the underlying SkillCompleted, not the review verdict) |
| Any other variant                          | n/a              | passthrough                                |

#### Failure reason enum

`SkillFailureReason` already exists (with `ZeroFileChanges`,
`UnexpectedFileChanges`). Add:

```rust
pub enum SkillFailureReason {
    ZeroFileChanges,           // existing
    UnexpectedFileChanges,     // existing
    ArtifactsMissingOnDisk,    // NEW — at least one declared artifact path missing or non-file
}
```

For `HarnessFailed`, we mirror the same variant in
`HarnessFailureReason` if it exists; otherwise extend the
`HarnessFailed.error` string and add a typed reason field. (Schema TBD
during implementation — see §6 Open Questions.)

#### Integration point

In `run_skill`, after every `SkillCompleted` construction (lines 825 and
834 of `v2_executor.rs`), wrap the result:

```rust
let completed = RitualEvent::SkillCompleted { phase: ..., artifacts };
let completed = verify_artifacts_or_fail(completed, &self.config.project_root);
let event = self.maybe_run_self_review(name, state, completed).await;
```

In `run_harness`, mirror after `HarnessCompleted` construction.

`maybe_run_self_review` already pattern-matches on
`RitualEvent::SkillCompleted` and forwards `SkillFailed` unchanged
(see line 880-905 area), so a converted failure event flows through
cleanly without additional plumbing.

### §3.2 `StatePersistFailed` event + state-machine wiring

#### Purpose
Make `save_state` failures hard-stop the ritual instead of degrading to
"warn-and-continue". ISS-050 already added user notification when
`persist_state` fails inside the dispatcher's `Notify` arm; this design
extends the same protection to **every** persistence point that
currently silently ignores errors.

#### Audit of current persistence call sites

Run before implementation:
```bash
grep -n "persist_state\|save_state\|hooks\.persist" crates/gid-core/src/ritual/*.rs
```

Expected sites (from current grep):
- `v2_executor.rs:246` — `LegacyNotifyBridgeHooks::persist_state` (forwards to inner)
- `v2_executor.rs:1244` — `pub(crate) async fn persist_state` (the dispatcher path; ISS-050 handled this one)
- `v2_executor.rs:1305` — `fn save_state` (raw fs write)

For each call site, classify:
- **Already handled (ISS-050):** dispatcher emits `Notify` on failure.
  Stays as-is — design §3.2 does not regress that behaviour.
- **Silent (need fixing):** any direct `let _ = save_state(...)` or
  `if let Err(_) = save_state(...) { /* nothing */ }` must be replaced
  with the new failure path.

#### New event

```rust
pub enum RitualEvent {
    // ... existing variants ...

    /// Emitted when state-file persistence fails AND retry budget is
    /// exhausted. Phase does not advance; ritual transitions to a
    /// terminal `Failed` state with this event as the cause.
    StatePersistFailed {
        path: PathBuf,
        error: String,
        attempts: u32,
    },
}
```

#### State-machine routing

In `state_machine.rs`, every transition that currently produces
`StatePersisted` MUST also handle `StatePersistFailed` and route to
the existing `Failed` terminal phase. We do not invent a new terminal
phase — `Failed` is sufficient because the event itself carries the
diagnostic.

#### Retry policy

Reuse the existing exponential-backoff logic
(`persist_state_backoff_is_bounded` test at line 4006 confirms one
exists). After exhausting retries, emit `StatePersistFailed` and stop.
Do not invent a new retry layer.

### §3.3 Tests (G4)

Five new unit tests in `v2_executor.rs::tests`:

T1. `verify_artifacts_passthrough_on_all_present` — write 2 real files,
    SkillCompleted with their paths → event unchanged.

T2. `verify_artifacts_fails_when_path_missing` — write 1 real file,
    SkillCompleted with [real, fake] → SkillFailed with reason
    ArtifactsMissingOnDisk, error mentions the fake path.

T3. `verify_artifacts_fails_when_path_is_directory` — write a dir,
    SkillCompleted with [dir_path] → SkillFailed.

T4. `verify_artifacts_passes_failure_events_unchanged` — SkillFailed in →
    SkillFailed out (no double-wrap).

T5. `verify_artifacts_handles_relative_and_absolute` — mix of relative
    (joined to project_root) and absolute paths → both classes verified
    correctly.

Plus one integration-style test in the existing `run_skill` test cluster:

T6. `run_skill_with_phantom_artifact_emits_skill_failed` — wire a
    SkillRunner stub that returns `artifacts_created=vec!["nonexistent.md"]`,
    invoke `run_skill`, assert the resulting event is SkillFailed with
    reason ArtifactsMissingOnDisk.

For §3.2:

T7. `state_persist_failed_aborts_phase` — wire a hook whose
    `persist_state` always returns `Err`, drive a phase to its
    persistence boundary, assert the next state-machine event is
    `StatePersistFailed` and the phase does not advance to its successor.

---

## §4 Data Flow

### §4.1 Happy path (skill writes real files)

1. `run_skill` invokes `SkillRunner::run` → returns
   `SkillResult { artifacts_created: [a.md], ... }`.
2. `file_snapshot::diff` confirms a.md is in the actual on-disk diff.
3. `SkillCompleted { artifacts: [a.md] }` constructed.
4. `verify_artifacts_or_fail` stats `<project_root>/a.md` → exists, is
   file → event passthrough.
5. `maybe_run_self_review` wraps if eligible; sub-agent receives the
   prompt with `## Artifacts to review: a.md`.
6. Event flows to state machine → phase advances.

### §4.2 Lying skill (stub or buggy runner)

1. `run_skill` invokes `SkillRunner::run` → returns
   `SkillResult { artifacts_created: [phantom.md], ... }` but no file
   was written.
2. file_policy is `optional` (or `none`), so the ISS-038 zero-changes
   gate does not fire.
3. `SkillCompleted { artifacts: [phantom.md] }` constructed.
4. `verify_artifacts_or_fail` stats `<project_root>/phantom.md` → ENOENT.
5. Event converted to `SkillFailed { reason: ArtifactsMissingOnDisk,
   error: "..." }`.
6. State machine routes to `Failed` terminal; user is notified with the
   diagnostic.

### §4.3 State persist failure

1. State-machine transition produces a new `RitualState`.
2. Executor calls `hooks.persist_state(&state)`.
3. Hook's underlying `save_state` returns `Err` (e.g. ENOSPC).
4. ISS-050 retry loop exhausts budget.
5. Executor emits `StatePersistFailed { path, error, attempts }`.
6. State machine routes to `Failed` terminal; user is notified.

---

## §5 Error Handling

| Failure source                      | Detection                          | Recovery                                     |
|-------------------------------------|------------------------------------|----------------------------------------------|
| Skill declares phantom path         | `verify_artifacts_or_fail`         | SkillFailed → Failed terminal phase          |
| Skill declares dir as artifact      | `verify_artifacts_or_fail`         | SkillFailed → Failed terminal phase          |
| Harness reports phantom output      | `verify_artifacts_or_fail`         | HarnessFailed → Failed terminal phase        |
| State persist fails (transient)     | retry loop                         | retry, then proceed if eventually succeeds   |
| State persist fails (exhausted)     | `StatePersistFailed`               | Failed terminal phase                        |
| Symlink target missing              | `metadata` follows links → ENOENT  | SkillFailed (treated as missing)             |
| Permission denied on stat           | `metadata` returns Err             | SkillFailed (path is "missing" from our POV) |

---

## §6 Open Questions / Implementation TBD

OQ1. **HarnessFailureReason.** Does a typed reason enum already exist
     for `HarnessFailed`? If yes, add `ArtifactsMissingOnDisk`. If no,
     embed in `error` string and file a follow-up to add typed reasons.
     **Action:** grep during implementation; default = string-only.

OQ2. **Path normalization.** When skills emit absolute paths to a temp
     directory (e.g. test fixtures), should we still join to
     `project_root`? **Decision:** absolute paths are stat'd as-is;
     only relative paths are joined. This matches the existing
     `artifact_strings` convention in `v2_executor.rs:1769`.

OQ3. **Performance.** For a phase with N artifacts, this adds N stat
     calls. Even at N=100 this is sub-millisecond on local FS. No
     caching needed.

---

## §7 Migration & Rollout

Single PR, no migration:

1. Add `verify_artifacts_or_fail` + `ArtifactsMissingOnDisk` reason.
2. Wire into `run_skill` and `run_harness`.
3. Add `StatePersistFailed` variant + state-machine routing.
4. Add 7 tests (T1-T7).
5. `cargo test -p gid-core --lib --features ritual,sqlite` → must
   stay green at 1276+ pass / 0 fail. New tests bring total to 1283.
6. Commit, close ISS-063.

No external API breakage: `verify_artifacts_or_fail` is `pub(crate)`,
`ArtifactsMissingOnDisk` is an additive enum variant. `StatePersistFailed`
is an additive enum variant on `RitualEvent` — embedders matching
exhaustively will get a compile error, but `RitualEvent` is already
non-exhaustive (TODO: verify) or all known embedders use catch-all
arms. **Action:** verify during implementation.

---

## §8 Verification Plan

After implementation:

1. **Unit tests pass:** all 7 new tests (T1-T7) green.
2. **No regression:** `cargo test -p gid-core --lib --features ritual,sqlite`
   stays at 1276+ pass / 0 fail.
3. **Manual repro of ISS-063 evidence section:** spin up a test ritual
   with a SkillRunner stub that returns phantom paths, observe
   SkillFailed instead of phantom-state.
4. **rustclaw integration:** the rustclaw-side ritual integration tests
   (`/Users/potato/rustclaw/src/ritual_integration_tests.rs`) must still
   pass. **Action:** run them after the gid-core change is merged into
   rustclaw's gid-core dependency.

---

## §9 Trade-offs Considered

**Alternative A: stat in skill runner instead of executor.**
Rejected — would require every SkillRunner impl to do its own
verification, duplicating logic. Centralizing in the executor means
stubs and real runners get the same protection automatically.

**Alternative B: hash-based content verification.**
Rejected as overkill — existence + file-type check catches the
phantom-state class. Hashing adds complexity without meaningfully
improving the failure-mode coverage for *this* bug class.

**Alternative C: change state file path to per-ritual directory.**
Rejected (NG1) — orthogonal to the lying-about-artifacts problem.
Tracked as a separate redesign if/when concurrent rituals become
a thing.

**Alternative D: make `persist_state` failures non-fatal by default.**
Rejected — silent state loss is exactly the failure mode this issue
exists to prevent. Loud failure is the point.
