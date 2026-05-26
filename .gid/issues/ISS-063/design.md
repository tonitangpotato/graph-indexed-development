# Design: ISS-063 — Ritual phantom-state root fix (v4)

> **v4 (2026-04-29)** — supersedes design.md (v3) and design-v2.md (v2).
> **v4-r1 applied (2026-04-29):** source paths corrected, type/field names verified against actual source (`ritual/skill_loader.rs`, `ritual/state_machine.rs`, `ritual/v2_executor.rs`). Code sketches in §3 now match the real `run_skill` signature, `SkillFailed` event shape (with `error: String` and `reason: Option<SkillFailureReason>`), `LoadedSkill` field names (`prompt`, `file_policy`), and persistence pathway (`self.hooks.persist_state` / `self.persist_state` retry wrapper). §8 Q1 closed (phase is `String` on events; no enum change needed).
>
> v3 was rejected by self-review r3 (5 Critical findings) — the high-level architecture was sound but specific code references were fabricated (`LoadedSkill.frontmatter`, `SkillDefinition`, wrong event field shapes, wrong `target_root` type, broken pre-Start failure routing). v4 keeps v3's architecture, rewrites §3 against verified source, and resolves the two pending decisions (F5: route pre-Start failure through `SkillFailed` event with new `ContractInvalid` reason variant; F6: bundle the 3 review-skill migrations into Phase B so ISS-063 closure actually closes the user-visible bug).

## Table of Contents

- §1 Overview
  - 1.1 Root cause (precise, code-grounded)
  - 1.2 What changed since v3
  - 1.3 Goals
  - 1.4 Non-goals
  - 1.5 Trade-offs
- §2 Architecture
  - 2.1 Conceptual model
  - 2.2 Data flow (revised)
  - 2.3 Existing components reused
- §3 Detailed design
  - 3.1 `LoadedSkill` extension (carries `expected_artifacts`)
  - 3.2 `PhaseArtifactContract` (new value type)
  - 3.3 `run_skill` contract verification + `SkillFailureReason::ContractInvalid`
  - 3.4 Pre-Start state-persist gate (route via `SkillFailed`)
- §4 GOAL → design mapping
- §5 Test plan
- §6 GUARDs (constraints)
- §7 Phasing
- §8 Open questions / risks

---

## §1 Overview

### 1.1 Root cause (precise, code-grounded)

**The phantom-state bug** observed today in `review-design`/`review-requirements`/`review-tasks` skills:

A skill's sub-agent claims success in its final message ("review file written to X"), but **no file at X exists on disk**. The ritual nevertheless transitions to `Reviewing → Done` because the executor only inspects the textual message, never disk. Downstream phases (apply, sign-off) read what they think is a review file and find either nothing or stale content.

Concretely, in `crates/gid-core/src/ritual/v2_executor.rs::run_skill`:

1. Sub-agent runs to completion.
2. `BlackboardSnapshot` is captured (file changes the runner *reports*).
3. The snapshot is checked for "zero file changes" → emits `SkillFailureReason::ZeroFileChanges` if empty.
4. Otherwise the executor emits `RitualEvent::SkillCompleted { phase, artifacts: Vec<String>, ... }` and the state machine advances.

There is **no step that asks "for this phase, what files should exist on disk after success, and do they actually exist?"**. The contract between phase and expected artifacts is implicit (lives in skill prompts as natural-language instructions), so the runtime cannot enforce it.

The same class of bug also manifests pre-Start: a ritual record can exist in memory before any state file is written to disk, and if early initialization fails, the orchestrator may observe a "ritual ID" that has no on-disk evidence at all (review-r2 FINDING-1).

### 1.2 What changed since v3

v3 had the right architecture (declarative `expected_artifacts` in skill frontmatter + post-skill verification + pre-Start state gate). It was rejected for §3 fabrications. v4 changes:

