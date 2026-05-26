---
id: ISS-065
title: "Frontmatter list-scan fails entire short-ref resolution if any single issue has parser edge case"
status: todo
priority: P1
filed: 2026-04-29
filed_by: rustclaw
labels: artifact, parser, dx
---

# Frontmatter list-scan fails entire short-ref resolution if any single issue has parser edge case

## Symptom

`gid_artifact_show` / `gid_artifact_relate` / `gid_artifact_refs` (and likely any other tool that resolves a short-ref like `ISS-072`) fails with errors like:

```
listing artifacts to resolve short ref 'ISS-072':
  artifact error: malformed frontmatter at line 2: mapping values are not allowed in this context at line 2 column 26
```

The error message points at "line 2 column 26" but **does not name the offending file**. The user has no way to locate which artifact triggered the failure.

Worse: a single bad artifact poisons short-ref resolution for **every** artifact in the project, even healthy ones. The target artifact (`ISS-072` in the example) is itself fine — the listing scan died on a different file.

## Reproduction (engram project, 2026-04-29)

```bash
# Pick any healthy issue with valid frontmatter
gid_artifact_show --project engram --ref ISS-068
# → fails with same error, even though ISS-068's frontmatter is clean
```

The actual offenders in engram were:
- `.gid/issues/ISS-062/issue.md` — `title: 'Strengthen retrieval observability: distinguish ...'` (single-quoted, internal colon)
- `.gid/issues/ISS-066/issue.md` — `title: "SqliteGraphStore::get_topic uses self.namespace, ..."` (double-quoted, internal colon)

Both are **valid YAML** (Python `yaml.safe_load` accepts them) but the gid-rs frontmatter parser rejects them.

Workaround: pass the full path instead of the short ref:
```bash
gid_artifact_show --ref .gid/issues/ISS-072/issue.md  # works
```

## Root Cause Hypothesis

Two distinct problems compounding:

1. **Parser is too strict for the `title:` field.** When the value contains an internal `:`, the parser apparently re-interprets the second `:` as a mapping separator instead of respecting the quote context. Standard YAML libraries (PyYAML, serde_yaml) handle this correctly.

2. **List-scan has no per-file isolation.** Resolving a short ref requires enumerating all artifacts and reading their frontmatter to match by `id:`. If any single file's parse fails, the whole listing fails — even when the target file itself is fine.

## Acceptance Criteria

- [ ] **GOAL-1:** Frontmatter parser accepts quoted YAML strings containing `:` (matches `serde_yaml` / PyYAML semantics for both single- and double-quoted scalars).
- [ ] **GOAL-2:** Short-ref resolution isolates per-file parse failures: a single malformed artifact must not block resolution of other artifacts. Skip + warn, don't fail.
- [ ] **GOAL-3:** Parser errors include the offending **filename** (not just `line N column M`). Currently the user has to grep manually.
- [ ] **GOAL-4:** Add regression tests covering:
  - Title with colon, single-quoted
  - Title with colon, double-quoted
  - Title with colon, unquoted (should be a clear error pointing at the right file)
  - Mixed scenario: one bad file + one good file in same dir → good file still resolvable

## Impact

- Blocks artifact tooling whenever any project has even one off-spec frontmatter
- Forces full-path workaround, defeating the point of short-ref ergonomics
- The "line 2 column 26" with no filename is the worst kind of error message — looks like the target file is broken when it isn't

## Notes

Discovered while wiring engram ISS-070 / ISS-072 / ISS-073 dependencies on 2026-04-29. Spent ~10 tool calls hunting for "line 2 column 26" before realizing it was referring to a sibling file, not the target.
