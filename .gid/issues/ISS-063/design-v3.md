# Design: ISS-063 — Ritual phantom-state root fix (v3)

> **v3 (2026-04-29)** — supersedes design-v2.md (and v1).
>
> v1 attacked the symptom too narrowly. v2 over-corrected by inventing a parallel architecture that duplicated existing components (`RitualHooks::persist_state`, `WorkUnitResolver`, `RitualState`) — review-r2 caught 4 Critical findings on this. v3 was written **after** reading the existing ritual code and identifies the precise minimal fix.

## §1 Overview

### 1.1 Root cause (precise, code-grounded)

Reading `crates/gid-core/src/ritual/v2_executor.rs::run_ritual` (lines 2185-2300) reveals the exact phantom-state mechanism:

1. **No pre-Start state persist.** `run_ritual` calls `resolve_workspace` → `stamp_metadata` → `drive_event_loop`. The first `persist_state` happens *inside* `drive_event_loop`, attached to the first `SaveState` action emitted by a transition. If the ritual is killed, panics, or hangs *before* the first `SaveState` action runs, **no disk evidence of the ritual ever existed** — but `start_ritual` already returned a handle, the orchestrator already emitted "Started" notifications.

2. **`SkillCompleted` is unverified.** In `state_machine.rs::transition`, the `(Reviewing, SkillCompleted { .. })` arm directly sets `phase = WaitingApproval`, emits `Notify("Review complete ... Auto-applying in 3 minutes")`, and emits `SaveState`. The state machine trusts the event. The event is emitted by `run_skill` (v2_executor.rs:770-852) in two branches:
   - **snapshot branch** (file_policy=Required + ZeroFileChanges gate present, lines 770-840): currently checks "did at least one file change?" but does **not** check "are the changed files the *expected* ones?" A skill that writes `/tmp/garbage.txt` instead of the intended `.gid/issues/ISS-NNN/reviews/design-r1.md` passes the gate and emits SkillCompleted with the wrong artifact set.
   - **claim branch** (file_policy=Optional/None, lines 842-852): runner self-reports `artifacts_created`. No disk verification at all. A no-op runner that returns `Ok(SkillResult { artifacts_created: vec![] })` emits SkillCompleted with empty artifacts; the state machine still advances to WaitingApproval and arms the auto-apply timer.

3. **No cross-workspace path enforcement.** `run_ritual::Step 1` calls `hooks.resolve_workspace(work_unit)` and stores the result in `state.target_root`. This is correct. But there is no guarantee that `expected_artifacts` paths for each phase are *interpreted relative to* `state.target_root`. A skill that hardcodes a relative path can write under the caller's CWD instead. v3 closes this by making the contract carry absolute paths derived at run_skill time from `state.target_root`.

These three gaps compound: a sub-agent silently no-ops (gap 2), the state machine advances (gap 2 → state machine), the user gets a 3-minute auto-apply notification (state machine emits Notify), and if the process dies before the first SaveState (gap 1), even the `Failed` state is never recorded.

### 1.2 What changed since v2

v2 invented a parallel architecture (`RitualStateStore`, `PathResolver`, custom `RitualState`) that duplicated existing components. v3 reuses what exists and adds **only what's truly missing**:

| v2 design | v3 design | Reason |
|---|---|---|
| `RitualStateStore` (new) | Use existing `RitualHooks::persist_state` (hooks.rs:88, NoopHooks:255) | Already does atomic write + rename. v3 only adds *when* it's called (pre-Start). |
| `PathResolver` (new) | Use existing `RitualHooks::resolve_workspace` + `WorkUnitResolver` | Already resolves work_unit → target_root via registry. |
| `RitualState` (new, 6 fields) | Use existing `RitualState` (30+ fields, serde-stable) | v2's redefinition would have broken serde compat. |
| `AutoApplyTimer` (new gid-core component) | Embedder hook + state-recorded expected paths | Timer lives in rustclaw, not gid-core. `RitualAction::ApplyReview` is a no-op in gid-core (v2_executor.rs:399-402). |
| `PhaseArtifactContract` (new) | **Kept.** This is the only genuinely new thing. | No existing mechanism verifies that the disk artifacts match what the phase declared it would produce. |

Net new code in v3: ~1 struct (`PhaseArtifactContract`), 1 frontmatter field (`expected_artifacts`), 1 verify function, 1 hook trait method (default-impl), and 2 integration points (run_ritual pre-Start persist, run_skill post-snapshot/claim verify). v3 does not add a single field to `RitualState`.

### 1.3 Goals

- **G1** — A successful return from `start_ritual` implies a state file exists on disk under `<target_root>/.gid/runtime/rituals/<id>.json`. If pre-Start persist fails, `start_ritual` returns `Err` and no in-memory ritual leaks past the call boundary.
- **G2** — `SkillCompleted` is emitted only when the runner's actual disk-output (snapshot diff or self-claim) matches the skill's declared `expected_artifacts`. Mismatch → `SkillFailed { reason: "expected artifact missing/mismatched" }`.
- **G3** — Skill authors can declare expected output paths in YAML frontmatter (`expected_artifacts: [...]`); paths are interpreted relative to `state.target_root` and verified absolute.
- **G4** — Skills that omit `expected_artifacts` (legacy skills, skills with non-deterministic output) keep current behavior — no contract verify, opt-in only.
- **G5** — A test fixture proves: a `NoOpSkillRunner` that returns `Ok` with empty `artifacts_created` → state machine emits `SkillFailed`, does not advance to `WaitingApproval`, does not emit the auto-apply notification.
- **G6** — Embedders (rustclaw) can re-verify expected artifacts before firing auto-apply. v3 exposes the expected-paths list via state so embedders can re-check `fs::metadata` at timer-fire time.

