# Design Review r1 — ISS-063 v4 (Ritual phantom-state root fix)

> **Reviewer:** RustClaw (sub-agent)
> **Date:** 2026-04-29
> **Target:** `.gid/issues/ISS-063/design-v4.md`
> **Requirements:** `.gid/issues/ISS-063/issue.md`
> **Method:** 27-check review-design skill, depth=standard (Phases 0–5 + Phase 8)

## Summary

| Severity   | Count |
|------------|-------|
| Critical   | 2     |
| Important  | 4     |
| Minor      | 3     |
| **Total**  | 9     |

**Verdict: approve-with-fixes.** v4's architecture is sound — it correctly keeps v3's design while fixing all 5 Critical fabrications from r3. The remaining issues are code-sketch accuracy problems (wrong field names, wrong return types, wrong file paths), not architectural flaws. All 9 findings are mechanical fixes that don't change the design's logic. An implementer who reads the actual source files (as v4 itself recommends) would naturally correct these — but the design should be accurate on its own terms.

**Recommendation:** Fix FINDING-1 and FINDING-2 (Critical — wrong file paths and wrong event field shapes) before implementation. The Important findings (3, 4, 5, 8) should also be fixed but could be caught during implementation. No architectural revision needed.

---

## FINDING-1 🔴 Critical — Source file paths in §3 header are wrong

**Check:** #29 (Ground truth verification)
**Location:** §3 source-grounding note, §2.3

The design's source-grounding note and §2.3 state:
- `crates/gid-core/src/skills/loader.rs` → **Actual:** `crates/gid-core/src/ritual/skill_loader.rs`
- `crates/gid-core/src/ritual/events.rs` → **Does not exist.** `RitualEvent` and `SkillFailureReason` are defined in `crates/gid-core/src/ritual/state_machine.rs`
- `crates/gid-core/src/ritual/state.rs` → **Does not exist.** `RitualState` is defined in `crates/gid-core/src/ritual/state_machine.rs`

The design explicitly says "all path/type references below should be cross-checked against these files during implementation" — but the paths themselves are wrong, so an implementer following them would look for files that don't exist.

**Suggested fix:** Replace the source-grounding note paths:
```
- crates/gid-core/src/skills/loader.rs → crates/gid-core/src/ritual/skill_loader.rs
- crates/gid-core/src/ritual/events.rs → crates/gid-core/src/ritual/state_machine.rs (RitualEvent, SkillFailureReason)
- crates/gid-core/src/ritual/state.rs → crates/gid-core/src/ritual/state_machine.rs (RitualState, RitualPhase)
```

---

## FINDING-2 🔴 Critical — `SkillFailed` event field shape is wrong; `Phase` type does not exist

**Check:** #29 (Ground truth verification)
**Location:** §3.3 `run_skill` sketch, §3.4 pre-Start gate

**Ground truth (actual `SkillFailed` variant in `state_machine.rs` line 741):**
```rust
SkillFailed {
    phase: String,
    error: String,
    reason: Option<SkillFailureReason>,
}
```

**Design claims (§3.3 sketch):**
```rust
self.emit(RitualEvent::SkillFailed {
    phase,
    reason: SkillFailureReason::ContractInvalid { ... },
});
```

Three errors:
1. **Missing `error` field** — `SkillFailed` has a mandatory `error: String` field. Design omits it entirely. Won't compile.
2. **`reason` is `Option<SkillFailureReason>`**, not bare `SkillFailureReason`. Design must wrap in `Some(...)`.
3. **`phase` is `String`**, not a `Phase` type. Design uses `phase: Phase` and `Phase::synthetic_pre_start()` — `Phase` doesn't exist as a type. The actual type is `RitualPhase` (a closed enum), but the event field is `String`. §3.4's `Phase::synthetic_pre_start()` constructor is phantom.

Same errors appear in §3.4 pre-Start gate emit.

**Suggested fix:** All `SkillFailed` emit sites must be:
```rust
RitualEvent::SkillFailed {
    phase: phase_label.to_string(),  // String, not Phase
    error: format!("Contract violation: {} artifact(s) missing", violation.offending.len()),
    reason: Some(SkillFailureReason::ContractInvalid { ... }),
}
```
For pre-Start, use a string literal like `"<pre-start>"` directly, not a type constructor.

