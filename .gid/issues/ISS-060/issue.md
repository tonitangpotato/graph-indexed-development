---
id: "ISS-060"
title: "Commit ↔ issue/task linkage: extract ISS-NNN from commit messages and wire into graph"
status: open
priority: P2
severity: low
created: 2026-04-28
reporter: potato (via rustclaw retrospective)
labels: [git, graph, traceability]
relates_to: [ISS-058, ISS-059]
---

# ISS-060: Commit ↔ issue/task linkage

## Problem

When work closes an issue, the commit message conventionally references the issue ID:

```
docs(retrieval): RUN-0002 LoCoMo conv-26 + close ISS-060 as superseded-by-ISS-063
feat(retrieval): implement downgrade-to-fallback contract (ISS-063)
```

But this linkage lives **only in `git log` text**. The graph doesn't know which commits relate to which nodes. So:

- Can't query "show me every commit that touched ISS-063".
- Can't detect "ISS-NNN closed in artifact but no commit references it" (a common drift mode).
- Can't auto-update artifact frontmatter `commits:` field when commits land.
- Can't render "node history" — when did this issue start, get touched, get closed.

## Proposed solution

### Stage 1 — Extraction (read-only, no graph mutation)

`gid commits scan` walks `git log` (since last scan checkpoint), parses each commit message for `ISS-NNN` / `iss-NNN` patterns (regex configurable in `.gid/config.yml`), and emits:

```json
[
  {"sha": "35435b9", "subject": "feat(retrieval): ...", "issues": ["ISS-063"], "ts": "..."},
  {"sha": "760b1d2", "subject": "docs(retrieval): ...", "issues": ["ISS-060", "ISS-063"], "ts": "..."}
]
```

Stored in `.gid/runtime/commit_index.json` (or a `commits` table in `graph.db`).

### Stage 2 — Graph integration

For each commit ↔ issue link:

- Add edge `commit:<sha> --[touches]--> ISS-NNN` (commit becomes a graph node of kind `commit`).
- Or: append to an `issue.commits` field on the issue node (lighter weight, no commit nodes).
- Choice depends on whether we want to query *between* commits (then nodes) or just per-issue lists (then field).

**Recommendation: start with per-node `commits: [sha, sha, ...]` field** (simpler, covers 90% of queries). Add commit nodes later if cross-commit queries become valuable.

### Stage 3 — Drift checks (consumed by ISS-059)

Once Stage 1+2 land, `gid_validate --check-drift` can add:

- Artifact `status: resolved` but no commit references the ID → flag `unrecorded-resolution`.
- Artifact `closed: <date>` but most recent commit referencing it is older → flag `stale-closure`.
- Commit message references `ISS-NNN` but no such artifact/node exists → flag `dangling-commit-ref`.

### Stage 4 — Bidirectional update (optional, deferred)

Artifact frontmatter gains a `commits:` field that auto-updates from the commit index. Eliminates manual maintenance of `resolved_by: <sha>` strings.

## API sketch

```bash
gid commits scan                          # incremental scan since last checkpoint
gid commits scan --full                   # full re-scan
gid commits show ISS-063                  # list commits touching ISS-063
gid commits orphans                       # commits referencing missing IDs
```

## Configurable patterns

`.gid/config.yml`:

```yaml
commit_link:
  patterns:
    - "ISS-(\\d+)"           # standard
    - "iss-(\\d+)"           # legacy lowercase
    - "fixes #(\\d+)"        # GitHub-style (maps to ISS-NNN if number matches)
  scan_branches: [main, master]
```

## Acceptance criteria

- [ ] `gid commits scan` extracts ISS-NNN refs from `git log`, stores incremental index.
- [ ] Index includes sha, subject, timestamp, author, referenced IDs.
- [ ] `gid commits show <id>` lists all commits per issue, newest first.
- [ ] Issue artifact frontmatter optional `commits: [sha, ...]` field; populated by `--update-artifacts`.
- [ ] Graph integration: per-node `commits` field on issue/task nodes (Stage 2 lightweight option).
- [ ] Drift checks per Stage 3 wired into `gid_validate --check-drift` (ISS-059).
- [ ] Tests: fixture repo with 3-commit chain referencing 2 issues; scan, show, orphan detection.
- [ ] Handles squash-merges and rebases (commit shas change but messages persist).

## Why P2

- ISS-058 (doc pointer) and ISS-059 (drift detection) are higher value — they catch real silent failures.
- Commit linkage is mostly a query-convenience win; today `git log --grep "ISS-NNN"` mostly works.
- Worth doing once 058+059 land, because then drift checks become genuinely useful.

## Out of scope

- GitHub/GitLab webhook integration (auto-link PRs to issues) — separate issue if/when needed.
- Multi-repo commit indexing — single-repo for v1.

## Context

Same retrospective as ISS-058 / ISS-059. Filed because the close-issue checklist (rustclaw skill `sync-graph-on-task-complete`) currently requires the human/LLM to *manually* ensure commit messages contain ISS-NNN. Tooling can verify this automatically.
