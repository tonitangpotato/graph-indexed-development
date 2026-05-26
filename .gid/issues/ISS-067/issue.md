---
title: "List/short-ref resolution aborts on a single malformed frontmatter file (kills gid_artifact_show for the whole project)"
status: fixed
priority: P1
labels: [bug, artifact, frontmatter, parser, robustness]
created: 2026-04-30
fixed: 2026-04-30
reporter: rustclaw
relates_to: []
---

# Single malformed frontmatter aborts whole project's short-ref resolution

## Symptom

`gid_artifact_show` (and any tool that resolves a short ref like `ISS-080`) failed with:

```
listing artifacts to resolve short ref 'ISS-080':
  artifact error: malformed frontmatter at line 2: mapping values are not allowed in this context at line 2 column 26
```

The error referenced the wrong file — column 26 line 2 of the offender, not the requested artifact. Because short-ref resolution scans every artifact's frontmatter, a single bad parse anywhere killed resolution for all refs.

## Real root cause (not what I initially diagnosed)

Initial hypothesis: `serde_yaml` doesn't honour double-quoted strings. **Wrong.**

Real cause, two parts:

**Data**: `engram/.gid/issues/ISS-040/design.md` had an unquoted YAML scalar with embedded colons:

```yaml
---
issue: ISS-040
title: SqliteGraphStore<C: Borrow<Connection>> generic refactor — design
status: REVISED
...
---
```

That `<C: Borrow<X>>` is genuinely invalid YAML — unquoted scalars cannot contain `: ` because YAML treats it as a mapping separator. `serde_yaml` is correct to reject it.

**Code**: `ArtifactStore::list` called `Artifact::load_raw` for every `.md` file under `.gid/`, and bubbled any `MetadataError` straight up with `?`. One bad file → entire `list()` fatal → entire `resolve_ref` fatal → every `gid_artifact_show` / `gid_artifact_update` call against the project broken until someone hand-edits the offender.

`gid_artifact_list` *with* a `kind` filter happened to work because the filter is applied **before** `load_raw`, so a `design.md` was skipped when listing kind=`issue`. That made the bug look intermittent.

## Fix

**Behavioural fix (gid-rs `ArtifactStore::list`)**: tolerate per-file `MetadataError` by logging a `tracing::warn!` and skipping that artifact. Other errors (I/O, malformed `ArtifactId`) stay fatal — those signal structural problems with the `.gid/` tree, not a single bad file.

```rust
match Artifact::load_raw(&self.project_root, &id, kind) {
    Ok(artifact) => out.push(artifact),
    Err(ArtifactError::Metadata(meta_err)) => {
        tracing::warn!(
            "skipping artifact {} during listing: malformed metadata: {}",
            rel_str, meta_err
        );
    }
    Err(other) => return Err(other.into()),
}
```

This is the right boundary: a project-wide listing op cannot be hostage to a single editable markdown file's correctness.

**Data fix (engram)**: ISS-040/design.md `title:` quoted to make the YAML valid:

```yaml
title: "SqliteGraphStore<C: Borrow<Connection>> generic refactor — design"
```

## Tests

In `crates/gid-core/src/artifact/store.rs`:

- `list_skips_malformed_frontmatter_iss067` — sandbox with one malformed file (unquoted title with `<C: Borrow<X>>`) + one clean file. Asserts: `list(None)` succeeds, returns the clean file, omits the malformed one.
- `list_tolerates_double_quoted_colon_iss067` — sandbox with a quoted title containing `::`. Asserts: both files are listed (this case was always valid YAML; test guards against future regressions in the parser path).

In `crates/gid-core/src/artifact/metadata.rs`:

- `parse_frontmatter_double_quoted_colon_iss067` — direct unit test that `Metadata::parse` accepts double-quoted titles with `::`. (It always did; this pins it down.)

## Verification

- `cargo test -p gid-core --lib` → **715 passed / 0 failed**.
- `cargo test --workspace --lib` → **1411 passed / 0 failed**.
- After both fixes, `gid_artifact_show project=engram ref=ISS-080` works end-to-end.

## Lessons

1. **Don't trust the column number from a YAML parser to point at the offender.** It points at the parser's first stuck position, which may be lines later than the syntactic problem (the unquoted-colon error here surfaced in line 2's column 26 of design.md, which line numbers `---` and `issue: ISS-040` ahead of the actual offending `title:` line — the line/col reporting is approximate).
2. **A "stricter parser" hypothesis is the wrong frame** when the same parser succeeds on other files. The root question is "what's different about this file" → enumerate, don't theorise.
3. **One malformed user-editable file should never break a project-wide read API.** Guard listing/scanning operations against per-file failures by default; reserve hard failures for structural problems.

## Out-of-scope follow-ups

- Could add a `gid validate` subcommand that surfaces all malformed artifacts at once. Useful for migrations / repo audits. Not filing as separate issue yet — wait until someone hits the need.
- The frontmatter line/column error reporting is approximate. Could improve by tracking offsets per-line during YAML scanning, but `serde_yaml`'s upstream API limits how far we can go. Low priority.
