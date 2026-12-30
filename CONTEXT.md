<!-- repo-guides template context v5 @5.13.0 -->
# CONTEXT

Entry point for all documentation. Root-level files (`README.md`, `CHANGELOG.md`, `LICENSE`)
stay here; everything else lives under `docs/`. CI (`.github/workflows/ci.yml`) runs fmt, clippy
and tests with `-D warnings` for the default and `--no-default-features` builds on Linux and Windows (macOS paused 2026-12-27: no free GitHub runners).

Guide: repo-guides 5.13.0
Profile: dev
VCS: git

| Folder | Holds | Canonical? | Lifecycle |
|---|---|---|---|
| [`docs/reference/`](docs/reference/README.md) | Current behavior: glossary, per-subsystem contracts | Yes — the only source of truth | Kept in sync with the code |
| [`docs/adr/`](docs/adr/README.md) | Decisions that were expensive to reach and would be expensive to reverse | No — historical | Never edited; superseded by a new ADR |
| [`docs/spec/`](docs/spec/README.md) | Design records written before implementation | No — historical | Frozen once approved; only `Status:` changes |
| [`docs/plan/`](docs/plan/README.md) | Task-by-task implementation plans derived from a spec | No — historical | Frozen once shipped; only `Status:` changes |
| [`docs/plan/BACKLOG.md`](docs/plan/BACKLOG.md) | The one living tracker of open work, pending verification, external blockers, and watched items | No — live state | Never frozen while anything is open |
| [`docs/debug/`](docs/debug/README.md) | Handoff notes from investigations, with repro scripts | No — historical | Frozen once resolved; only `Status:` changes |
| [`docs/audit/`](docs/audit/README.md) | Point-in-time sweeps for bugs, dead code, inconsistency, plus assessment / verification runs | No — historical | Frozen once findings are addressed; only `Status:` changes |
| [`docs/note/`](docs/note/README.md) | Lessons that may hold in other projects, and the harvest scan point | No | A lesson keeps its number; only its state changes |
| `docs/tmp/` | Scratch; agent probes in gitignored `<agent>-scratch/YYYY-MM-DD-<slug>/` task directories | No | Swept at each release: tracked stale files into `tmp/archive/YYYY-MM.tar.gz`, untracked ones to the OS trash |

## Reading order

1. [`docs/reference/glossary.md`](docs/reference/glossary.md) — the vocabulary every other file uses.
2. [`docs/reference/README.md`](docs/reference/README.md) — the subsystem map.
3. [`docs/adr/README.md`](docs/adr/README.md) — why the shape is what it is.
4. `CHANGELOG.md`: the three most recent `### YYYY-MM-DD` days, then
   [`docs/plan/BACKLOG.md`](docs/plan/BACKLOG.md) above `## Done`. Older series:
   [`docs/reference/changelog/`](docs/reference/changelog/README.md).
