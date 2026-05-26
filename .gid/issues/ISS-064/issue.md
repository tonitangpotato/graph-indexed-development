---
id: ISS-064
title: start_ritual on issue-kind work_unit returns "paused" but writes no state file (zombie ritual)
status: open
priority: P1
labels: [ritual, bug, state-persistence, rustclaw-integration]
created: 2026-04-29
reporter: rustclaw
related_issues: [ISS-052]
---

# ISS-064: zombie ritual on issue-kind work_unit

## Summary

`start_ritual` invoked with `work_unit.kind = "issue"` returns the
error string `"⏸️ Ritual paused — waiting for approval of requirements
review. Review findings are in .gid/reviews/."` but **no ritual state
file is created** in `~/rustclaw/.gid/runtime/rituals/`, and **no
review file** is created at the referenced (or any) path. The result
is a zombie ritual: it appears paused to the caller, but `/ritual
status` cannot see it, `/ritual approve` has no target, and the
caller is stuck.

## Reproduction (2026-04-29 ~19:00 UTC, RustClaw v0.1.0)

```
start_ritual(
  task: "Implement ISS-071: thread cognitive self_state into Affective plan inputs ...",
  work_unit: { kind: "issue", project: "engram", id: "ISS-071" }
)
→ Error: ⏸️ Ritual paused — waiting for approval of requirements review.
         Review findings are in `.gid/reviews/`.
         The user can approve via `/ritual approve all` or `/ritual skip`.
         You may continue implementing independently if the design is
         already clear.
```

Immediately after:

```
$ ls -lt /Users/potato/rustclaw/.gid/runtime/rituals/ | head
-rw-r--r--  1 potato  staff  3764 Apr 27 22:48 r-ee1533.json    ← latest
-rw-r--r--  1 potato  staff  4183 Apr 27 22:30 r-e196af.json
...
```

Latest ritual state file is **2 days old**. No new file was created
for the just-started ritual.

```
$ ls /Users/potato/clawd/projects/engram/.gid/reviews/
ls: .gid/reviews/: No such file or directory
```

The path referenced in the error message **does not exist** in the
target project. All review files in this project live at
`.gid/features/{feature}/reviews/` or `.gid/issues/{id}/reviews/` —
never at a top-level `.gid/reviews/`.

```
$ /ritual status
r-ee1533 — Done (Apr 27)
... (all rituals shown are Done or Cancelled, none in_progress)
```

Confirms the ritual was never registered with the runtime.

## Two failure modes (likely linked)

### Mode A — state file not written

The ritual transitioned far enough through phases to emit the
"paused waiting for review approval" message, but the JSON state file
in `.gid/runtime/rituals/` was never written. Either:

- a. State persistence is skipped on the path that emits the paused
     message
- b. State write throws and the error is silently swallowed before
     the paused message returns
- c. Ritual was rejected during validation but the rejection path
     reuses the paused-message string by mistake

### Mode B — wrong review path for issue-kind work_unit

The error refers to `.gid/reviews/`. Actual project layout has reviews
at `.gid/features/{name}/reviews/` (feature-kind) or
`.gid/issues/{id}/reviews/` (issue-kind). The hard-coded `.gid/reviews/`
suggests:

- a. The path string in the message is hard-coded and out of sync
     with Layout
- b. The review writer attempted to write to `.gid/reviews/`,
     which doesn't exist, and silently failed → no review file →
     subsequent state write also fails → Mode A symptom

## Why this matters

- Blocks any work routed through `/ritual` for issue-kind work_units.
  The user has to either bypass ritual gating manually or migrate
  to feature-kind work_units, both of which defeat ritual quality
  enforcement.
- Failed silently — no log, no state, no traceback in Telegram.
  Detected only because we noticed `/ritual status` didn't show
  the new ritual.
- Mirrors ISS-052's pattern (rustclaw bypassing gid-core executor) —
  may share root cause if rustclaw's `ritual_runner.rs` is taking
  the issue-kind path through a code branch that doesn't write state.

## Investigation hints

1. Check `gid-core/src/ritual/...` for issue-kind layout resolution.
   Does it know the `.gid/issues/{id}/reviews/` convention, or does it
   default to feature-style `.gid/features/{name}/reviews/` and
   silently fall back to `.gid/reviews/`?
2. Check `rustclaw/src/ritual_runner.rs` and `ritual_adapter.rs`
   for how issue-kind work_units are dispatched. ISS-052 fixed
   one bypass; there may be another for the issue-kind branch.
3. Check whether `start_ritual` returns the paused-message string
   before or after persisting state. If before — that's the bug.
4. Check whether `rustclaw` writes ritual state to its own
   `.gid/runtime/rituals/` regardless of `work_unit.project` — that
   would explain why no file appears under engram's runtime dir
   either (we didn't check engram's runtime dir specifically — see
   note below).

## Note on possible misreading

We checked `~/rustclaw/.gid/runtime/rituals/` (rustclaw workspace's
runtime dir) and `~/clawd/projects/engram/.gid/runtime/` (which has
no rituals/ subdir at all). It is possible the ritual state is
expected somewhere else entirely. If so, that itself is a bug — the
caller (this AI agent) followed standard inspection paths and found
nothing, which means the state is unfindable in practice even if it
exists somewhere.

## Acceptance

- `start_ritual` on `kind: issue` either:
  (a) succeeds, writes state to a discoverable path, returns paused
      with a *correct* path to the review file, OR
  (b) fails fast with a clear error if issue-kind isn't supported
      yet — no zombie state.
- The path printed in the paused message matches the actual layout
  (`.gid/issues/{id}/reviews/{type}-r{N}.md` for issue-kind).
- Regression test: `start_ritual` for issue-kind → state file exists
  AND review file exists at the path the error message references.
- Document either in gid-core or rustclaw which layer owns issue-kind
  ritual support, so future ISS-052-style "rustclaw bypassed gid-core"
  bugs are easier to catch.