### 1.4 Non-goals

- **NG1** — Forcing all existing skills to declare `expected_artifacts`. Opt-in. Skills without the field continue to use current logic (ZeroFileChanges gate for Required, claim trust for Optional).
- **NG2** — Replacing or restructuring `RitualHooks`, `RitualState`, `SkillFrontmatter`, or `SkillRunner`. Additive only.
- **NG3** — Building the auto-apply timer inside gid-core. Timer remains in rustclaw embedder; v3 only exposes data the embedder needs.
- **NG4** — Solving ISS-062 (sub-agent path propagation). v3 makes ISS-062's bugs *loud* (contract verify will fail) instead of silent (phantom completion). Closing ISS-062 is complementary work.
- **NG5** — Schema versioning of state file. The existing `RitualState` is serde-stable; v3 adds zero fields to it. No migration needed.

### 1.5 Trade-offs

- **Pre-Start persist adds one extra atomic-write per ritual.** Cost: ~2-5ms on local SSD. Benefit: phantom-state becomes physically impossible — no successful `start_ritual` without a state file. The cost is paid once per ritual lifecycle, not per phase.
- **Opt-in contract vs mandatory contract.** v3 chooses opt-in. Cost: skills not declaring `expected_artifacts` retain the current weak verification. Benefit: zero migration burden for the ~12 existing skills; tightens guarantees only where authors explicitly opt in. Skills that *do* opt in get phantom-state immunity at the boundary they care about.
- **Contract verify in `run_skill` vs in state machine.** v3 chooses `run_skill` (the executor side). Cost: state machine remains "trust the event" (which is correct — state machines should be pure). Benefit: keeps state machine purity (no IO in transitions), keeps verify next to the disk-snapshot logic that already exists.
- **Embedder pulls expected paths from state vs explicit hook callback.** v3 exposes paths via state (already serialized). Cost: embedder must read state to re-verify. Benefit: no new hook trait method needed for the timer path; existing `RitualHooks::persist_state` and `RitualHooks::on_event` already give the embedder everything.

## §2 Architecture (existing → modified)

### 2.1 Existing components (unchanged)

```
work_unit ─→ WorkUnitResolver ─→ ProjectRegistry ─→ target_root
                                                      │
hooks.resolve_workspace(work_unit) ───────────────────┘
                              │
                              ▼
                       state.target_root
                              │
                              ▼
            ┌──────────────────────────────────────┐
            │ RitualState (30+ fields, serde-stable)│
            │  + target_root: PathBuf              │
            │  + phase: Phase                      │
            │  + skill_history: Vec<SkillHistoryEntry>│
            │  + ... (all existing)                │
            └──────────────────────────────────────┘
                              │
                              ▼
            hooks.persist_state(&state)  ← already does atomic write+rename
                              │
                              ▼
              <target_root>/.gid/runtime/rituals/<id>.json
```

### 2.2 Modified flow (v3 additions in **bold**)

```
start_ritual(work_unit)
  │
  ├─ Step 1: hooks.resolve_workspace(work_unit) → state.target_root
  ├─ Step 2: stamp_metadata(&mut state)
  ├─ **Step 2.5 (NEW): hooks.persist_state(&state)**           ← pre-Start gate
  │           │
  │           └─ on Err: return Err("Cannot start ritual: failed to write
  │                                   initial state file: <io_error>")
  │
  └─ Step 3: drive_event_loop(state)
              │
              └─ for each transition:
                   ├─ skill phase: run_skill(skill_name, state)
                   │     │
                   │     ├─ existing: snapshot or claim path runs
                   │     ├─ existing: SkillFilePolicy::Required gate (if applicable)
                   │     │
                   │     ├─ **NEW: if skill.frontmatter.expected_artifacts.is_some():**
                   │     │     **let contract = PhaseArtifactContract::from_frontmatter(**
                   │     │     **    &skill, &state.target_root);**
                   │     │     **let observed = snapshot_diff or claim.artifacts_created;**
                   │     │     **match contract.verify(&observed):**
                   │     │     **  Ok                       → emit SkillCompleted{artifacts}**
                   │     │     **  MissingOnDisk(paths)     → emit SkillFailed{reason}**
                   │     │     **  NotReportedByRunner(p)   → emit SkillFailed{reason}**
                   │     │     **  UndeclaredButReported(p) → log warn, emit SkillCompleted**
                   │     │
                   │     └─ existing: emit SkillCompleted or SkillFailed event
                   │
                   └─ state_machine::transition(state, event)
                         │
                         └─ existing: SaveState action → hooks.persist_state
```

### 2.3 Embedder side (rustclaw timer, also unchanged in gid-core)