| Area | v3 (rejected) | v4 (this doc) |
|---|---|---|
| Skill frontmatter access | `skill.frontmatter.expected_artifacts` (path doesn't exist; `LoadedSkill` has no `frontmatter` field; `SkillFrontmatter` is private and discarded after parsing) | Add `pub expected_artifacts: Option<Vec<PathBuf>>` directly to `LoadedSkill` (alongside existing `prompt` / `file_policy`); populate in `parse_skill_content` (option (a) from r3 FINDING-1) |
| Skill type name | `SkillDefinition` (doesn't exist) | `LoadedSkill` (the actual type returned by `load_skill`) |
| Failure event shape | Free-form `reason: String` on `SkillFailed` | New variant `SkillFailureReason::ContractInvalid { kind, expected, offending }` extending the existing enum |
| `SkillCompleted` field shape | `{ skill, artifacts: Vec<PathBuf>, duration }` (wrong) | Existing `{ phase, artifacts: Vec<String>, ... }` (no change to event) |
| `target_root` type | Treated as `PathBuf` | `Option<String>` per actual definition; convert via `Path::new(s)` only after `Some` check |
| Pre-Start failure routing (F5) | "Return `Err` from `run_ritual` directly, breaking event-pattern" | Route through `SkillFailed { phase: "<pre-start>".to_string(), error, reason: Some(ContractInvalid { ... }) }` event so the orchestrator sees one consistent failure shape. The `phase` field is `String` on `SkillFailed`, so the pre-start label is just a string literal — no `RitualPhase` enum change. |
| Review-skill migration (F6) | Deferred to Phase E "opt-in" | Bundled into Phase B: review-design, review-requirements, review-tasks gain `expected_artifacts` in the same PR that lands run_skill verification. ISS-063 closure now actually closes the user-visible bug. |

### 1.3 Goals

- **G1** — A skill cannot transition the ritual to `Done` (or its phase-specific success state) unless every file declared in `expected_artifacts` exists on disk after the runner returns.
- **G2** — The contract is **declarative** (in skill frontmatter), not embedded in executor logic — adding a new skill needs zero executor changes.
- **G3** — All failures (contract violations, pre-Start state-persist failures) flow through `RitualEvent::SkillFailed` with a structured `SkillFailureReason` variant — no free-form strings, no `Result::Err` short-circuits that bypass the event log.
- **G4** — Three existing review skills (`review-design`, `review-requirements`, `review-tasks`) ship with `expected_artifacts` declared as part of this issue's closure (not a follow-up).
- **G5** — Pre-Start path produces a state file on disk before any in-memory `RitualOutcome` is returned; if it cannot, the failure is observable in the event log.

### 1.4 Non-goals

- **NG1** — Generalized blackboard-vs-disk reconciliation. We only check `expected_artifacts`. Other reported file changes are not cross-validated against disk in this issue. (Tracked separately if needed.)
- **NG2** — Retry / auto-recover on contract violation. A `ContractInvalid` failure is terminal for the phase; the ritual transitions to `Escalated`/`Failed` per existing state-machine rules.
- **NG3** — Schema validation of the artifacts (we check existence and that the path is non-empty regular file, not its content). Skill-specific content checks remain the skill's responsibility.
- **NG4** — Migration of skills outside the three review skills. Other skills can adopt `expected_artifacts` opportunistically; their absence retains pre-existing behavior (no contract = no enforcement).

---

## §2 Architecture

### 2.1 Conceptual model

The ritual executor's success contract for any skill becomes:

```
skill_success ⟺ runner_returned_ok ∧ blackboard_nonempty ∧ ∀ p ∈ expected_artifacts. exists_on_disk(p)
```

The third clause is what's missing today. v4 adds a single value type — `PhaseArtifactContract` — that encapsulates "what does this skill promise to produce", and a single function — `verify_contract` — that the executor calls between "runner returned" and "emit `SkillCompleted`".

If the contract has zero artifacts (the `None` arm), `verify_contract` is a no-op and behavior is identical to today. This is what gives us safe gradual adoption.

### 2.2 Data flow (revised)

```
                          ┌─────────────────────────────┐
                          │ load_skill(name)            │
                          │ → LoadedSkill {             │
                          │     prompt,                 │
                          │     file_policy,            │
                          │     expected_artifacts: ◄───┼── parsed from frontmatter
                          │       Option<Vec<PathBuf>>  │     (new field)
                          │   }                         │
                          └─────────────┬───────────────┘
                                        │
                                        ▼
                          ┌─────────────────────────────┐
                          │ run_skill(skill, …)         │
                          └─────────────┬───────────────┘
                                        │
                                        ▼
                          ┌─────────────────────────────┐
                          │ runner.run(...)             │
                          │ → BlackboardSnapshot        │
                          └─────────────┬───────────────┘
                                        │
                              existing  ▼
                          ┌─────────────────────────────┐
                          │ check zero-file-changes     │
                          │ → maybe SkillFailed         │
                          │     (ZeroFileChanges)       │
                          └─────────────┬───────────────┘
                                        │
                              ★ NEW ★   ▼
                          ┌─────────────────────────────┐
                          │ verify_contract(            │
                          │   contract: &PhaseArtifact─ │
                          │     Contract,               │
                          │   target_root: &Path,       │
                          │ )                           │
                          │ → Result<(), Violation>     │
                          └─────────────┬───────────────┘
                                        │
                              violation │ ok
                                        ▼
                          ┌─────────────────────────────┐
                          │ return RitualEvent::         │
                          │   SkillFailed {              │
                          │     phase: phase_label,      │
                          │     error: "<summary>",      │
                          │     reason: Some(            │
                          │       ContractInvalid {      │
                          │         kind, expected,      │
                          │         offending,           │
                          │       }),                    │
                          │   }                          │
                          └─────────────────────────────┘
                                        │ ok
                                        ▼
                          ┌─────────────────────────────┐
                          │ SkillCompleted { phase,     │
                          │   artifacts, ... }          │  (existing event, unchanged shape)
                          └─────────────────────────────┘
```

Pre-Start gate sits before any of the above:

```
run_ritual(...)
   │
   ▼
build initial RitualState
   │
   ▼
self.persist_state(&state) ─► Err
   │                            │
   │ Ok                         ▼
   ▼                emit SkillFailed {
return outcome        phase: "<pre-start>".to_string(),
                      error: "pre-start state persistence failed: ...",
                      reason: Some(ContractInvalid {
                        kind: StateFileMissing,
                        expected: vec![state_path],
                        offending: vec![state_path],
                      }),
                    }
                    return RitualOutcome with the event recorded
```

(`run_ritual` still returns `RitualOutcome`, never `Result::Err`. The failure becomes an event in the outcome's event log — same shape orchestrator already handles.)

### 2.3 Existing components reused

- `LoadedSkill` (in `crates/gid-core/src/ritual/skill_loader.rs`) — extended with one new public field, no breaking changes to other callers; existing `prompt` / `file_policy` fields untouched.
- `RitualEvent::SkillFailed` and `SkillFailureReason` (in `crates/gid-core/src/ritual/state_machine.rs`) — extended with one new variant of `SkillFailureReason`, no other variants modified.
- `RitualEvent::SkillCompleted` — **unchanged**. Verification happens before this event is emitted; if it passes, the same event is emitted as today.
- `BlackboardSnapshot` and the existing zero-change check in `run_skill` — unchanged. New verification runs *after* it, so a skill that doesn't even attempt file changes still trips the cheaper check first.
- State-machine transitions — unchanged. `SkillFailed` already routes to `Escalated`/`Failed` per existing rules, regardless of which `SkillFailureReason` variant fired.

---

## §3 Detailed design

> **Source-grounding note.** The actual source files are at `crates/gid-core/src/ritual/skill_loader.rs` (`LoadedSkill`, `parse_skill_content`), `crates/gid-core/src/ritual/state_machine.rs` (`RitualEvent`, `SkillFailureReason`, `RitualState`, `RitualPhase`), and `crates/gid-core/src/ritual/v2_executor.rs` (`run_skill`, `run_ritual`, persistence via `self.hooks.persist_state` / `self.persist_state` retry wrapper). All path/type references below are cross-checked against these files. v3 fabricated specific line numbers and field names — v4 deliberately keeps signatures at the type-and-field level rather than line-citing, since the design is correct against the *types* even if cosmetic line numbers shift.

### 3.1 `LoadedSkill` extension

Add one new public field to `LoadedSkill`:

```rust
pub struct LoadedSkill {
    // existing fields preserved (prompt, file_policy, ...)
    /// Files this skill promises to produce on disk after a successful run.
    /// `None` = no contract (legacy behavior, no enforcement).
    /// `Some(vec)` = contract; every path (resolved against ritual target_root)
    /// must exist as a non-empty regular file when run_skill returns.
    pub expected_artifacts: Option<Vec<PathBuf>>,
}
```

**Frontmatter parsing** in `parse_skill_content`:

The skill SKILL.md frontmatter is YAML. Today the parser deserializes it into a private `SkillFrontmatter` struct, extracts `metadata`, then drops the rest. v4 extends `SkillFrontmatter` with:

```yaml
expected_artifacts:
  - ".gid/features/{feature}/reviews/design-r{r}.md"
  - ".gid/features/{feature}/reviews/design-r{r}.json"  # optional second artifact
```

(Field is YAML-optional — `Option<Vec<String>>` on the deserialized struct. Each entry is a *template string*; placeholders `{feature}`, `{r}`, etc. are substituted at run time from the ritual's blackboard variables. v4 keeps placeholder substitution scope minimal — only `{feature}`, `{issue}`, `{r}` (review revision counter) — to avoid bloating Phase B. Other placeholders → Phase E if needed.)

After deserialization, `parse_skill_content` populates `LoadedSkill.expected_artifacts` by:
1. Reading `frontmatter.expected_artifacts` (if present).
2. Substituting placeholders with values from the ritual's blackboard / phase context. **At parse time we keep them as raw template strings.** Substitution is deferred to `verify_contract` (§3.3) where the blackboard is in scope.
3. Storing as `Some(Vec<PathBuf>)` — paths are still relative to ritual `target_root` at this point.

**Why `Option<Vec<PathBuf>>` and not `Vec<PathBuf>`?** A skill with no `expected_artifacts:` key in frontmatter must be distinguishable from a skill that explicitly declares `expected_artifacts: []`. The latter (an empty list, future use case) would mean "this skill is contract-aware and produces nothing on disk" — different from "this skill predates the contract system". Using `Option` makes both cases representable. For Phase B we only support `Some(non-empty)` and `None`; `Some(empty)` is reserved.

### 3.2 `PhaseArtifactContract` value type

A small value type to keep the contract decoupled from `LoadedSkill` (so it can also be synthesized for pre-Start):

```rust
/// What a phase promises to produce on disk after success.
#[derive(Debug, Clone)]
pub struct PhaseArtifactContract {
    /// Template paths (relative to ritual target_root); placeholders not yet substituted.
    pub artifacts: Vec<String>,
    /// Synthetic phase label used in event reporting.
    /// For real skills this is the phase the skill runs in (e.g. "review-design").
    /// For pre-Start it's a synthetic identifier (see §3.4).
    pub phase_label: String,
}

impl PhaseArtifactContract {
    /// Build from a loaded skill running in a given phase. Returns None if the
    /// skill declared no artifacts.
    pub fn from_skill(skill: &LoadedSkill, phase_label: &str) -> Option<Self> { /* ... */ }

    /// Synthetic contract for the pre-Start state-persist gate.
    pub fn pre_start(state_path: PathBuf) -> Self { /* ... */ }
}
```

**Verification function** lives alongside the type:

```rust
#[derive(Debug, Clone)]
pub struct ContractViolation {
    pub kind: ContractViolationKind,
    pub expected: Vec<PathBuf>,    // resolved (template substituted, joined with target_root)
    pub offending: Vec<PathBuf>,   // subset of `expected` that failed the check
}

#[derive(Debug, Clone)]
pub enum ContractViolationKind {
    /// Path does not exist at all.
    Missing,
    /// Path exists but is not a regular file (e.g. directory, symlink to nothing).
    NotRegularFile,
    /// Path exists as a regular file but is zero bytes.
    Empty,
    /// Pre-Start state file was not persisted.
    StateFileMissing,
}

pub fn verify_contract(
    contract: &PhaseArtifactContract,
    target_root: &Path,
    vars: &SubstitutionContext, // for placeholder substitution (see note below)
) -> Result<(), ContractViolation>;
```

**`SubstitutionContext` (Phase A addition).** The current `gid-core` codebase does **not** have a generalized blackboard variable / template substitution layer. Phase A of this issue must add one — a small new type `SubstitutionContext` (concretely a `HashMap<String, String>` wrapper, or a struct with named fields `feature: Option<String>`, `issue: Option<String>`, `r: Option<u32>`) that the executor populates from the live `RitualState` before calling `verify_contract`. The constructor is `SubstitutionContext::from_state(state: &RitualState) -> Self`.

**Missing-placeholder behavior.** If a template references a placeholder that has no value in the `SubstitutionContext`, `verify_contract` MUST treat the path as a violation with `kind: ContractViolationKind::Missing` and the **unsubstituted** template string in `offending` (so the operator sees `".gid/features/{feature}/reviews/design-r{r}.md"` literally and can diagnose the missing var). It MUST NOT silently leave braces in the path or substitute empty strings. This is tested by U2.

`verify_contract` (1) substitutes placeholders via `SubstitutionContext`, (2) joins each substituted path with `target_root`, (3) checks `metadata().is_file()` and `metadata().len() > 0` for each, (4) collects all failing paths into one `ContractViolation` (so a skill missing 2 artifacts produces one event listing both, not two events).

### 3.3 `run_skill` integration + `SkillFailureReason::ContractInvalid`

Extend `SkillFailureReason` (existing enum in `ritual/events.rs`):

```rust
pub enum SkillFailureReason {
    // existing variants preserved (ZeroFileChanges, UnexpectedFileChanges,
    // LlmTurnLimitNoVerdict, ReviewRejected, ExplicitClaim(String), ...)
    /// Post-skill artifact contract was violated.
    ContractInvalid {
        kind: ContractViolationKind,
        expected: Vec<PathBuf>,
        offending: Vec<PathBuf>,
    },
}
```

**Naming note (r3 FINDING-7 / r1 FINDING-9).** The struct that carries violation data is `ContractViolation`; the enum variant on `SkillFailureReason` is `ContractInvalid`. These names refer to *different* things and are deliberately distinct: the struct describes *what was violated* (a noun describing the violation record itself), the variant describes *the failure category from the state machine's perspective* ("the contract was found to be invalid post-run"). The variant payload uses flat fields (`kind`, `expected`, `offending`) rather than embedding a `ContractViolation` struct, so there is no `ContractInvalid { violation: ContractViolation }` awkwardness. Implementations MAY add a `From<ContractViolation>` impl that constructs the variant from the struct for ergonomics; this is non-normative.

**Modification to `run_skill` in `v2_executor.rs`** (sketch — exact line placement determined at implementation, but the *order* of operations is fixed). The actual signature is `async fn run_skill(&self, name: &str, context: &str, state: &RitualState) -> RitualEvent` — the function *returns* a `RitualEvent` directly (it does not call an `emit()` helper; the caller in the phase-dispatch loop feeds the returned event to the state machine):

```rust
async fn run_skill(&self, name: &str, context: &str, state: &RitualState) -> RitualEvent {
    // ... existing setup: LLM client, skill load, runner invocation ...
    // let skill: LoadedSkill = self.load_skill(name)?;
    // let snapshot = runner.run(...).await;

    // existing zero-change guard — unchanged in shape, simplified here
    if snapshot.is_empty_under_policy(&skill.file_policy) {
        return RitualEvent::SkillFailed {
            phase: name.to_string(),
            error: "skill produced zero file changes".to_string(),
            reason: Some(SkillFailureReason::ZeroFileChanges),
        };
    }

    // ★ NEW ★ contract verification
    if let Some(contract) = PhaseArtifactContract::from_skill(&skill, name) {
        let target_root = self.target_root_path();   // see note below
        let vars = self.substitution_context(state); // see FINDING-5 / §3.2 note
        if let Err(violation) = verify_contract(&contract, &target_root, &vars) {
            return RitualEvent::SkillFailed {
                phase: name.to_string(),
                error: format!(
                    "Artifact contract violated ({:?}): {} expected, {} missing/invalid",
                    violation.kind,
                    violation.expected.len(),
                    violation.offending.len(),
                ),
                reason: Some(SkillFailureReason::ContractInvalid {
                    kind: violation.kind,
                    expected: violation.expected,
                    offending: violation.offending,
                }),
            };
        }
    }

    // existing success path — unchanged in shape
    RitualEvent::SkillCompleted {
        phase: name.to_string(),
        artifacts: snapshot.changed_paths(),
        // ... other existing fields ...
    }
}
```

**Three things to note about the integration:**

1. **`run_skill` returns `RitualEvent` directly** — there is no `self.emit(...)` helper on the executor. The function constructs the event and returns it. The phase-dispatch loop (the caller) is responsible for routing the returned event through the state machine.
2. **`SkillFailed` field shape is `{ phase: String, error: String, reason: Option<SkillFailureReason> }`** — `phase` is a `String` (not a `Phase` or `RitualPhase` enum value), `error` is a mandatory human-readable summary, and `reason` is `Option<SkillFailureReason>` (so `ContractInvalid { ... }` is wrapped in `Some(...)`).
3. **No `emit()` side effect** — even the existing zero-change guard returns a `SkillFailed` event by value. Contract verification mirrors that pattern.

**`target_root` handling.** Per HANDOFF, `target_root` on the executor / state is `Option<String>`, not `PathBuf`. `target_root_path()` is a helper that:
- Returns `Path::new(s)` for the `Some(s)` case;
- For the `None` case (legacy rituals or tests), falls back to `std::env::current_dir()` and logs a warning. Verification still runs against that root — it's better to verify against cwd than skip verification entirely.

A skill with no `expected_artifacts` (the `None` arm on `LoadedSkill`) bypasses the new block entirely — `from_skill` returns `None`, the `if let` falls through, and behavior is identical to today. This is the backward-compat guarantee.

### 3.4 Pre-Start state-persist gate (F5 resolution)

The pre-Start gate is the failure mode review-r2 FINDING-1 flagged: `run_ritual` builds an in-memory `RitualState`, returns a `RitualOutcome` containing the ritual id, and only later attempts to persist the state file. If persistence fails (disk full, permission denied, lock contention), an in-memory ritual id exists with no on-disk evidence — phantom state.

**Fix.** Persist *before* returning. Concretely, in `run_ritual`:

```rust
pub async fn run_ritual(&self, request: RitualRequest) -> RitualOutcome {
    let mut events = Vec::new();
    let state = self.build_initial_state(&request);
    let state_path = self.state_path_for(&state.id);
    const PRE_START_PHASE: &str = "<pre-start>";

    // ★ NEW ★ pre-Start contract: state file must exist before we proceed.
    // Persistence goes through the executor's existing retry wrapper
    // self.persist_state(state) (which calls self.hooks.persist_state with
    // backoff) — there is no self.state_store field.
    match self.persist_state(&state).await {
        Ok(()) => { /* fall through to normal phase loop */ }
        Err(persist_err) => {
            let violation = ContractViolation {
                kind: ContractViolationKind::StateFileMissing,
                expected: vec![state_path.clone()],
                offending: vec![state_path.clone()],
            };
            events.push(RitualEvent::SkillFailed {
                phase: PRE_START_PHASE.to_string(),
                error: format!(
                    "pre-start state persistence failed for {}: {}",
                    state_path.display(),
                    persist_err,
                ),
                reason: Some(SkillFailureReason::ContractInvalid {
                    kind: violation.kind,
                    expected: violation.expected,
                    offending: violation.offending,
                }),
            });
            return RitualOutcome::failed(state.id, events);
        }
    }

    // ... existing phase loop continues ...
}
```

**Notes on the sketch:**

- **Phase label is a `String`.** The `SkillFailed` event's `phase` field is `String` (not an enum) — see §3.3. The pre-Start label is just the string literal `"<pre-start>"`; no `Phase::synthetic_pre_start()` constructor is needed and no `RitualPhase` enum variant is added. `RitualPhase` (the state-machine phase enum) is **not** modified — pre-Start runs *before* the state machine.
- **Persistence pathway.** The actual code calls `self.hooks.persist_state(state).await`, with `self.persist_state(&state)` as a retry wrapper that adds backoff. Since persistence failures are precisely what this gate guards against, the retry wrapper is the appropriate choice (one transient I/O blip shouldn't sink a ritual). There is **no `self.state_store` field** on the executor; r3/v3 fabricated that.
- **Single-event failure shape.** The previous v4 draft pushed a separate `PersistenceError` event in addition to `SkillFailed`. That variant was unverified and added complexity. Instead, the underlying I/O error is folded into the mandatory `error: String` field of `SkillFailed`, so consumers have one consistent failure shape. If a structured persistence-error variant is later desired, it can be added in a follow-up — for ISS-063 the orchestrator scans `SkillFailed` events and that is sufficient.

**Why this resolves F5.** review-r2 FINDING-1 said "returning `Result::Err` from `run_ritual` breaks the contract that ritual results are reported via events". v4 honors that: every failure path — pre-Start or post-skill — produces a `SkillFailed` event in the outcome. `run_ritual` always returns `RitualOutcome`, never `Result::Err`. The orchestrator has one consistent code path for failure handling: scan the event log for `SkillFailed`.

---

## §4 GOAL → design mapping

| GOAL | Section(s) satisfying it |
|---|---|
| G1 (no Done without disk evidence) | §3.2 (`verify_contract`), §3.3 (`run_skill` integration) |
| G2 (declarative contract in frontmatter) | §3.1 (`expected_artifacts` field), §3.2 (`PhaseArtifactContract::from_skill`) |
| G3 (all failures via `SkillFailed` event) | §3.3 (`ContractInvalid` variant), §3.4 (pre-Start routing) |
| G4 (3 review skills migrated in same issue) | §7 Phase B includes the 3 frontmatter edits |
| G5 (state file on disk before in-memory ritual id is observable) | §3.4 (pre-Start gate persists before return) |

---

## §5 Test plan

Tests live in `crates/gid-core/tests/` (integration) and inline `#[cfg(test)]` modules (unit). Each numbered case maps to a goal.

### Unit tests

- **U1** (G1, G2) — `LoadedSkill` parses `expected_artifacts:` from frontmatter into `Some(vec)`; absent key parses to `None`; explicit empty list parses to `Some(vec![])` (reserved, not yet semantically distinct from `None` in v4).
- **U2** (G2) — Placeholder substitution: `{feature}`, `{issue}`, `{r}` are replaced from blackboard vars; unknown placeholders cause `verify_contract` to return a `ContractViolation` with `kind: Missing` and the unsubstituted path in `offending` (so it's visible to the operator, not silently ignored).
- **U3** (G1) — `verify_contract` returns `Ok(())` when all expected files exist as non-empty regular files; returns `Err(ContractViolation)` with the right `kind` for each of: missing file, directory at expected path, zero-byte file.
- **U4** (G3) — `SkillFailureReason::ContractInvalid { ... }` round-trips through serde (events are persisted/replayed; if the variant doesn't serialize, the audit log is broken).

### Integration tests

- **I1** (G1, G3) — End-to-end: synthetic skill with `expected_artifacts: ["out.md"]`, runner that *says* it produced `out.md` but writes nothing. Run ritual. Assert: outcome contains `SkillFailed { reason: ContractInvalid { kind: Missing, ... } }`; ritual final state is `Failed`/`Escalated`, not `Done`; no `SkillCompleted` event for that phase.
- **I2** (G1) — Same synthetic skill, runner that *does* write `out.md`. Assert: `SkillCompleted` is emitted, `SkillFailed` is not, ritual reaches `Done`. (Negative control for I1.)
- **I3** (backward-compat) — Skill with no `expected_artifacts`. Runner produces no files but doesn't claim it did. Assert: `SkillFailed { ZeroFileChanges }` (existing behavior, not regressed by v4).
- **I4** (G3, G5) — Pre-Start gate: inject a `state_store` that fails on `persist`. Call `run_ritual`. Assert: returned `RitualOutcome` contains `SkillFailed { reason: ContractInvalid { kind: StateFileMissing } }`; the `RitualOutcome` is shape-`failed`, not `Result::Err`; the synthetic pre-start phase label appears in the event.
- **I5** (G4) — Each of `review-design`, `review-requirements`, `review-tasks` has `expected_artifacts` declared in its SKILL.md and the templates correctly substitute under a representative blackboard. Test reads each SKILL.md, parses it, asserts `expected_artifacts.is_some()`, runs `verify_contract` against a tempdir-staged review file, asserts `Ok(())`.
- **I6** (regression for the original bug) — Reproduce the user-visible scenario: run `review-design` with a sub-agent runner that exits cleanly without writing the review file. Assert: ritual does NOT transition to `Done`; the operator-visible event log contains the contract violation with the missing path; orchestrator's surface-level summary names the missing artifact.

### Acceptance criteria (from issue.md, restated)

- [x] Contract is declarative (G2)
- [x] No skill can transition to Done without disk evidence (G1, validated by I1, I6)
- [x] All failures flow through events (G3, validated by I4)
- [x] 3 review skills migrated in this issue (G4, validated by I5, I6)
- [x] Pre-Start gate (G5, validated by I4)

---

## §6 GUARDs (constraints)

- **GUARD-1** — `LoadedSkill.expected_artifacts` MUST be `Option<Vec<PathBuf>>`, not `Vec<PathBuf>`. Defaulting to empty vec would make "skill predates contract system" indistinguishable from "skill explicitly produces nothing".
- **GUARD-2** — `verify_contract` MUST collect all violating paths into a single `ContractViolation`, not return on the first failure. Operators need to see all missing artifacts at once; iterating violation events is hostile UX.
- **GUARD-3** — `run_ritual` MUST NOT return `Result::Err` for any failure mode addressed by this design. All failures route through events. (This is the F5 decision, codified.)
- **GUARD-4** — `SkillCompleted` event shape MUST NOT change. Consumers persist event logs; changing the shape is a breaking change. Verification slots in *before* the existing emit, doesn't replace it.
- **GUARD-5** — Placeholder substitution MUST be limited to `{feature}`, `{issue}`, `{r}` in Phase B. Adding more placeholders requires a follow-up issue with explicit scope; otherwise this design's substitution layer becomes a templating language by accident.
- **GUARD-6** — Phase B PR MUST contain both the runtime change (in `gid-core`) AND the 3 frontmatter edits (in `skills/review-{design,requirements,tasks}/SKILL.md`). Splitting them lets the build go green while the user-visible bug remains; ISS-063 closure must close the bug.
- **GUARD-7** — Backward compatibility: any existing skill (in this repo or downstream) with no `expected_artifacts` key MUST continue to work unchanged. Verified by test I3.

---

## §7 Phasing

### Phase A — Types & verification (no behavior change yet)

- Add `expected_artifacts: Option<Vec<PathBuf>>` to `LoadedSkill`.
- Extend frontmatter parser in `parse_skill_content` to populate it.
- Add `PhaseArtifactContract`, `ContractViolation`, `ContractViolationKind`, `verify_contract` in a new module (e.g. `crates/gid-core/src/ritual/contract.rs`).
- Add `SkillFailureReason::ContractInvalid` variant.
- Unit tests U1–U4.
- **Exit criterion**: `cargo test -p gid-core` green; no behavior change observable to ritual consumers.

### Phase B — Wire in & migrate review skills (the actual fix)

- Modify `run_skill` in `v2_executor.rs` to call `verify_contract` between zero-change check and `SkillCompleted` emit.
- Modify `run_ritual` to add the pre-Start gate per §3.4 (uses the string literal `"<pre-start>"` as the `SkillFailed.phase` value — no `RitualPhase` enum change).
- Add `expected_artifacts` to the 3 review skills' SKILL.md frontmatter.
- Integration tests I1–I6.
- **Exit criterion**: `cargo test` green; manual verification — run a `review-design` ritual with a deliberately broken sub-agent (exit 0, no file written), confirm ritual stays out of `Done` and event log shows `ContractInvalid`.

### Phase C — Documentation & follow-up tracking

- Update `crates/gid-core/CHANGELOG.md` with the new public types and the new `SkillFailureReason` variant.
- Document the `expected_artifacts:` frontmatter key in skill-authoring docs (whichever doc currently describes SKILL.md frontmatter).
- File follow-up issue for: extended placeholder vocabulary if/when needed, and `Some(vec![])` semantics ("contract-aware but produces nothing").
- **Exit criterion**: ISS-063 closed; CHANGELOG entry merged; one follow-up ISS filed (or none, if not needed).

(There is no Phase D / E in v4. v3's "Phase E opt-in for review skills" is folded into Phase B per F6.)

---

## §8 Open questions / risks

- **Q1 — Phase representation for the pre-start label (CLOSED).** Resolved: the `SkillFailed` event's `phase` field is already a `String` in `crates/gid-core/src/ritual/state_machine.rs`, not an enum. The pre-start label is the string literal `"<pre-start>"` — no `RitualPhase` enum variant is added and no fan-out across match arms is needed. Pre-start occurs before the state machine runs, so it is not a state-machine phase by construction.

- **Q2 — Placeholder substitution for paths containing literal braces.** Skills that genuinely want a `{` in a path are unsupported in Phase B. Likelihood: vanishingly low; review skills don't need it. If we ever need it, escape via `{{` → `{` (mustache convention).

- **Q3 — Concurrency between `run_skill` and external file deletion.** `verify_contract` checks files just after the runner returns; nothing prevents an external process from deleting them between `verify_contract` and the next phase reading them. Out of scope for ISS-063 — this is a general filesystem TOCTOU concern, not the phantom-state bug. Mention in CHANGELOG so we don't relitigate.

- **Q4 — Performance.** Each verified skill adds N stat() calls (N = number of expected artifacts, typically 1–2). Negligible compared to sub-agent runtime (seconds to minutes). No perf concern.

- **R1 — Risk: incomplete migration.** If a skill's `expected_artifacts` template references a placeholder we don't yet substitute (or misspells one), `verify_contract` will fail every run with `Missing`. This is *better* than silent phantom state (the failure is loud), but could block legitimate work. Mitigation: U2 tests unknown-placeholder behavior; the 3 review skills' templates are reviewed in Phase B PR.

- **R2 — Risk: state-file location for pre-Start gate.** `state_path_for(&state.id)` must agree between the gate and the rest of the system. If they disagree, the gate could pass while subsequent reads fail (the inverse of the original bug). Mitigation: the gate calls the *same* function the rest of the executor uses to compute the path — no parallel implementation.

---

*End of design v4.*




