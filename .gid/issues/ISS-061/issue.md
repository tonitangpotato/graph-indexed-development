---
id: ISS-061
title: "Validator false-positive: case-sensitive node lookup flags valid edges as 'missing node'"
kind: issue
status: todo
priority: P2
labels: [validator, sqlite, case-sensitivity, false-positive]
created: 2026-04-28
component: gid-core (validator)
severity: low
---

# ISS-061: Validator false-positive on case-mismatched edge endpoints

## Symptom

`gid validate` reports `Missing node 'X' referenced by edge X → Y` even when node `X` **does exist** in the `nodes` table and the edge row's foreign keys are valid. The reported "missing" id and the actual stored id differ only in **case**.

## Concrete reproduction

In `engram/.gid/graph.db` (2026-04-28):

- Node row exists: `SELECT id FROM nodes WHERE lower(id)='iss-059';` → returns `iss-059` (lowercase, the actual stored value)
- Edge rows exist:
  ```
  iss-059 | ISS-049 | relates_to
  iss-059 | ISS-056 | relates_to
  ```
  Both `from_node` values are literally `'iss-059'` (lowercase). Inserts succeeded — the SQLite FK constraint `from_node TEXT NOT NULL REFERENCES nodes(id)` accepted them, which means SQLite found the parent row.
- `gid validate` reports:
  ```
  Missing node 'iss-059' referenced by edge iss-059 → ISS-049
  Missing node 'iss-059' referenced by edge iss-059 → ISS-056
  ```

So: the FK constraint sees the node, but the validator's own lookup does not.

## Suspected root cause

The validator likely loads node ids into an in-memory `HashSet<String>` (or similar) and then checks each edge endpoint against that set. If anywhere in the load/query path there is a transformation that diverges from the literal stored id — most likely **case folding on one side but not the other** — the membership check fails for ids that contain mixed case.

Hypotheses (in order of likelihood):

1. **Validator query uses `COLLATE NOCASE` or `lower()`** when loading node ids, and stores the lowercase form, but compares against the **raw** edge endpoint string (which here is also `'iss-059'`, so this hypothesis would NOT reproduce — possibly ruled out).
2. **Validator query loads node ids verbatim**, but constructs the lookup set after some normalization (e.g. `.to_uppercase()` to match an "ISS-NNN canonical form" assumption), so `iss-059` becomes `ISS-059` in the set, then the literal edge endpoint `'iss-059'` is not found.
3. **SQLite's column type** is `TEXT STRICT`, but a query path using `BINARY` collation differs from another path using `NOCASE` — unlikely given the schema doesn't declare NOCASE, but worth checking.

Hypothesis (2) fits the observed asymmetry: the validator probably assumes issue ids are uppercase (`ISS-NNN`) and normalizes during load, but the edge-side check uses the raw string.

## How to investigate

1. Find the validator entry point in `gid-core` (likely `crates/gid-core/src/validate.rs` or `crates/gid-core/src/validator/`).
2. Look for the node-id loading step — confirm whether it applies any case transformation (`.to_uppercase()`, `.to_lowercase()`, `COLLATE NOCASE`).
3. Look for the edge-endpoint check — confirm the comparison is byte-exact against the loaded set.
4. If the asymmetry is confirmed: decide on the canonical fix (see below).

## Proposed fix

Two viable options, pick one:

**Option A — Preserve case everywhere (recommended).**
Make the validator's node-id load and edge-endpoint check both use the literal stored bytes. No case transformations anywhere. This matches SQLite's default `BINARY` collation and the principle of least surprise: ids are opaque strings, the validator should not assume any naming convention.

**Option B — Normalize everywhere.**
Apply the same case transformation on both sides (e.g. `.to_lowercase()` on the loaded set AND on the edge endpoint before checking). This makes ids effectively case-insensitive for validation purposes, but introduces a footgun: two nodes that differ only in case would be reported as duplicates, even though SQLite considers them distinct.

**Option A is correct.** Ids should be opaque. If a project wants case-insensitive ids, that's an enforcement layer above the validator, not inside it.

## Related — graph hygiene gap

This issue is also a sign that **mixed-case ids in a single graph are a real source of confusion**. In `engram/.gid/graph.db` we currently have `ISS-NNN` and `iss-NNN` coexisting, which is a downstream consequence of two different backfill passes using different conventions. That's a separate cleanup (could file a follow-up: "normalize all engram issue-tracker node ids to uppercase ISS-NNN"), but not part of this issue — fixing the validator must NOT silently paper over that cleanup.

## Acceptance criteria

- [ ] Reproduce the false positive with a minimal test case (insert one node `iss-test`, one edge `iss-test → ISS-other` where `ISS-other` exists, run validator, observe the false "missing node" warning).
- [ ] Add a regression test in `gid-core` that builds a graph with mixed-case ids and asserts validator output contains zero false-positive "missing node" warnings.
- [ ] Apply Option A (byte-exact comparison everywhere in validator).
- [ ] Re-run validator on `engram/.gid/graph.db` and confirm the two `iss-059`-related warnings disappear (the other dangling refs in that graph — `ISS-047`, `ISS-046`, `iss-044`, `iss-049` — are real bugs and should remain reported).

## Impact

**Low severity, but high friction.** False positives degrade trust in `gid validate`. Once an agent learns "validator warnings might be wrong", real warnings start getting ignored. The validator must be reliable to be useful.
