# Design Review r1 — ISS-063 (disk-truth verification)

> **Reviewer:** explorer sub-agent (review-design skill)
> **Date:** 2026-04-29
> **Target:** .gid/issues/ISS-063/design.md
> **Requirements:** .gid/issues/ISS-063/issue.md
> **Method:** review-design skill, depth=standard (Phases 0-5 + Phase 8)

## Summary

| Severity   | Count |
|------------|-------|
| Critical   | 3     |
| Important  | 5     |
| Minor      | 3     |
| **Total**  | 11    |

**Recommendation:** needs major revision before implementation. The two showstoppers are FINDING-1 (the `StatePersistFailed` machinery proposed in §3.2 already exists with a richer shape — proceeding as designed would regress §6.3.3's tested two-mode behaviour) and FINDING-6 (§3.1 may be defending the wrong layer; needs verification of where `SkillCompleted.artifacts` is sourced before this design is sound).

**Implementation confidence:** low — until §3.2 is rewritten as a code audit (no new event) and §3.1's layer-correctness is established, an implementer would either duplicate existing variants or add a redundant check that doesn't eliminate the user-visible symptom.

### Passed checks (depth=standard, Phases 0-5 + 8)

- Check #0 (doc size): 1 component family in §3 (two surfaces: §3.1, §3.2) — well under the 8-component threshold ✅
- Check #4 (naming consistency): `verify_artifacts_or_fail`, `ArtifactsMissingOnDisk` consistent throughout ✅
- Check #6 (data flow §4): three paths (happy / lying skill / persist failure) traced explicitly ✅
- Check #18 (trade-offs): §9 enumerates four alternatives with rejection rationale ✅
- Check #19 (cross-cutting): §6 OQ3 addresses performance; §5 covers error visibility ✅
- Check #28 (rollout): single-PR scope is reasonable; additive variants (modulo FINDING-1) ✅
- Check #30 (technical debt): no "clean up later" phrasing introduced; design is presented as a permanent gate ✅

---

## FINDING-1 🔴 Critical — `StatePersistFailed` already exists with a different shape than design proposes

**Section:** §3.2 "New event"
**Check:** #29 (Ground truth verification), #1 (Structural completeness)

The design says: *"Add `StatePersistFailed { path: PathBuf, error: String, attempts: u32 }` as a NEW variant on `RitualEvent`."*

Verified against `state_machine.rs:795-799`:

```rust
StatePersistFailed {
    attempt: u32,
    error: String,
    kind: SaveStateKind,
},
```

The variant **already exists** and is fully wired:
- emitted by `V2Executor`'s persist_state retry wrapper after `MAX_ATTEMPTS` (T03)
- consumed by `state_machine.rs:1693` `(_, StatePersistFailed { attempt, error, kind })` arm (T04)
- two-mode behavior already implemented: `Boundary` kind → `Escalated`; `Periodic` kind → flips `persist_degraded` side-channel, escalates only after 5 consecutive failures
- `persist_degraded` field on `RitualState` (state_machine.rs:333) tracks consecutive failures
- six-branch test cluster pins behavior at state_machine.rs:3464+ ("§6.3.3 transition table")

**Implications:**
1. The design's proposed shape `{ path, error, attempts }` (no `kind`) would be a **regression** — it loses the `Boundary` vs `Periodic` distinction that determines whether the ritual aborts or degrades.
2. The design's claim that "ISS-050 retry loop exhausts budget" matches reality (good), but the proposed routing — *"every transition that currently produces `StatePersisted` MUST also handle `StatePersistFailed` and route to the existing `Failed` terminal phase"* — is **wrong/incomplete**. Routing already exists, and it deliberately does NOT always go to `Failed` (Periodic failures degrade-and-continue, by design). Forcing every `StatePersistFailed` to Failed would break the §6.3.3 contract pinned by tests.
3. The design's NG4 claim "ISS-050 already handles the save_state failure → notify user path" is true, but the design then re-proposes the same machinery as if it doesn't exist.

**Suggested fix:**
Rewrite §3.2 entirely. Replace the "add new event + new routing" framing with:
- "Audit current persistence call sites; verify every site that `let _ = save_state(...)` exists is either (a) routed through the dispatcher's `persist_state` retry wrapper, or (b) explicitly justified as fire-and-forget. **No new event is added.** §3.2 reduces to a code-audit task."
- Drop the `StatePersistFailed` definition block.
- Drop §4.3 step 5 ("Executor emits StatePersistFailed") — that already happens.
- Update §7 "additive enum variant" claim — it isn't additive, it already exists.
- T7 should be re-checked against the existing six-branch test cluster (state_machine.rs:3464+) — likely already covered; design should cite which existing test covers the case rather than adding a duplicate.

---

## FINDING-2 🔴 Critical — `HarnessCompleted` / `HarnessFailed` / `HarnessFailureReason` do not exist

**Section:** §3.1 (behaviour matrix, integration point), §3.2-adjacent §6 OQ1
**Check:** #1 (every type fully defined), #2 (every reference resolves), #29 (ground truth)

The design's behaviour matrix in §3.1 includes:

> `HarnessCompleted { ... artifacts ... }` → `HarnessFailed { reason: ArtifactsMissingOnDisk, ... }`

And §3.1 "Integration point" says: *"In `run_harness`, mirror after `HarnessCompleted` construction."*

And §6 OQ1: *"`HarnessFailureReason`. Does a typed reason enum already exist for `HarnessFailed`?"*

**None of these exist.** Verified via `grep -rn "HarnessCompleted\|HarnessFailed\|HarnessFailureReason" crates/gid-core/src/` → 0 hits.

The actual state of `run_harness` (v2_executor.rs:1180+):

```rust
async fn run_harness(&self, tasks: &[String], state: &RitualState) -> RitualEvent {
    // Harness execution is complex — for now, treat as a single skill call
    // with all tasks concatenated as context.
    ...
    self.run_skill("implement", &context, state).await
}
```

`run_harness` returns a `SkillCompleted`/`SkillFailed`, **not a Harness*-prefixed event**. There is no separate harness event family.

**Implications:**
1. The §3.1 integration point "mirror after `HarnessCompleted` construction" is a no-op — there is nothing to mirror. If `verify_artifacts_or_fail` wraps `run_skill`'s output, it already covers `run_harness` because the latter delegates to the former.
2. T6/T7 against `HarnessCompleted` cannot be written as described.
3. OQ1 is moot — there is no `HarnessFailureReason` to extend, only `SkillFailureReason`.

**Suggested fix:**
- Strike the `HarnessCompleted` and `HarnessFailed` rows from the §3.1 behaviour matrix.
- Strike "In `run_harness`, mirror after `HarnessCompleted` construction" — replace with one sentence: *"Because `run_harness` delegates to `run_skill`, wrapping at the `run_skill` egress is sufficient."*
- Strike OQ1 entirely (replace with: "No HarnessFailureReason exists; harness failures route through `SkillFailureReason`.").
- Update §5 error table row "Harness reports phantom output" → fold into the skill row.

---

## FINDING-3 🔴 Critical — `RitualEvent` is not `#[non_exhaustive]`; design defers verification of a load-bearing assumption

**Section:** §7 Migration & Rollout
**Check:** #29 (Ground truth), #34 (Breaking-change risk)

§7 says: *"`RitualEvent` is already non-exhaustive (TODO: verify) or all known embedders use catch-all arms. **Action:** verify during implementation."*

Verified: `pub enum RitualEvent {` at `state_machine.rs:708` has **no `#[non_exhaustive]` attribute**. Adding any new variant is a breaking change for every external `match` against `RitualEvent` that doesn't use `_`.

Combined with FINDING-1 (the variant the design wants to add already exists), this lands as: the design *thinks* it is adding a variant but it isn't, so the breaking-change concern is moot for ISS-063 itself — but the unverified assumption signals a process gap. Future designs that *do* add variants will inherit this risk.

**Suggested fix:**
- Strike the "TODO: verify" — replace with the verified statement: *"`RitualEvent` is not `#[non_exhaustive]`. ISS-063 does not add a new variant (see FINDING-1), so this is not a concern for this design."*
- Optional follow-up issue: add `#[non_exhaustive]` to `RitualEvent` so future variant additions are non-breaking.

---

## FINDING-4 🟡 Important — `verify_artifacts_or_fail` signature uses `tokio::fs::metadata` but is declared as a sync `fn`

**Section:** §3.1 Signature
**Check:** #20 (abstraction level), #21 (ambiguous prose), #29 (ground truth)

The signature in §3.1 is:

```rust
fn verify_artifacts_or_fail(
    event: RitualEvent,
    project_root: &Path,
) -> RitualEvent;
```

But the doc comment says: *"Pure-ish: only side effect is `tokio::fs::metadata` per artifact."*

`tokio::fs::metadata` is async — it returns `impl Future<Output = io::Result<Metadata>>`. A non-`async` `fn` cannot `.await` it. Either the function must be `async fn`, or it must use `std::fs::metadata` (blocking).

Given the rest of `v2_executor.rs` uses async I/O (verified: `run_skill`/`run_harness` are `async fn`), the intended choice is `async fn`. But this matters because:
- `verify_artifacts_or_fail` is described as a *free function* "trivial to unit-test without a full V2Executor". Async unit tests need a runtime, but this is fine in `#[tokio::test]`.
- Calling site shown in §3.1 is plain `verify_artifacts_or_fail(completed, &self.config.project_root)` — no `.await`. That won't compile.

**Suggested fix:** change signature to:

```rust
async fn verify_artifacts_or_fail(
    event: RitualEvent,
    project_root: &Path,
) -> RitualEvent;
```

and the call site to:
```rust
let completed = verify_artifacts_or_fail(completed, &self.config.project_root).await;
```

Alternatively, use blocking `std::fs::metadata` inside `tokio::task::spawn_blocking` if blocking the executor thread is unacceptable — but this is overkill for N stat calls; `async fn` + `tokio::fs::metadata` is the clean choice that matches existing conventions.

---

## FINDING-5 🟡 Important — `SkillFailureReason` variant list in §3.1 is incomplete

**Section:** §3.1 "Failure reason enum"
**Check:** #1 (every type fully defined), #29 (ground truth)

Design shows:
```rust
pub enum SkillFailureReason {
    ZeroFileChanges,           // existing
    UnexpectedFileChanges,     // existing
    ArtifactsMissingOnDisk,    // NEW
}
```

Actual at `state_machine.rs:868`:
```rust
pub enum SkillFailureReason {
    ZeroFileChanges,
    UnexpectedFileChanges,
    LlmTurnLimitNoVerdict,
    ReviewRejected,
    ExplicitClaim(String),
}
```

The design omits three existing variants. This is misleading for a reader who is going to mechanically apply the diff, and creates risk that the implementer truncates the enum or misorders its `Debug`/serde discriminants when adding `ArtifactsMissingOnDisk`.

**Suggested fix:** show the full enum-as-it-exists with the new variant added at the end:

```rust
pub enum SkillFailureReason {
    ZeroFileChanges,
    UnexpectedFileChanges,
    LlmTurnLimitNoVerdict,
    ReviewRejected,
    ExplicitClaim(String),
    ArtifactsMissingOnDisk { missing: Vec<PathBuf> },  // NEW
}
```

Also: consider whether the new variant should carry the missing path list as structured data (shown above) rather than only formatting it into the `error: String` field of `SkillFailed`. Structured data lets tests assert `assert_eq!(missing, vec!["phantom.md"])` without string-matching, matching the precedent set by the rest of the enum (`ExplicitClaim(String)`).

---

## FINDING-6 🟡 Important — Conflict with existing architecture: `run_skill` already verifies file changes via `file_snapshot`; design adds a parallel verification path

**Section:** §3.1 Integration point, §4.1 Happy path
**Check:** #32 (Conflicts with existing architecture), #31 (root fix vs patch), #26 (similar functionality)

`run_skill` (v2_executor.rs:564..) already runs a `file_snapshot::diff` before constructing `SkillCompleted` (verified: §4.1 step 2 of design even acknowledges this — *"`file_snapshot::diff` confirms a.md is in the actual on-disk diff"*). Around lines 815-840 the existing code already:

1. Diffs the snapshot.
2. If `file_policy=required` and zero changes → `SkillFailed { reason: ZeroFileChanges }`.
3. If `file_policy=none` and unexpected changes → `SkillFailed { reason: UnexpectedFileChanges }`.
4. Otherwise constructs `SkillCompleted { artifacts }` from the diff.

Note step 4: the `artifacts` list in `SkillCompleted` appears to be **derived from the actual on-disk diff**, not from `SkillResult.artifacts_created`. If that's true (worth re-reading lines 770-840 of v2_executor.rs to confirm), then by construction every path in `SkillCompleted.artifacts` came from the disk-truth snapshot — and `verify_artifacts_or_fail` is verifying paths that already came from disk. The "phantom artifact" failure mode the design wants to catch **cannot occur via this path** because the runner's claimed `artifacts_created` is filtered against the diff first.

This makes §3.1 either:
(a) **redundant defense** — a belt-and-suspenders check against an already-verified list, which is fine but should be documented as such (Phase 8 #35 — speculative flexibility), OR
(b) **a fix in the wrong layer** — if the actual bug is that `SkillCompleted.artifacts` is constructed from `SkillResult.artifacts_created` directly (not the snapshot diff), then the root fix is to construct `artifacts` from the diff, not to add a downstream stat gate.

The design does not distinguish these cases. ISS-063's evidence ("no file under engram/.gid/reviews/ ... 3-minute auto-apply timer would apply findings that were never written") suggests the actual lying happens at a *higher* layer (the chat/notify message), not in `SkillCompleted`. **The design may be defending the wrong boundary.**

**Suggested fix:**
- Add a §2.5 "Where the lie originates" subsection. Read v2_executor.rs:770-840 to determine: does `SkillCompleted.artifacts` come from `SkillResult.artifacts_created` (runner-asserted) or from the file_snapshot diff (disk-observed)?
- If disk-observed: document `verify_artifacts_or_fail` as redundant defense-in-depth; add a §3.0 component that addresses where the *user-facing message* ("Review complete. Check .gid/reviews/...") is generated and gate THAT on disk verification (the issue's actual symptom).
- If runner-asserted: change the fix to "construct `artifacts` from the diff, drop the runner's `artifacts_created` field as advisory only" — that is the root fix, and it eliminates the need for §3.1 entirely.

This is the **single most important finding** in this review w.r.t. Phase 8 (root fix vs patch). Without resolving it, ISS-063 risks shipping a layer that doesn't actually fix the symptom in the issue.

---

## FINDING-7 🟡 Important — NG1 contradicts an explicit acceptance criterion of the issue

**Section:** §1.2 NG1
**Check:** #17 (goals/non-goals consistency), #33 (simplification vs completeness)

ISS-063 issue.md acceptance criteria includes:
> - [ ] Ritual state file (`<project>/.gid/runtime/rituals/r-<id>.json`) is created at ritual start, before any phase runs.
> - [ ] Cross-workspace ritual (rustclaw → engram) writes state file under the **target project's** `.gid/runtime/rituals/`, not the caller's.

Design §1.2 NG1 declares this **out of scope**: *"The ISS-063 issue text references `.gid/runtime/rituals/r-<id>.json`, but that path belongs to the legacy `state_machine.rs` daemon path... We keep the current path."*

This is a Phase 8 #33 simplification: dropping a stated requirement without proving it's invalid. The justification ("legacy daemon path") may be correct, but it needs evidence:
- Is `<project>/.gid/runtime/rituals/` actually unused? Where is the V2Executor state file written? (NG1 says `<project>/.gid/ritual-state.json` — verify this against `save_state` at v2_executor.rs:1305.)
- The cross-workspace bug ("rustclaw → engram writes to caller's runtime dir, not target's") is independent of which directory layout is used — that bug exists at *any* path. Punting NG1 sidesteps the location-correctness question.

**Suggested fix:** either
(a) Promote the cross-workspace path correctness to an in-scope goal (G5: "state file is written under work_unit.project's `.gid/`, not caller's `.gid/`"), with a separate §3 component, OR
(b) Provide a forward reference to the issue/design that *does* address it (open a follow-up ISS-NNN now and cite its number in NG1 instead of "out of scope").

As written, NG1 silently drops two acceptance criteria from the parent issue, which is exactly the simplification anti-pattern Phase 8 flags.

---

## FINDING-8 🟡 Important — Auto-apply timer (issue acceptance criterion #5) not addressed in design

**Section:** §1.1 Goals (gap), §3 Components (gap)
**Check:** #17 (goals coverage), #35 (purpose alignment)

Issue acceptance criterion: *"Auto-apply timer does not fire if no review file exists. Timer should re-verify artifact exists when it fires."*

The design has G1 (verify at event-emission time) but no goal/component covering re-verification at *timer-fire* time. These are different moments: a review file could be written, then deleted/moved before the auto-apply timer fires 3 minutes later. The original issue's evidence is exactly this class of failure ("3-minute auto-apply timer would 'apply' findings that were never written").

**Suggested fix:** add G5 + §3.4 component covering the auto-apply timer's pre-fire check. Search the codebase for "auto_apply" / "auto-apply" / "approval timer" to find the relevant handler, and require it to call `verify_artifacts_or_fail`-equivalent before applying. If §3.1's gate is sufficient (because the apply would re-read the file and fail naturally), state that explicitly with a citation to the apply-handler code path.

---

## FINDING-9 🟢 Minor — §3.1 integration point: only two `SkillCompleted` construction sites cited, but there is at least one more

**Section:** §3.1 Integration point
**Check:** #29 (ground truth), #2 (references resolve)

Design says: *"after every `SkillCompleted` construction (lines 825 and 834 of `v2_executor.rs`)"*.

Verified by grep: at least three `RitualEvent::SkillCompleted` construction sites exist in v2_executor.rs (lines ~588, ~825, ~835 in the version I read; line numbers drift). The early one (~588) is the graph-phase NoOp short-circuit and constructs `SkillCompleted { artifacts: vec![] }` — vacuously safe under §3.1's behaviour matrix (empty artifacts → passthrough), but the design's "wrap every SkillCompleted construction" phrasing is incomplete.

**Suggested fix:** in §3.1 Integration point, replace "lines 825 and 834" with: *"every `RitualEvent::SkillCompleted` construction site in `run_skill` (currently three sites; line numbers drift, use grep). Empty-artifact constructions are vacuously safe but should still be wrapped for symmetry and to prevent future regressions."* Better: factor the wrap into a single egress point at the end of `run_skill` so the integration is one line, not three.

---

## FINDING-10 🟢 Minor — `path` resolution rule for absolute artifact paths is inconsistent with stated convention

**Section:** §3.1 Signature doc-comment vs §6 OQ2
**Check:** #4 (consistent naming/rules)

§3.1 says: *"Relative paths are joined to `project_root` before stat. Symlinks are followed."*

§6 OQ2 says: *"absolute paths are stat'd as-is; only relative paths are joined. This matches the existing `artifact_strings` convention in `v2_executor.rs:1769`."* — but presents it as an open question first, then closes it.

These are consistent on inspection but the design reads as if §6 is opening a question that §3.1 already answered. This is a minor doc-quality issue.

**Suggested fix:** delete OQ2 from §6 (it's resolved) and inline its single sentence into §3.1's signature doc-comment as a citation: *"…joined to `project_root` (matches `artifact_strings` convention at v2_executor.rs:1769)."*

---

## FINDING-11 🟢 Minor — Verification plan §8 step 4 references a path outside this repo

**Section:** §8 Verification Plan
**Check:** #24 (migration path), #25 (testability)

§8 step 4 says rustclaw integration tests at `/Users/potato/rustclaw/src/ritual_integration_tests.rs` must still pass. This is an external repo. Design should specify:
- Who runs this verification (gid-rs CI cannot reach into rustclaw).
- What the rollback is if rustclaw integration breaks.
- Whether this is a hard gate or advisory.

**Suggested fix:** rephrase as: *"After merge into rustclaw's gid-core dependency, run the rustclaw ritual integration tests as a post-merge smoke test. If they break, file a follow-up issue against rustclaw rather than reverting gid-core (the disk-truth gate is the correct behaviour; rustclaw fixtures may need to stop relying on phantom-state being silently ignored)."*

---

<!-- FINDINGS -->

## Applied

(None — awaiting human approval before apply phase.)