```
embedder receives RitualEvent::Notify { message: "Auto-applying in 3 minutes ..." }
  │
  └─ embedder schedules timer
       │
       └─ at fire time:
            ├─ **NEW pattern (recommended): embedder reads state.json,**
            │      **for each path in state.skill_history.last().expected_artifacts:**
            │      **  if !fs::metadata(path).is_ok(): abort apply, notify**
            │
            └─ if all present: embedder emits UserApproval{approved} event
                                 (or runs apply directly via its own action handler)
```

The embedder integration is documented in §3.5; gid-core itself does not gain timer logic.

### 2.4 Component boundaries (who owns what)

- **gid-core / skill_loader.rs**: parses `expected_artifacts` from frontmatter, defines `PhaseArtifactContract` value type. No IO.
- **gid-core / v2_executor.rs**: integrates contract verify in `run_skill`; integrates pre-Start persist in `run_ritual`. Reuses `hooks.persist_state` and existing snapshot/claim logic.
- **gid-core / state_machine.rs**: **unchanged.** State machine remains pure. It receives `SkillCompleted` or `SkillFailed` and trusts them, exactly as today.
- **gid-core / hooks.rs**: optional new default-impl method `verify_expected_artifacts(paths) -> bool` (§3.5). Embedders can override; default reads `fs::metadata`.
- **embedder (rustclaw)**: timer logic, auto-apply orchestration. Re-verifies via the state file's recorded expected paths before firing.

## §3 Components

### 3.1 SkillFrontmatter::expected_artifacts (new field)

**Location:** `crates/gid-core/src/ritual/skill_loader.rs::SkillFrontmatter`

**Change:**

```rust
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SkillFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub file_policy: Option<SkillFilePolicy>,
    pub artifacts: Option<Vec<String>>,        // existing
    // NEW:
    pub expected_artifacts: Option<Vec<String>>,
    // ... other existing fields
}
```

**Semantics:**

- Each entry is a path string. Two forms allowed:
  - **Relative** (preferred): `".gid/issues/{issue_id}/reviews/design-r{round}.md"` — interpreted relative to `state.target_root` after template expansion.
  - **Absolute**: `/tmp/something` — used as-is, no expansion. Discouraged outside tests.
- **Template variables** supported in relative paths (resolved at `PhaseArtifactContract::from_frontmatter`):
  - `{issue_id}` → `state.work_unit.issue_id()` (e.g., "ISS-063")
  - `{feature_name}` → `state.work_unit.feature_name()`
  - `{round}` → `state.review_round + 1` (1-based, matches notification format)
  - `{target}` → `state.review_target.unwrap_or("design")`
- Skills that omit `expected_artifacts` retain current behavior — no contract created, no verify performed. **Opt-in.**

**Backward compatibility:** `#[serde(default)]` on `SkillFrontmatter` (already present per skill_loader.rs:67) means existing skill files without the field deserialize cleanly. Zero migration burden.

**Frontmatter example (review-design skill):**

```yaml
---
name: review-design
file_policy: required
expected_artifacts:
  - ".gid/issues/{issue_id}/reviews/design-r{round}.md"
---
```

### 3.2 PhaseArtifactContract (new value type)