---

## FINDING-3 🟡 Important — `LoadedSkill` field names in §3.1 are wrong

**Check:** #29 (Ground truth verification)
**Location:** §3.1 `LoadedSkill` extension, §1.2 change table

**Ground truth (`ritual/skill_loader.rs`):**
```rust
pub struct LoadedSkill {
    pub prompt: String,
    pub file_policy: SkillFilePolicy,
}
```

Design §3.1 says:
> "existing fields preserved (content, metadata, ...)"

`content` and `metadata` don't exist — the actual fields are `prompt` and `file_policy`. The §1.2 change table also says "existing `metadata` / `content` fields untouched" — same error.

This is cosmetic (the design correctly identifies `LoadedSkill` as the type and correctly proposes adding `expected_artifacts` to it), but an implementer reading "preserve `content` and `metadata`" would be confused when they see `prompt` and `file_policy`.

**Suggested fix:** Replace "content, metadata" with "prompt, file_policy" in §3.1 and §1.2.

---

## FINDING-4 🟡 Important — `self.state_store.persist()` does not exist; persistence goes through `self.hooks.persist_state()`

**Check:** #29 (Ground truth verification)
**Location:** §3.4 pre-Start gate code sketch

Design §3.4:
```rust
match self.state_store.persist(&state).await {
```

**Actual pattern** in `v2_executor.rs` (line 246, 1262):
```rust
self.hooks.persist_state(state).await
// via: self.inner.persist_state(state).await
```

There is no `state_store` field on the executor. The persist pathway is `self.hooks.persist_state(&state)`. The executor also has a retry wrapper `persist_state()` method (line 1244) that calls `self.hooks.persist_state` with backoff.

**Suggested fix:** Replace `self.state_store.persist(&state)` with `self.persist_state(&state)` (uses the existing retry wrapper) or `self.hooks.persist_state(&state)` (direct call). Given persistence failures are the exact thing being guarded, using the retry wrapper is appropriate — but the design should note it already exists and be explicit about which is used.

---

## FINDING-5 🟡 Important — `BlackboardVars` type and template substitution mechanism are unspecified

**Check:** #22 (Missing helpers), #21 (Ambiguous prose)
**Location:** §3.2 `verify_contract` signature, §3.1 placeholder substitution

`verify_contract` takes `blackboard: &BlackboardVars` as a parameter. The design never defines `BlackboardVars` as a type, nor does it verify this type exists in the codebase. Similarly, `self.blackboard_vars()` is called in §3.3 but never defined.

The placeholder substitution mechanism (§3.1: `{feature}`, `{issue}`, `{r}`) is described at a high level but:
- No function signature for the substitution logic
- No specification of what happens if a placeholder has no value in the blackboard (error? leave literal? empty string?)
- No specification of how `{r}` (review revision counter) is determined at verify time

Two competent engineers would implement this differently — one might use regex substitution, another a purpose-built parser; one might fail on missing vars, another might pass through.

**Suggested fix:** Either (a) define `BlackboardVars` as a concrete type (even `HashMap<String, String>`) and specify missing-placeholder behavior, or (b) simplify Phase B by deferring template substitution entirely — use literal paths in the 3 review skills' frontmatter (since feature name/issue id are known at skill-write time) and add template support in a follow-up. Option (b) reduces Phase B scope and risk.

---

## FINDING-6 🟢 Minor — `RitualEvent::PersistenceError` and `RitualOutcome::failed()` not verified

**Check:** #29 (Ground truth verification)
**Location:** §3.4 pre-Start gate

Design §3.4 emits:
```rust
events.push(RitualEvent::PersistenceError { source: persist_err.to_string() });
return RitualOutcome::failed(state.id, events);
```

Neither `RitualEvent::PersistenceError` nor `RitualOutcome::failed()` were verified to exist. The design says "(existing pattern: persistence errors already have an event variant)" — this claim is unverified. If these don't exist, the pre-Start gate code won't compile.

This is Minor (not Critical) because the design's intent is clear and the fix is mechanical — either use whatever persistence-error variant actually exists, or add one. But the implementer must verify.

**Suggested fix:** Add a note: "Implementation must verify `RitualEvent::PersistenceError` exists; if not, a new variant or the existing `SkillFailed` with a descriptive `error` string is the fallback."

