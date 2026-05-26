---
id: "ISS-059"
title: "Drift detection: gid_validate should check artifact ↔ graph-node ↔ central-ledger consistency"
status: open
priority: P1
severity: medium
created: 2026-04-28
reporter: potato (via rustclaw retrospective)
labels: [validation, drift, graph, artifacts]
depends_on: [ISS-058]
relates_to: [ISS-028, ISS-060]
---

# ISS-059: Drift detection — artifact ↔ graph-node ↔ central-ledger

## Problem

A piece of work today touches **three places** that must stay in sync:

1. **Artifact** — `.gid/issues/ISS-NNN/issue.md` (frontmatter: `status`, `resolved`, `resolved_by`, body).
2. **Graph node** — row in `.gid/graph.db` `nodes` table (status, edges, `doc_path` per ISS-058).
3. **Central ledger doc** — e.g. `.gid/docs/locomo-test-log.md`, design master doc, README references.

There is **no tooling that detects drift between the three**. Today drift is caught by humans reading carefully or by a downstream operation failing silently.

## Concrete drift instances we've already paid for

- **engram 2026-04-28**: closed ISS-063 in artifacts + commits but not in `.gid/graph.db`. Filed ISS-064 with full artifact but no graph node. Promoted RUN-0002 to issue folder but forgot the central ledger `locomo-test-log.md`.
- **engram ISS-028**: yml graph and sqlite graph silently diverged because `gid_extract --backend sqlite` only updated db.
- **engram ISS-060 / ISS-061**: artifact said `status: resolved` but graph node still `todo` for hours.

Every one of these was caught manually. None by tooling.

## Proposed solution: `gid validate --check-drift`

Extend `gid_validate` (already detects cycles, orphans, broken edges) with a new class of drift checks. Three layers:

### A. Artifact ↔ Node consistency

For every artifact under `.gid/issues/` and `.gid/features/`:

1. **Existence**: artifact frontmatter `id` → graph has a node with that ID. Mismatch → `missing-node`.
2. **Reverse**: graph node with `doc_path` set (per ISS-058) → file exists. Mismatch → `dangling-doc-pointer`.
3. **Status sync**: artifact `frontmatter.status` and node `status` map consistently:
   - `open` ↔ `todo`
   - `in_progress` ↔ `in_progress`
   - `resolved` / `closed` / `done` ↔ `done`
   - `blocked` ↔ `blocked`
   - `cancelled` / `wontfix` ↔ `cancelled`
   Divergence → `status-drift`.
4. **Relations sync**: artifact frontmatter `relates_to / depends_on / blocks / resolved_by / superseded_by` should match graph edges. Missing edges → `missing-edge`.

### B. Ledger consistency (project-configurable)

Projects declare central ledgers in `.gid/config.yml`:

```yaml
ledgers:
  - path: .gid/docs/locomo-test-log.md
    pattern: "^## RUN-(\\d{4})"
    triggers:
      - artifact_kind: issue
        when_status: [resolved, done]
        when_labels_any: [retrieval, locomo]
        # → artifact close should append/update an entry in this ledger
        require_reference: "ISS-{id}"   # ledger entry must contain this string
```

`gid validate --check-drift` flags: artifact closed but ledger has no entry referencing it (or last commit since artifact close didn't touch ledger) → `ledger-not-updated`.

### C. Commit ↔ artifact (delegated to ISS-060)

Once ISS-060 lands, drift checks gain:
- Artifact `status: resolved` but no commit references the ID → `unrecorded-resolution`.
- Commit message references `ISS-NNN` but no such artifact → `dangling-commit-ref`.

## API sketch

```bash
gid validate                              # existing: cycles/orphans/edges
gid validate --check-drift                # opt-in for now
gid validate --check-drift --strict       # exit non-zero on any drift
gid validate --fix-drift                  # auto-apply trivial fixes
```

Sub-agent tool form: `gid_validate(check_drift: true, fix: false)` returns structured drift report (per-finding category, severity, suggested fix).

### Auto-fixable

- `status-drift` — push artifact frontmatter status → node, or vice versa (with `--prefer artifact|node` flag, default: artifact wins, since markdown is human-edited).
- `missing-edge` — add edge from artifact frontmatter relations.
- `missing-node` (when artifact exists, node doesn't) — create node from artifact frontmatter.

### NOT auto-fixable (dry-run + diff only)

- `ledger-not-updated` — needs human authorship.
- `dangling-doc-pointer` — needs decision (delete pointer? Restore file?).
- `dangling-commit-ref` — needs human investigation.

## Acceptance criteria

- [ ] `gid_validate` gains `--check-drift` flag (off by default initially, on by default once stable).
- [ ] Detects all four artifact↔node drifts in (A); uses `doc_path` from ISS-058 as primary lookup, falls back to ID convention.
- [ ] Detects ledger-not-updated drift per (B), driven by `.gid/config.yml` declarations.
- [ ] Drift report: structured (category / severity / suggested fix), human-readable summary.
- [ ] `--fix-drift` handles status-sync, missing-edge, missing-node; everything else dry-runs with diff.
- [ ] `--strict` exits non-zero on any drift (for CI use).
- [ ] Tests: fixture project with each drift type; verify detection + auto-fix correctness; verify `--strict` exit code.
- [ ] Documented in gid CLI help + `.gid/config.yml` schema reference.

## Why ISS-058 first

ISS-058's explicit `doc_path` field makes drift checks structural lookups instead of regex inference. Without it, drift detection has to fuzzy-match IDs across artifact frontmatter and node IDs — doable but brittle, and it can't catch nodes that intentionally point to non-convention paths.

## Out of scope

- Auto-update artifact frontmatter when graph node changes (and vice versa) → considered as follow-up; for now drift detection + manual `--fix-drift` is enough.
- Cross-project drift (engram artifact references rustclaw issue) → future, after intra-project version is stable.
- Real-time drift watching (file-system events) → out of scope; on-demand `gid validate` is enough.

## Context

Engineering counterpart to `skills/sync-graph-on-task-complete/` (rustclaw 2026-04-28). The skill is a stop-gap that relies on the LLM remembering to run a checklist; this issue is the root fix where gid itself enforces the invariant. **Skill should be deleted once ISS-058 + ISS-059 ship** — sunset condition recorded in skill SKILL.md.
