---
id: ISS-063
title: "Ritual phantom-state: start_ritual reports phase progress without writing any artifacts to disk"
status: open
priority: P1
filed: 2026-04-29
filed_by: rustclaw
relates_to:
  - ISS-062
labels: [ritual, artifact-propagation, silent-failure]
---

# Ritual phantom-state: start_ritual reports phase progress without writing any artifacts to disk

## Summary

When `start_ritual` is invoked from rustclaw against an external project (engram, ISS-068), the ritual runner reports phase progress (e.g. "Review complete (requirements round 1/2). Check .gid/reviews/ for findings. Auto-applying all findings in 3 minutes if no response.") but **no artifacts are written to disk anywhere**:

- No file under `engram/.gid/reviews/`
- No new feature dir under `engram/.gid/features/`
- No requirements-*.md, no design-*.md, no review-*.md
- No ritual state file under `engram/.gid/runtime/rituals/` (or `rustclaw/.gid/runtime/rituals/` — last entry there is from 2026-04-27)

The ritual claims to be "paused awaiting approval" of a review that **does not exist on disk**. The 3-minute auto-apply timer would then "apply" findings that were never written.

This is a silent failure — caller sees plausible progress messages but nothing real is happening.

## Repro

1. From rustclaw workspace, call:
   ```
   start_ritual(
     work_unit: { kind: "issue", project: "engram", id: "ISS-068" },
     task: "Fix ISS-068 ..."
   )
   ```
2. Tool returns: `⏸️ Ritual paused — waiting for approval of requirements review. Review findings are in .gid/reviews/.`
3. Followup chat message: `Review complete (requirements round 1/2). Check .gid/reviews/ for findings. Auto-applying all findings in 3 minutes if no response.`
4. Inspect filesystem:
   ```
   find /Users/potato/clawd/projects/engram/.gid -mmin -30 -type f
   # → empty
   ls /Users/potato/clawd/projects/engram/.gid/runtime/
   # → no such dir
   ls -lt /Users/potato/rustclaw/.gid/runtime/rituals/ | head
   # → last file 2026-04-27 (none from today)
   ```

## Five Whys (initial hypothesis — needs verification)

1. **Why** does the user see "Review complete" with no file? → Phase emits status message before / without persisting artifact.
2. **Why** isn't the artifact persisted? → Likely the sub-agent doing the review writes to a sandboxed/wrong path, or the writer is a no-op stub, or the LLM "completed" the phase without invoking the file-write tool at all.
3. **Why** did the LLM skip the file-write? → Possibly the phase prompt doesn't enforce a check ("did you write the file?") before declaring completion. Or the ToolScope writable list (`.gid/features/**`) wasn't honored because work_unit project resolution put the path somewhere else.
4. **Why** isn't the ritual state file written? → Suggests the ritual runner exited early or the state-persistence layer is conditionally skipped in this code path (cross-workspace external project case).
5. **Why** does the user-facing message lie? → The status message is generated from in-memory state, not from "did the file land on disk". No post-write verification gate.

Likely related to **ISS-062** (artifact path not propagated to sub-agent in cross-workspace ritual). When sub-agent receives no/wrong path, it either writes nothing or writes to a phantom location — and the runner doesn't notice.

## Acceptance criteria

- [ ] Ritual phase transitions verify that declared artifacts exist on disk before announcing completion. If a phase says "review written to X", file X must exist.
- [ ] If artifact write fails / is skipped, ritual MUST NOT advance phase. It should error loudly: "Phase X: expected artifact at <path> not found. Aborting."
- [ ] Ritual state file (`<project>/.gid/runtime/rituals/r-<id>.json`) is created at ritual start, before any phase runs. State file existence is the source of truth for "ritual is running".
- [ ] Cross-workspace ritual (rustclaw → engram) writes state file under the **target project's** `.gid/runtime/rituals/`, not the caller's.
- [ ] Auto-apply timer does not fire if no review file exists. Timer should re-verify artifact exists when it fires.
- [ ] Add an integration test: invoke `start_ritual` with a fake-failing sub-agent that returns success but writes nothing; assert ritual aborts with clear error, does not advance.

## Out of scope

- Fixing the underlying artifact-path-propagation bug (that's ISS-062).
- This issue is specifically about **detection**: making phantom-state impossible by enforcing on-disk verification at every phase transition.

## Workaround (current)

Don't use `start_ritual` for cross-workspace work until this lands. Edit code directly with the underlying skills (review-design, review-requirements) invoked manually via `spawn_specialist` with explicit `workspace` and pre-loaded files.

## Notes

Discovered while trying to fix engram ISS-068. Forced fallback to manual instrumentation pipeline because ritual was non-functional. See `/Users/potato/rustclaw/tasks/2026-04-29-engram-v03-status.md` for the broader v0.3 work this is blocking.