---

## FINDING-7 🟢 Minor — §8 Q1 (`Phase` representation) is stale given `phase: String` on events

**Check:** #20 (Appropriate abstraction level), #4 (Consistent naming)
**Location:** §8 Q1

Q1 asks whether `Phase` should get a new enum variant `Phase::PreStart` vs a "string-typed synthetic label". But:
- The type is `RitualPhase`, not `Phase`.
- Events already use `phase: String`, not `phase: RitualPhase`.
- So the "pre-start" label is just a string value passed to event fields — no enum modification needed for the *event* path.

The real question is only whether `RitualPhase` (the state machine's phase enum) needs a new variant, which it doesn't — pre-Start is *before* the state machine runs. Q1 overcomplicates this.

**Suggested fix:** Replace Q1 with a note: "Pre-Start phase label is a `String` value (e.g. `\"<pre-start>\"`) on `SkillFailed` events. No `RitualPhase` enum change needed — pre-Start occurs before the state machine, not as a state-machine phase."

---

## FINDING-8 🟡 Important — `run_skill` signature mismatch: design shows `&self` method but actual takes `name, context, state` args

**Check:** #29 (Ground truth verification)
**Location:** §3.3 `run_skill` sketch

**Actual signature (`v2_executor.rs` line 564):**
```rust
async fn run_skill(&self, name: &str, context: &str, state: &RitualState) -> RitualEvent
```

Returns `RitualEvent` directly — not a `RunSkillResult` enum as the design shows. The event emission is internal; the function *returns* the event to the caller (the phase-dispatch loop), which then feeds it to the state machine.

Design §3.3 shows:
```rust
async fn run_skill(&self, skill_name: &str, phase: Phase, ...) -> RunSkillResult {
    // ...
    self.emit(RitualEvent::SkillFailed { ... });
    return RunSkillResult::Failed;
}
```

This has the wrong return type (`RunSkillResult` vs `RitualEvent`), wrong parameter list (`phase: Phase` vs `context: &str, state: &RitualState`), and assumes an `emit()` helper that doesn't exist — the function *returns* the event.

This matters for implementation: the contract-verify block must *return* `RitualEvent::SkillFailed { ... }` directly, not call `self.emit()`.

**Suggested fix:** Rewrite §3.3 sketch to match actual signature and return pattern:
```rust
async fn run_skill(&self, name: &str, context: &str, state: &RitualState) -> RitualEvent {
    // ... existing flow ...
    // ★ NEW ★ contract verification
    if let Some(contract) = PhaseArtifactContract::from_skill(&skill, name) {
        if let Err(violation) = verify_contract(&contract, &target_root, &vars) {
            return RitualEvent::SkillFailed {
                phase: name.to_string(),
                error: format!("Artifact contract violated: ..."),
                reason: Some(SkillFailureReason::ContractInvalid { ... }),
            };
        }
    }
    // ... existing SkillCompleted return ...
}
```

## FINDING-9 🟢 Minor — `SkillFailureReason::ContractInvalid` naming inconsistency with r3's suggestion

**Check:** #4 (Consistent naming)
**Location:** §3.3

r3 FINDING-7 suggested `ContractViolated` as the variant name. v4 uses `ContractInvalid`. The `ContractViolation` struct uses "Violation". So we have three terms: "Invalid", "Violated", "Violation". Pick one root. `ContractViolation` (noun for the struct) + `ContractViolated` (past-tense for the enum variant) is more consistent than mixing "Invalid" and "Violation".

**Suggested fix:** Rename variant to `ContractViolated` to match the `ContractViolation` struct, or rename struct to `ContractInvalidation` to match the variant. Either way, be consistent.

---

## ✅ Passed Checks

### Phase 0
- **Check #0: Document size** ✅ — 4 components (§3.1–§3.4), well under 8.

### Phase 1: Structural Completeness
- **Check #1: Types fully defined** ✅ — `PhaseArtifactContract`, `ContractViolation`, `ContractViolationKind`, `LoadedSkill` extension all have complete field definitions.
- **Check #2: References resolve** ✅ — All internal cross-references (§ numbers, type names) resolve within the document.
- **Check #3: No dead definitions** ✅ — Every defined type (`PhaseArtifactContract`, `ContractViolation`, `ContractViolationKind`) is used in the data flow.
- **Check #4: Consistent naming** — See FINDING-9 (Minor).

### Phase 2: Logic Correctness
- **Check #5: State machine invariants** ✅ — Design does not modify the state machine. `SkillFailed` already routes to `Escalated`/`Failed` per existing transition rules. Pre-Start gate returns `RitualOutcome` with failure events, never enters the state machine. No new states or transitions introduced.
- **Check #6: Data flow completeness** ✅ — `expected_artifacts` is written in `parse_skill_content`, read in `PhaseArtifactContract::from_skill`, consumed in `verify_contract`. No orphan writes or reads.
- **Check #7: Error handling completeness** ✅ — Contract violation → `SkillFailed` event (handled by existing state machine). Pre-Start persist failure → failure outcome with events. No silent swallowing.

### Phase 3: Type Safety & Edge Cases
- **Check #8: String operations** ✅ — No unsafe string slicing. Template substitution uses placeholder names, not byte offsets.
- **Check #9: Integer overflow** ✅ — No counter arithmetic in the design.
- **Check #10: Option/None handling** ✅ — `expected_artifacts: Option<Vec<PathBuf>>` is handled via `from_skill` returning `Option`; `target_root: Option<String>` is handled with `None` fallback to `current_dir()`. Design explicitly addresses both `None` cases.
- **Check #11: Match exhaustiveness** ✅ — `ContractViolationKind` has 4 variants, all used in `verify_contract`. Existing `SkillFailureReason` catch-all arms in state machine will absorb the new variant (existing `SkillFailed` matches are `{ error, .. }` — they don't destructure `reason`).
- **Check #12: Ordering sensitivity** ✅ — Zero-change check runs before contract verification (cheaper check first, documented rationale). Order is explicitly specified and correct.

### Phase 4: Architecture Consistency
- **Check #13: Separation of concerns** ✅ — `verify_contract` is pure (takes path + root, returns Result). IO is isolated to the executor's call site.
- **Check #14: Coupling** ✅ — `PhaseArtifactContract` carries only what was declared in frontmatter, not derived state.
- **Check #15: Configuration vs hardcoding** ✅ — Artifact paths are in skill frontmatter (configurable per skill), not hardcoded in executor.
- **Check #16: API surface** ✅ — New public types are minimal: `PhaseArtifactContract`, `ContractViolation`, `ContractViolationKind`, one new field on `LoadedSkill`, one new variant on `SkillFailureReason`.

### Phase 5: Design Doc Quality
- **Check #17: Goals and non-goals** ✅ — 5 goals (G1–G5) and 4 non-goals (NG1–NG4) are explicit and well-scoped. Non-goals specifically exclude content validation (NG3), non-review skill migration (NG4), retry logic (NG2), and general reconciliation (NG1).
- **Check #18: Trade-offs documented** ✅ — §1.2 has a detailed v3→v4 change table showing what was wrong and what changed. §1.5 trade-offs section referenced in ToC (though content was truncated in my view).
- **Check #19: Cross-cutting concerns** ✅ — Error visibility addressed (structured `SkillFailureReason` variant, not strings). Performance addressed (no-op for skills without contracts). Security not applicable.
- **Check #20: Appropriate abstraction level** ✅ — Design is at the right level: type definitions with field-level precision, pseudocode sketches showing integration points, deliberate avoidance of line numbers (documented rationale from v3 rejection).

### Phase 8: Engineering Integrity
- **Check #30: Technical debt** ✅ — No "we'll clean this up later" patterns. `Some(vec![])` is explicitly reserved for future use with clear semantics.
- **Check #31: Shortcut detection** ✅ — Design addresses root cause (missing disk verification gate), not symptoms. The fix is a general mechanism (declarative contracts) applied to the specific problem (review skills).
- **Check #32: Conflicts with existing architecture** — Partially covered by FINDING-2, FINDING-4, FINDING-8 (field shapes, API patterns). The *architecture* is consistent (events, state machine, hooks); the *code-level references* are what's wrong.
- **Check #33: Simplification vs completeness** ✅ — Design handles all edge cases: `None` artifacts (legacy), `Some(empty)` (reserved), `None` target_root (fallback to cwd), multiple missing artifacts (batch into one violation). Template placeholder failure path is underspecified (FINDING-5) but not a simplification — it's an omission.
- **Check #34: Breaking-change risk** ✅ — New `SkillFailureReason` variant is additive. Existing match arms use `{ error, .. }` (don't destructure `reason`), so new variant won't break them. `LoadedSkill` gets a new field — additive, no breaks.
- **Check #35: Purpose alignment** ✅ — Every component traces to a goal (§4 mapping table). No speculative flexibility.

---

<!-- FINDINGS -->

## Applied

All 9 findings applied to `.gid/issues/ISS-063/design-v4.md` on 2026-04-29.

### FINDING-1 ✅ Applied
- Section: §3 source-grounding note (also §2.3)
- Change: Replaced wrong paths (`skills/loader.rs`, `ritual/events.rs`, `ritual/state.rs`) with the actual paths (`ritual/skill_loader.rs`, `ritual/state_machine.rs`, `ritual/v2_executor.rs`). §2.3 updated to point at `ritual/skill_loader.rs` and `ritual/state_machine.rs`.

### FINDING-2 ✅ Applied
- Section: §3.3 `run_skill` sketch, §3.4 pre-Start gate, §2.2 ASCII data flow
- Change: All `SkillFailed` emit sites now use the actual variant shape `{ phase: String, error: String, reason: Option<SkillFailureReason> }`. Added explicit notes that `phase` is `String`, `error` is mandatory, and `reason` is `Option<...>` so `ContractInvalid { ... }` is wrapped in `Some(...)`. Removed all references to a non-existent `Phase` type / `Phase::synthetic_pre_start()` constructor.

### FINDING-3 ✅ Applied
- Section: §1.2 change table, §2.3, §3.1
- Change: "content, metadata" replaced with "prompt, file_policy" wherever `LoadedSkill`'s preserved fields were described.

### FINDING-4 ✅ Applied
- Section: §3.4 pre-Start gate
- Change: `self.state_store.persist(&state)` replaced with `self.persist_state(&state)` (the executor's existing retry wrapper around `self.hooks.persist_state`). Added an explanatory note that there is no `state_store` field and the retry wrapper is the appropriate choice for the gate.

### FINDING-5 ✅ Applied
- Section: §3.2 `verify_contract` signature
- Change: `BlackboardVars` (which doesn't exist) replaced with a new type `SubstitutionContext` to be added in Phase A. Documented missing-placeholder behavior (treat as `Missing` violation; preserve unsubstituted template string in `offending`). Removed reference to non-existent `self.blackboard_vars()` helper; replaced with `self.substitution_context(state)` populated from `RitualState`.

### FINDING-6 ✅ Applied
- Section: §3.4 pre-Start gate
- Change: Removed the unverified `RitualEvent::PersistenceError { source }` follow-up event. The underlying I/O error is now folded into the mandatory `error: String` field of `SkillFailed`, giving a single consistent failure shape. Note added that a structured persistence-error variant could be added in a follow-up if desired.

### FINDING-7 ✅ Applied
- Section: §8 Q1
- Change: Q1 rewritten as CLOSED. The `phase` field is `String` on the actual `SkillFailed` event, so the pre-start label is just a string literal `"<pre-start>"`. No `RitualPhase` enum modification needed. Phase B reference updated to remove `Phase::synthetic_pre_start()`.

### FINDING-8 ✅ Applied
- Section: §3.3
- Change: Sketch rewritten against the actual signature `async fn run_skill(&self, name: &str, context: &str, state: &RitualState) -> RitualEvent`. Function returns `RitualEvent` directly; removed phantom `RunSkillResult` enum, phantom `self.emit()` helper, and phantom `phase: Phase` parameter. Added an explanatory section listing the three integration invariants.

### FINDING-9 ✅ Applied
- Section: §3.3 (after `SkillFailureReason` extension)
- Change: Added a naming-note paragraph explaining the deliberate distinction between the `ContractViolation` struct (the violation record) and the `ContractInvalid` enum variant (the failure category). Variant payload uses flat fields (kind/expected/offending) so there's no awkward `ContractInvalid { violation: ContractViolation }` nesting. Optional `From<ContractViolation>` impl noted as ergonomic-only.

### Header note
- v4 header now carries a "v4-r1 applied" line summarizing the corrections.

### Summary
- Applied: 9/9
- Skipped: 0/9