**Location:** new submodule `crates/gid-core/src/ritual/skill_loader.rs::artifact_contract` (kept beside skill_loader since it's a derived view of `SkillFrontmatter`).

**Type:**

```rust
pub struct PhaseArtifactContract {
    pub skill_name: String,
    pub expected_artifacts: Vec<PathBuf>,  // absolute, target_root-anchored
}

#[derive(Debug)]
pub enum VerificationOutcome {
    Ok { observed: Vec<PathBuf> },
    MissingOnDisk { expected: Vec<PathBuf>, missing: Vec<PathBuf> },
    NotReportedByRunner { expected: Vec<PathBuf>, on_disk_but_not_claimed: Vec<PathBuf> },
    UndeclaredButReported { expected: Vec<PathBuf>, surprise: Vec<PathBuf> },
}

impl PhaseArtifactContract {
    pub fn from_frontmatter(
        skill: &SkillDefinition,
        state: &RitualState,
    ) -> Option<Self> {
        let raw = skill.frontmatter.expected_artifacts.as_ref()?;
        let expanded = raw.iter()
            .map(|s| expand_template(s, state))
            .collect::<Result<Vec<_>, _>>()?;
        let absolute = expanded.into_iter()
            .map(|p| if p.is_absolute() { p } else { state.target_root.join(p) })
            .collect();
        Some(PhaseArtifactContract {
            skill_name: skill.name.clone(),
            expected_artifacts: absolute,
        })
    }

    pub async fn verify(&self, observed: &[PathBuf]) -> VerificationOutcome {
        use std::collections::BTreeSet;
        let expected_set: BTreeSet<_> = self.expected_artifacts.iter().collect();
        let observed_set: BTreeSet<_> = observed.iter().collect();

        // Step 1: are all expected paths actually on disk?
        let mut missing = Vec::new();
        for path in &self.expected_artifacts {
            if tokio::fs::metadata(path).await.is_err() {
                missing.push(path.clone());
            }
        }
        if !missing.is_empty() {
            return VerificationOutcome::MissingOnDisk {
                expected: self.expected_artifacts.clone(),
                missing,
            };
        }

        // Step 2: are all expected paths in observed (runner reported them)?
        let not_reported: Vec<_> = expected_set.difference(&observed_set)
            .map(|p| (*p).clone()).collect();
        if !not_reported.is_empty() {
            return VerificationOutcome::NotReportedByRunner {
                expected: self.expected_artifacts.clone(),
                on_disk_but_not_claimed: not_reported,
            };
        }

        // Step 3: any surprise paths?
        let surprise: Vec<_> = observed_set.difference(&expected_set)
            .map(|p| (*p).clone()).collect();
        if !surprise.is_empty() {
            return VerificationOutcome::UndeclaredButReported {
                expected: self.expected_artifacts.clone(),
                surprise,
            };
        }

        VerificationOutcome::Ok { observed: observed.to_vec() }
    }
}
```

**Why three failure modes (not just "missing/ok"):** review-r2 FINDING-11 raised that `NotReportedByRunner` was being treated as a hard failure. v3 keeps it as failure for a precise reason: if the runner produced files on disk that it didn't claim, that's still a contract violation — the runner's claim list is part of the protocol (consumed downstream by ApplyReview to know *which* files to apply). A runner producing files it doesn't tell us about means downstream logic will operate on a stale claim. `UndeclaredButReported` is the lighter inverse (runner over-reports / produces extras) — that's a warning, not a failure, because downstream still has a complete picture.

**Why an enum, not a bool:** failure routing in `run_skill` needs to distinguish causes for the error message — "expected artifact missing on disk: X" vs "runner produced X but didn't list it" point to different bugs (skill no-op vs runner reporting bug). Enum gives precise diagnostics.

### 3.3 run_skill integration: contract verify before emitting SkillCompleted

**Location:** `crates/gid-core/src/ritual/v2_executor.rs::run_skill` (lines 770-852)

**Current flow (existing, unchanged):**
1. `snapshot_before = if file_policy_requires_snapshot { Some(snapshot_dir(&mutation_root)) } else { None }`
2. Call `skill_runner.run(...)` → `SkillResult { artifacts_created, ... }`
3. Compute `observed` artifacts:
   - **snapshot branch** (Required): `observed = diff(snapshot_before, snapshot_after)` (lines 770-840)
   - **claim branch** (Optional/None): `observed = result.artifacts_created` (lines 842-852)
4. Apply `SkillFilePolicy::Required` ZeroFileChanges gate (existing ISS-038 logic)
5. Emit `SkillCompleted { artifacts: observed, ... }`

**v3 modification — add a step between 4 and 5:**

```rust
// After existing file_policy gate, before constructing SkillCompleted:

let event = if let Some(contract) = PhaseArtifactContract::from_frontmatter(&skill, &state) {
    match contract.verify(&observed).await {
        VerificationOutcome::Ok { observed } => {
            RitualEvent::SkillCompleted {
                skill: skill.name.clone(),
                artifacts: observed,
                duration: elapsed,
            }
        }
        VerificationOutcome::MissingOnDisk { expected, missing } => {
            tracing::error!(
                ritual_id = %state.id,
                skill = %skill.name,
                expected = ?expected,
                missing = ?missing,
                "phase artifact contract violated: expected files missing on disk"
            );
            RitualEvent::SkillFailed {
                skill: skill.name.clone(),
                reason: format!(
                    "expected artifact(s) not found on disk after skill ran: {}. \
                     Skill ran but produced no output at the declared paths. \
                     Check that the skill is writing to the correct location \
                     (paths are relative to target_root: {})",
                    missing.iter().map(|p| p.display().to_string())
                        .collect::<Vec<_>>().join(", "),
                    state.target_root.display()
                ),
            }
        }
        VerificationOutcome::NotReportedByRunner { expected: _, on_disk_but_not_claimed } => {
            tracing::error!(
                ritual_id = %state.id,
                skill = %skill.name,
                paths = ?on_disk_but_not_claimed,
                "runner produced files but did not claim them"
            );
            RitualEvent::SkillFailed {
                skill: skill.name.clone(),
                reason: format!(
                    "runner did not report expected artifact(s): {}. \
                     Files exist on disk but were absent from skill result. \
                     This indicates a runner bug — downstream apply would miss these files.",
                    on_disk_but_not_claimed.iter().map(|p| p.display().to_string())
                        .collect::<Vec<_>>().join(", ")
                ),
            }
        }
        VerificationOutcome::UndeclaredButReported { surprise, .. } => {
            tracing::warn!(
                ritual_id = %state.id,
                skill = %skill.name,
                surprise = ?surprise,
                "skill produced artifacts not declared in expected_artifacts"
            );
            RitualEvent::SkillCompleted {
                skill: skill.name.clone(),
                artifacts: observed,  // includes surprise paths
                duration: elapsed,
            }
        }
    }
} else {
    // No contract declared — preserve existing behavior exactly.
    RitualEvent::SkillCompleted {
        skill: skill.name.clone(),
        artifacts: observed,
        duration: elapsed,
    }
};
```

**Interaction with existing `SkillFilePolicy::Required` gate:** the contract check runs *after* the existing ZeroFileChanges gate. If a Required skill produces zero files, ZeroFileChanges already fails it (ISS-038). The contract check runs only if the skill *did* produce files; it then verifies they're the *right* files. The two checks compose without overlap.

**Interaction with `claim` branch:** for skills with `file_policy: optional` (or unset), the runner-claimed `artifacts_created` is treated as `observed`. The contract check verifies these claims against disk. A no-op runner that returns `artifacts_created: vec![]` will fail `MissingOnDisk` (because the expected paths aren't on disk). This is exactly the failure mode ISS-063's acceptance test #5 demands.

**Recording on success:** when `Ok` is returned, the existing `SkillHistoryEntry` (already in `RitualState::skill_history`) gets the verified artifact list. We extend `SkillHistoryEntry` with one optional field:

```rust
pub struct SkillHistoryEntry {
    // ... existing fields
    // NEW (Optional, default None for backward compat):
    pub expected_artifacts: Option<Vec<PathBuf>>,
}
```

This is what the embedder will read at timer-fire time (§3.5).

### 3.4 run_ritual integration: pre-Start state persist gate

**Location:** `crates/gid-core/src/ritual/v2_executor.rs::run_ritual` (lines 2185-2300)

**Current flow:**
1. `state.target_root = hooks.resolve_workspace(work_unit).await?` (Step 1)
2. `stamp_metadata(&mut state)` (Step 2)
3. `drive_event_loop(state, ...)` (Step 3)

**v3 modification — insert Step 2.5:**

```rust
// Step 2.5 (NEW): Persist initial state to disk BEFORE any phase runs.
// This is the "ritual exists" ground truth. If this fails, the ritual
// must not start — return Err to caller.
hooks.persist_state(&state).await.map_err(|io_err| {
    anyhow!(
        "Cannot start ritual {}: failed to write initial state file at \
         {}/.gid/runtime/rituals/{}.json: {}. \
         Check that the target project's .gid/runtime/ directory is writable.",
        state.id,
        state.target_root.display(),
        state.id,
        io_err
    )
})?;

tracing::info!(
    ritual_id = %state.id,
    target_root = %state.target_root.display(),
    "ritual state file persisted, starting event loop"
);

// Step 3 (existing):
drive_event_loop(state, ...).await
```

**Why call `hooks.persist_state` directly (not via SaveState action):** the SaveState action only fires *during* a transition. Pre-Start, no transition has happened yet — there's nothing to drive. Calling the hook directly is the cleanest way; it's the same code path the action would eventually invoke. (The hook's default impl is a no-op `Ok(())`, but `NoopHooks` overrides it with the real atomic-write — see hooks.rs:255.)

**Embedder responsibility:** embedders that override `RitualHooks` must implement `persist_state` correctly (atomic write). The default impl in the trait (`hooks.rs:88`) is `Ok(())` no-op — historically this was acceptable because rituals "always worked anyway"; with the pre-Start gate, an embedder using the default impl will silently lose phantom-state protection. v3 documents this in the trait method's rustdoc:

```rust
/// Persist ritual state to disk. **REQUIRED** for phantom-state protection
/// (ISS-063). The default impl is a no-op for backward compat with embedded
/// tests, but production embedders MUST override this with an atomic write.
async fn persist_state(&self, _state: &RitualState) -> std::io::Result<()> {
    Ok(())  // default no-op — override in production
}
```

**Failure handling:** if `persist_state` returns Err, `run_ritual` returns Err to its caller (`start_ritual`, which propagates it). The orchestrator (rustclaw) sees the Err and reports "Failed to start ritual: <reason>" instead of emitting "Started" notifications. Phantom-state at the start boundary is closed.

### 3.5 Embedder hook: ApplyReview re-verification (default-impl, opt-in)

**Location:** `crates/gid-core/src/ritual/hooks.rs::RitualHooks` trait

**v3 addition — new default-impl method:**

```rust
impl RitualHooks for ... {
    // ... existing methods ...

    /// Re-verify expected artifacts before applying review findings.
    /// Called by embedders' auto-apply timer logic before firing apply.
    /// Default impl checks `fs::metadata` for each path; embedders can override
    /// for richer policies (e.g., require git-clean working tree).
    ///
    /// Returns Ok(()) if all paths exist; Err with a user-facing message otherwise.
    async fn verify_expected_artifacts(&self, paths: &[PathBuf]) -> std::io::Result<()> {
        for path in paths {
            tokio::fs::metadata(path).await.map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!(
                        "auto-apply aborted: expected artifact disappeared: {} ({})",
                        path.display(), e
                    ),
                )
            })?;
        }
        Ok(())
    }
}
```

**Embedder usage (rustclaw timer):**

```rust
// In rustclaw's auto-apply timer fire handler:
let state = read_state_file(&state_path).await?;
if let Some(last_skill) = state.skill_history.last() {
    if let Some(expected) = &last_skill.expected_artifacts {
        // re-verify before firing apply
        if let Err(e) = hooks.verify_expected_artifacts(expected).await {
            // abort apply, notify user
            send_notification(format!("Auto-apply aborted: {}", e)).await;
            return;
        }
    }
}
// proceed with apply
```

The state file already contains `skill_history` (existing field); v3 just stored the `expected_artifacts` there during run_skill (§3.3). The embedder reads them, calls the hook, decides to fire or abort.

**Why default-impl, not required override:** keeps backward compat for the ~3 existing test embedders that mock RitualHooks. The default does the right thing (`fs::metadata` check), so embedders that don't override still get correct behavior.

## §4 Failure modes & error visibility

| Failure | Detected by | Path | User sees |
|---|---|---|---|
| target_root cannot be resolved (project not in registry) | `hooks.resolve_workspace` (existing) | `start_ritual` Step 1 | Existing error: "project '{name}' not in registry" |
| State dir cannot be created or written (permission, disk full) | `hooks.persist_state` in pre-Start gate (NEW) | `start_ritual` Step 2.5 | "Cannot start ritual {id}: failed to write initial state file at {path}: {io_err}. Check that the target project's .gid/runtime/ directory is writable." |
| Skill produces no files at expected path (silent no-op) | `PhaseArtifactContract::verify` → `MissingOnDisk` | `run_skill` post-snapshot | `RitualEvent::SkillFailed { reason: "expected artifact(s) not found on disk after skill ran: {paths}. Skill ran but produced no output at the declared paths..." }`. State machine consumes SkillFailed, transitions to retry/Escalated per existing rules. **No phantom WaitingApproval, no auto-apply notification.** |
| Skill produces files at wrong path (path mismatch from sub-agent CWD bug) | `MissingOnDisk` (expected paths missing) + possibly `UndeclaredButReported` (wrong paths present) | `run_skill` post-snapshot | Same SkillFailed; reason includes target_root for diagnosis. |
| Runner self-claim disagrees with disk reality (claim branch) | `MissingOnDisk` (claim says X, disk doesn't have X) | `run_skill` post-claim | SkillFailed; reason: "expected artifact(s) not found on disk... Check that the skill is writing to the correct location" |
| Runner produces files but doesn't list them | `NotReportedByRunner` | `run_skill` | SkillFailed; reason: "runner did not report expected artifact(s)... downstream apply would miss these files." |
| Skill produces extra unplanned files | `UndeclaredButReported` | `run_skill` | Warning logged; SkillCompleted emitted (does not block). |
| State file write fails mid-event-loop (existing path) | `hooks.persist_state` via `SaveState` action | `drive_event_loop` | Existing behavior: SaveState retry wrapper (NoopHooks default has 3 retries — see hooks.rs comment); after retry exhaustion, emits `RitualEvent::PersistFailed` (existing event). |
| Auto-apply fires but artifact vanished between review and timer | `hooks.verify_expected_artifacts` (NEW, embedder-side) | rustclaw timer fire | Embedder notification: "Auto-apply aborted: expected artifact disappeared: {path}" |
| Skill omits `expected_artifacts` frontmatter (legacy skill) | `from_frontmatter` returns None | `run_skill` | No contract check; existing behavior preserved (ZeroFileChanges gate for Required, claim trust for Optional). Logged at `debug`: "skill {name} has no expected_artifacts contract; using legacy verification". |

**Logging discipline (matches review-r2 FINDING-9 / Phase 8 observability):**

- Every contract verification logs at `info` (Ok), `warn` (UndeclaredButReported), or `error` (MissingOnDisk / NotReportedByRunner).
- All log records include `ritual_id`, `skill_name`, `phase`, `target_root` for traceability.
- The pre-Start persist logs at `info` with `ritual_id` and `target_root`.
- No silent failures: every code path that returns Err also logs at error level.

## §5 Integration test plan

Acceptance criteria from ISS-063 issue.md, addressed by these tests:

### 5.1 Unit tests (skill_loader)

**`crates/gid-core/src/ritual/skill_loader/tests.rs`** (new module)

```rust
#[test]
fn frontmatter_without_expected_artifacts_deserializes() {
    let yaml = "name: foo\n";
    let fm: SkillFrontmatter = serde_yaml::from_str(yaml).unwrap();
    assert!(fm.expected_artifacts.is_none());
}

#[test]
fn frontmatter_with_expected_artifacts_round_trips() {
    let yaml = r#"
        name: review-design
        expected_artifacts:
          - ".gid/issues/{issue_id}/reviews/design-r{round}.md"
    "#;
    let fm: SkillFrontmatter = serde_yaml::from_str(yaml).unwrap();
    assert_eq!(fm.expected_artifacts.unwrap().len(), 1);
}

#[test]
fn template_expansion_resolves_issue_id_and_round() {
    let state = test_state_with(work_unit = Issue("ISS-063"), review_round = 0);
    let raw = ".gid/issues/{issue_id}/reviews/design-r{round}.md";
    let expanded = expand_template(raw, &state).unwrap();
    assert_eq!(expanded, PathBuf::from(".gid/issues/ISS-063/reviews/design-r1.md"));
}

#[test]
fn relative_paths_are_anchored_to_target_root() {
    let state = test_state_with(target_root = "/tmp/proj", ...);
    let skill = test_skill_with_expected(["sub/foo.md"]);
    let contract = PhaseArtifactContract::from_frontmatter(&skill, &state).unwrap();
    assert_eq!(contract.expected_artifacts[0], PathBuf::from("/tmp/proj/sub/foo.md"));
}

#[tokio::test]
async fn verify_ok_when_all_expected_present_and_reported() { /* ... */ }

#[tokio::test]
async fn verify_missing_when_expected_not_on_disk() {
    let dir = tempdir().unwrap();
    let contract = PhaseArtifactContract {
        skill_name: "test".into(),
        expected_artifacts: vec![dir.path().join("missing.md")],
    };
    let outcome = contract.verify(&[]).await;
    assert!(matches!(outcome, VerificationOutcome::MissingOnDisk { .. }));
}

#[tokio::test]
async fn verify_not_reported_when_disk_has_but_runner_silent() { /* ... */ }

#[tokio::test]
async fn verify_undeclared_when_runner_reports_extras() { /* ... */ }
```

### 5.2 Integration tests (v2_executor)

**`crates/gid-core/tests/ritual_phantom_state.rs`** (new file)

These tests use a real filesystem (tempdir), real `NoopHooks`, real `V2Executor`, and a fake `SkillRunner` controlled by the test.

```rust
#[tokio::test]
async fn phantom_state_blocked_when_runner_silent_noop() {
    // SETUP
    let target = tempdir().unwrap();
    let state_dir = target.path().join(".gid/runtime/rituals");
    let skill_yaml = r#"---
name: test-skill
file_policy: optional
expected_artifacts:
  - "output/expected.md"
---
some prompt"#;
    write_skill(&target, "test-skill", skill_yaml);

    let runner = NoOpSkillRunner;  // returns Ok(SkillResult { artifacts_created: vec![], ... })
    let executor = V2Executor::new(NoopHooks::new(state_dir.clone()), Box::new(runner));

    // EXECUTE
    let outcome = executor.run_ritual(test_work_unit(target.path()), "test-skill").await;

    // ASSERT 1: skill phase failed (not completed)
    let state = read_state_file(&state_dir, &outcome.ritual_id).await;
    assert!(state.terminal_status_is_escalated_or_failed());
    assert!(state.skill_history.iter().any(|h| h.outcome == Outcome::Failed));

    // ASSERT 2: no WaitingApproval phase reached
    assert!(!state.phase_history.contains(&Phase::WaitingApproval));

    // ASSERT 3: no auto-apply notification dispatched
    assert!(!notification_log().any(|n| n.contains("Auto-applying")));

    // ASSERT 4: state file exists on disk (pre-Start gate worked)
    assert!(state_dir.join(format!("{}.json", outcome.ritual_id)).exists());
}

#[tokio::test]
async fn happy_path_writes_state_then_verifies_artifact() {
    // Symmetric: a runner that DOES write the expected file → SkillCompleted, advances normally.
    // Confirms contract isn't a false-positive trap.
}

#[tokio::test]
async fn cross_workspace_state_file_lands_under_target_root() {
    let target = tempdir().unwrap();
    let cwd = tempdir().unwrap();  // unrelated dir
    std::env::set_current_dir(&cwd).unwrap();

    let executor = V2Executor::new(
        NoopHooks::new(target.path().join(".gid/runtime/rituals")),
        ...,
    );
    let outcome = executor.run_ritual(test_work_unit(target.path()), "any-skill").await;

    // State file must be under target, NOT under cwd
    assert!(target.path().join(".gid/runtime/rituals").read_dir().unwrap().count() > 0);
    assert!(cwd.path().join(".gid").read_dir().is_err()); // doesn't exist
}

#[tokio::test]
async fn pre_start_persist_failure_aborts_ritual_cleanly() {
    let bad_dir = "/proc/1/no-write-here";  // unwritable
    let executor = V2Executor::new(NoopHooks::new(bad_dir.into()), ...);

    let result = executor.run_ritual(test_work_unit("/tmp"), "any-skill").await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("Cannot start ritual"));
    assert!(err.contains("failed to write initial state file"));
    // No state file leaked to bad_dir, no in-memory ritual handle returned
}

#[tokio::test]
async fn legacy_skill_without_contract_preserves_behavior() {
    // Skill with no expected_artifacts frontmatter → uses existing ZeroFileChanges/claim logic.
    // This proves opt-in semantics: no migration required for existing skills.
}

#[tokio::test]
async fn runner_writes_wrong_path_caught_by_contract() {
    // Runner writes /tmp/garbage.txt instead of expected output/expected.md
    // → MissingOnDisk → SkillFailed
    // This is the cross-workspace path bug (ISS-062) becoming visible instead of silent.
}
```

### 5.3 Embedder-side test (rustclaw timer re-verify)

To be added in the rustclaw repo as a separate task: a test that schedules an auto-apply timer, deletes the expected artifact between review and timer fire, and asserts the apply aborts with the user-visible notification. (Lives in rustclaw because the timer is rustclaw-side.)

### 5.4 Coverage table

| Acceptance criterion (issue.md) | Test |
|---|---|
| AC1: state file created at ritual start before any phase runs | `pre_start_persist_failure_aborts_ritual_cleanly` + `cross_workspace_state_file_lands_under_target_root` |
| AC2: cross-workspace state lands under target_root | `cross_workspace_state_file_lands_under_target_root` |
| AC3: phase artifact verification on disk | `phantom_state_blocked_when_runner_silent_noop` + `runner_writes_wrong_path_caught_by_contract` + 4 unit tests |
| AC4: auto-apply timer self-verifies | `verify_expected_artifacts` unit test in hooks; full integration in rustclaw repo |
| AC5: integration test with fake-failing sub-agent | `phantom_state_blocked_when_runner_silent_noop` |

## §6 Guard checks (cross-cutting invariants)

- **GUARD-1 — start_ritual atomicity.** A successful `start_ritual` return implies an on-disk state file exists. Enforced by: pre-Start persist (§3.4) returning Err on any IO failure; `run_ritual` propagating that Err before returning a handle.
- **GUARD-2 — SkillCompleted truth.** `RitualEvent::SkillCompleted` is only emitted after either (a) no contract was declared (legacy path, current behavior preserved), or (b) `PhaseArtifactContract::verify` returned `Ok` or `UndeclaredButReported`. Enforced by: the match arms in `run_skill` (§3.3); reviewer rule for any future modifications to `run_skill` to keep this invariant.
- **GUARD-3 — Path anchoring.** Every path in `PhaseArtifactContract::expected_artifacts` is absolute and rooted under `state.target_root`. Enforced by: `from_frontmatter` joining relative paths with `target_root`; absolute paths flow through unchanged but are discouraged outside tests (documented in §3.1).
- **GUARD-4 — State machine purity.** `state_machine.rs::transition` performs no IO. v3 does not modify state_machine.rs at all; verification happens in `run_skill` before the event is emitted, preserving the existing pure-transition contract.
- **GUARD-5 — Embedder timer self-correction.** Auto-apply re-verifies expected artifacts before firing. Enforced in gid-core by exposing `verify_expected_artifacts` hook; enforced in rustclaw by the timer fire handler calling the hook (test in §5.3).
- **GUARD-6 — Backward compatibility.** Skills without `expected_artifacts` frontmatter run unchanged. Embedders without overriding `verify_expected_artifacts` get the default `fs::metadata` check. Embedders with no-op `persist_state` (default trait impl) lose phantom-state protection but otherwise function — documented in trait rustdoc (§3.4).

## §7 Out of scope

- **ISS-062 — sub-agent path propagation:** v3 makes ISS-062's symptoms loud (contract verify catches path mismatches) but does not fix the upstream cause (sub-agents receiving wrong workspace context). Tracked separately.
- **Mandatory contract migration:** v3 keeps `expected_artifacts` opt-in. A future task can migrate the ~12 existing skills that have stable output paths to declare contracts. Not blocking for ISS-063 closure.
- **Schema versioning of state file:** `RitualState` is unchanged in shape (we add only `Option<Vec<PathBuf>>` to `SkillHistoryEntry`, an additive `#[serde(default)]`-compatible change). No migration logic needed. Future schema changes will need a separate versioning scheme.
- **Ritual recovery / resume from disk state:** v3 makes the state file durable enough that `gid ritual resume <id>` becomes feasible, but does not implement it. Future work.
- **Richer auto-apply policies (git-clean, sign-off):** the embedder hook is intentionally minimal (path existence). Embedders can override for stricter checks.
- **State machine refactor:** `state_machine.rs` is 3929 lines and has known complexity (review-r1 noted retry/Escalated logic). v3 does not touch it. Refactor is its own ISS.

## §8 Implementation phases

Each phase is independently testable, mergeable, and reversible.

**Phase A — SkillFrontmatter::expected_artifacts (foundation)**
- Add field to `SkillFrontmatter` (skill_loader.rs).
- Add `PhaseArtifactContract` struct + `VerificationOutcome` enum + `from_frontmatter` + `verify`.
- Add template expansion helper (`{issue_id}`, `{round}`, etc.).
- Tests: §5.1 unit tests.
- Net change: ~150 lines added in skill_loader.rs + tests file.

**Phase B — run_skill integration (the core fix)**
- Modify `run_skill` (v2_executor.rs:770-852) to call contract verify after existing snapshot/claim logic.
- Branch SkillCompleted → SkillFailed based on outcome.
- Extend `SkillHistoryEntry` with `expected_artifacts: Option<Vec<PathBuf>>`.
- Tests: §5.2 happy_path + phantom_state_blocked_when_runner_silent_noop + runner_writes_wrong_path + legacy_skill.
- Net change: ~80 lines in v2_executor.rs + tests.

**Phase C — pre-Start state persist gate**
- Insert Step 2.5 in `run_ritual` calling `hooks.persist_state` directly.
- Tests: §5.2 cross_workspace + pre_start_persist_failure.
- Net change: ~15 lines in v2_executor.rs + tests.

**Phase D — RitualHooks::verify_expected_artifacts default-impl**
- Add trait method to `RitualHooks` with `fs::metadata` default impl.
- Document phantom-state contract in rustdoc.
- Tests: trivial unit test on default impl.
- Net change: ~15 lines in hooks.rs.

**Phase E — Skill author migration (incremental, opt-in)**
- Add `expected_artifacts` to the 3 highest-value skills first: `review-design`, `review-requirements`, `review-tasks` (all produce stable review file paths).
- Each skill gets ~3 lines added to its frontmatter.
- Validate by running a real ritual end-to-end; phantom-state should be impossible at the review boundary.

**Phase F — rustclaw embedder timer integration (cross-repo)**
- Tracked as a separate ritual in rustclaw repo. v3's gid-core changes ship without it; embedder upgrade is independent.
- Once shipped, the auto-apply re-verify path closes.

Phases A–C together close the most severe phantom-state symptom (ritual advancing past silent no-op). D enables F. E is hygiene.

**Total scope estimate:** ~260 lines added across gid-core (excluding tests), 0 lines removed, 0 existing components restructured. Compare to v2's claim of replacing ~4 components — v3 is 1 new struct + 2 integration points + 1 frontmatter field.
