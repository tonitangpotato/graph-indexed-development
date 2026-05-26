# HANDOFF: ISS-063 v4 design rewrite

> Written 2026-04-29 by previous RustClaw session before context exhaustion + restart.
> Next session: read this file FIRST, then proceed to v4. Do NOT re-explore unless something below seems wrong.

## 1. Where things stand

- **Issue:** `gid-rs/.gid/issues/ISS-063/issue.md` — ritual phantom-state root fix.
- **v1 design:** `design-v1.md` — too narrow (symptom-level patch).
- **v2 design:** `design-v2.md` — over-corrected; review-r2 caught 4 Critical findings about inventing parallel architecture (RitualStateStore, PathResolver, custom RitualState) that duplicated existing components.
- **v3 design:** `design.md` (current canonical) — written this session aiming to reuse existing components. **REJECTED by self-review r3.**
- **r3 review:** `reviews/design-r3.md` — 5 Critical + 3 Important findings. **READ THIS FIRST after this handoff.**

## 2. Why v3 failed (the meta-lesson)

v3's approach was right — reuse `RitualHooks::persist_state`, `WorkUnitResolver`, existing `RitualState`, etc. — but the **code references inside v3 are partially fabricated**. I (previous session) wrote the design without reading enough of the actual code, then reasoned from imagined types. Same class of bug r2 caught in v2, just shifted from "invented architecture" to "invented field shapes".

Specific hallucinations in v3 (all confirmed wrong by reading source):
- `LoadedSkill.frontmatter` — does not exist; `LoadedSkill` only has `prompt` + `file_policy`.
- `SkillDefinition` — does not exist as a type name.
- `RitualEvent::SkillCompleted { skill, duration }` — actual shape is `{ phase, artifacts: Vec<String>, ... }`.
- `RitualEvent::SkillFailed { skill, reason: String }` — actual shape is `{ phase, error, reason: Option<SkillFailureReason> }` where `SkillFailureReason` is an **enum**.
- `state.target_root: PathBuf` — likely `Option<String>` (verify in source). v3 calls `.join()`, `.display()` on it; won't compile.
- Pre-Start failure routing via `?` (return Err) breaks the existing "failure routes through events → state machine → Escalated" pattern (see `run_ritual` workspace-resolve flow at v2_executor.rs ~2209).

**Lesson:** Phase 7 (Existing Code Alignment) cannot be done from memory. Every type name, field name, function signature in v4 must be backed by a freshly-read source line.

## 3. v4 strategy (recommended)

**Do NOT rewrite from scratch.** v3's high-level architecture is sound:
1. Add `expected_artifacts` to skill frontmatter.
2. Add `PhaseArtifactContract` as new value type.
3. Verify in `run_skill` between existing snapshot/claim and event emit.
4. Pre-Start `persist_state` gate in `run_ritual`.
5. Default-impl hook for embedder re-verify.

What v4 must do:
- Keep §1, §2 of v3 (Overview, Architecture) — those parts are mostly OK.
- **Rewrite §3.1, §3.2, §3.3, §3.4** with correct types/fields, verified line-by-line against source.
- Address r3 FINDING-5 (architectural consistency for pre-Start failure): either justify breaking the event-routing pattern, or route the failure through state machine.
- Address r3 FINDING-6 (opt-in is a shortcut): bundle the 3 review-skill migrations (`review-design`, `review-requirements`, `review-tasks`) into Phase B, not Phase E. Otherwise ISS-063 closure does not close the user-visible bug.
- Address r3 FINDING-7: extend existing `SkillFailureReason` enum with `ContractViolated { kind, expected, offending }` variant; do not use free-form strings.
- Rewrite §5 test snippets against verified APIs (RitualOutcome, RitualHooks, NoopHooks, etc.).

## 4. Required reads before writing v4 (in this order)

Read fully, do not skim:

1. `.gid/issues/ISS-063/issue.md` — acceptance criteria.
2. `.gid/issues/ISS-063/reviews/design-r3.md` — 8 findings, especially F1-F5.
3. `.gid/issues/ISS-063/design.md` — v3, to see what's right vs wrong.
4. `crates/gid-core/src/ritual/skill_loader.rs` — full file (~290 lines). Note `LoadedSkill` shape (line 58), `SkillFrontmatter` private (line 50), `parse_skill_content` (line 165 area).
5. `crates/gid-core/src/ritual/hooks.rs` — `RitualHooks` trait, `NoopHooks::persist_state` (~line 255 has the real atomic-write impl).
6. `crates/gid-core/src/ritual/v2_executor.rs` lines:
   - 250-260: trait forwarding for resolve_workspace
   - 770-852: snapshot vs claim branches in run_skill (where contract verify must integrate)
   - 2191-2300: `run_ritual` Step 1/2/3 structure (where pre-Start gate goes)
7. `crates/gid-core/src/ritual/state_machine.rs` lines:
   - 1196-1213: (Reviewing, SkillCompleted) arm — confirms "Auto-applying ... 3 minutes" notification + WaitingApproval transition + SaveState action. v3's reference here was correct.
8. **Find `RitualEvent` and `SkillFailureReason` enum definitions** — grep `enum RitualEvent` and `enum SkillFailureReason` in `crates/gid-core/src/ritual/`. Read them. Note exact field shapes. **This is non-optional.**
9. **Find `RitualState` struct definition** — grep `pub struct RitualState`. Note exact type of `target_root`, `work_unit`, `skill_history`. Note whether `SkillHistoryEntry` exists and its current fields.

That's ~9 files / sections. Budget ~10 read_file/exec calls. After this, write v4 in the same incremental skeleton-then-fill pattern v3 used.

## 5. Decisions still pending (ask potato)

- **r3 FINDING-6 resolution:** opt-in vs mandatory migration of the 3 review skills in Phase B?
  - My recommendation: bundle into Phase B. Otherwise ISS-063 closure is hollow.
  - But this expands Phase B's scope ~3 frontmatter edits + their integration tests.
- **r3 FINDING-5 resolution:** pre-Start failure → return Err vs emit event?
  - My recommendation: return Err. The state machine can't represent pre-Initial failures cleanly. The "ritual exists" ground-truth contract justifies a different shape than runtime-phase failures. But document this trade-off explicitly in §1.5.

## 6. What NOT to do

- Do not spawn sub-agent for v4 review. Phase 7 needs ~5 source files; sub-agent at 60 iter ran out before writing a single FINDING (this session, just now). Main agent fresh-session is the right tool.
- Do not retry the same delegation pattern that failed. Hard rule (AGENTS.md ISS-010).
- Do not write design fields/types from memory. Every reference verified against source.
- Do not delete v3 (`design.md`); write v4 to `design-v4.md` first, only swap to `design.md` after potato approves.

## 7. Token budget for v4 session

- v3 was 748 lines, took ~3 large `edit_file` calls + 1 skeleton write.
- v4 should be similar size; aim for skeleton + 4-5 fills.
- Verification reads (step 4): ~10 tool calls.
- Self-review (Phase 7+8 minimum): ~5 tool calls.
- Total budget: ~25 tool calls. Should fit easily in fresh session.

## 8. Conversation context potato may want to know

- potato told me "你决定吧" twice this session. I chose to (a) spawn r3 sub-agent (failed at iter budget), (b) do r3 myself. Both decisions documented in r3.md.
- We are in autopilot-style flow. potato is approving high-level direction; I am driving execution.
- Today's daily log entries should reflect: v3 written, sub-agent r3 failed, self-r3 found 5 Critical, restarting for v4.
