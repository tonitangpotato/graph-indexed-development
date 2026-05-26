---
id: "ISS-058"
title: "Add `doc_path` field on graph nodes — explicit pointer to canonical artifact"
status: open
priority: P1
severity: medium
created: 2026-04-28
reporter: potato (via rustclaw retrospective)
labels: [schema, graph, artifacts]
relates_to: [ISS-028, ISS-059, ISS-060]
---

# ISS-058: Add `doc_path` field on graph nodes

## Problem

Graph nodes have no structured pointer to their canonical artifact. Today the linkage is convention-only:

- `ISS-063` node → assumed to live at `.gid/issues/ISS-063/issue.md`
- `feat-foo` node → assumed to live at `.gid/features/foo/`
- design / review / requirements nodes → all convention-based

Convention works but has costs:

1. **Not visible in graph reads.** `gid_read` / `gid_tasks` show node IDs without doc location — every consumer (LLM, sub-agent, human) has to know the convention.
2. **No escape hatch** for docs in non-standard locations (external wiki, cross-project reference, legacy paths).
3. **Drift detection (ISS-059) needs structural lookup**, not regex-derived paths.
4. **Today the SQLite backend silently drops** `metadata={"issue_doc": ...}` passed to `gid_add_task` — there's no column for it. A few legacy yml-era nodes still show `metadata.issue_doc` when read, which is misleading (the field isn't actually persisted in db).

## Proposed solution

Add **one column** to the `nodes` table:

```sql
ALTER TABLE nodes ADD COLUMN doc_path TEXT;
-- relative to project root, e.g. ".gid/issues/ISS-063/issue.md"
```

That's it. No `doc_anchor`, no `metadata` JSON, no `documented_in` edges. Single explicit field.

### Behavior

1. **Explicit when set.** `gid_add_task(doc_path=...)`, `gid_add_feature(doc_path=...)` etc. accept and persist it.
2. **Auto-set on artifact creation.** `gid_artifact_new` creates/updates the matching node and populates `doc_path`.
3. **Convention as fallback for display.** `gid_read` / `gid_tasks` output:
   - If `doc_path` set → show it as-is.
   - If not set → derive from convention by node_type+id, show as `doc: <path> (inferred)`.
   This keeps existing nodes useful without forcing a back-fill.
4. **Validation.** `gid_validate`: if `doc_path` is set, file must exist (else flag `dangling-doc-pointer`).

### Convention table (used for inference, also as default for back-fill)

| node_type | id pattern | inferred doc_path |
|---|---|---|
| issue | `ISS-NNN` | `.gid/issues/ISS-NNN/issue.md` |
| feature | `feat-<slug>` or `<slug>` | `.gid/features/<slug>/` |
| design | `design-<slug>` | `.gid/features/<slug>/design.md` |
| requirements | `req-<slug>` | `.gid/features/<slug>/requirements.md` |
| review | `review-<feature>-<type>-rN` | `.gid/features/<feature>/reviews/<type>-rN.md` |
| task | (parent feature/issue) | parent's `doc_path` |

## Acceptance criteria

- [ ] Schema migration adds `doc_path TEXT` to `nodes` table; existing DBs migrated without data loss.
- [ ] `gid_add_task` / `gid_add_feature` / etc. accept `doc_path` parameter, persist to db.
- [ ] `gid_artifact_new` for issue/feature creates or updates corresponding node with `doc_path` set.
- [ ] `gid_read` / `gid_tasks` output includes `doc` field; shows explicit value or `<inferred>` per convention.
- [ ] `gid_validate` flags nodes whose `doc_path` is set but file missing.
- [ ] One-shot back-fill command: `gid migrate doc-paths` populates `doc_path` on existing nodes per convention table, only when the inferred file actually exists (no dangling pointers introduced).
- [ ] Tests: schema round-trip; back-fill on fixture project; explicit set overrides convention; validate catches missing file.

## Out of scope

- `doc_anchor` (design-section pointers like `#3.4`) — separate issue if/when needed.
- `metadata` JSON column — explicitly not adding; if a 3rd structured field appears later, revisit then.
- `documented_in` edges — rejected, single column is simpler.
- Auto-update `doc_path` on `git mv` of the file — out of scope; gid doesn't watch git.
- Drift detection between artifact and node → **ISS-059**.
- Commit ↔ issue linkage → **ISS-060**.

## Context

Filed after rustclaw session 2026-04-28 where closing engram ISS-063 + filing ISS-064 left the graph and central ledger out of sync because there was no structured "this node ↔ this doc" link to validate against. The skill `skills/sync-graph-on-task-complete/` (rustclaw 2026-04-28) is the stop-gap; this issue + ISS-059 are the root fix. **Skill should be deleted once ISS-058 + ISS-059 ship** — sunset condition recorded in skill SKILL.md.

Sibling to engram ISS-028 (yml↔db backend drift) but at the artifact↔node layer.
