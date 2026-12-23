# Audits

Point-in-time sweeps for bugs, dead code, and inconsistency. Every file here is a historical
record: frozen once findings are addressed, dated by when it was written, never rewritten.
Current behavior lives in [`../reference/`](../reference/README.md).

## In progress

| Date | Document | Status |
|---|---|---|
| 2026-12-23 | [2026-12-23-code-audit.md](2026-12-23-code-audit.md) | In progress |

## Landed

| Date | Document | Status |
|---|---|---|
| 2026-05-21 | [2026-05-21-tui-audit.md](2026-05-21-tui-audit.md) | Resolved (2026-06-03) |
| 2026-05-21 | [2026-05-21-cli-analysis.md](2026-05-21-cli-analysis.md) | Resolved (2026-06-03) |
| 2026-05-21 | [2026-05-21-codebase-analysis.md](2026-05-21-codebase-analysis.md) | Superseded by [../reference/README.md](../reference/README.md) |
| 2026-05-21 | [2026-05-21-exploration-summary.md](2026-05-21-exploration-summary.md) | Superseded by [../reference/README.md](../reference/README.md) |
| 2026-05-21 | [2026-05-21-file-contents-reference.md](2026-05-21-file-contents-reference.md) | Superseded by [../reference/README.md](../reference/README.md) |
| 2026-05-21 | [2026-05-21-readme-analysis.md](2026-05-21-readme-analysis.md) | Superseded by [../reference/README.md](../reference/README.md) |
| 2026-05-26 | [2026-05-26-project-outline.md](2026-05-26-project-outline.md) | Superseded by [../reference/README.md](../reference/README.md) |
| 2026-07-18 | [2026-07-18-codebase-audit.md](2026-07-18-codebase-audit.md) | Resolved (2026-07-20) |
| 2026-09-25 | [2026-09-25-documentation-audit.md](2026-09-25-documentation-audit.md) | Resolved (2026-09-25) |
| 2026-09-25 | [2026-09-25-code-audit.md](2026-09-25-code-audit.md) | Resolved (2026-09-26) |
| 2026-10-21 | [2026-10-21-tui-mouse-ux-assessment.md](2026-10-21-tui-mouse-ux-assessment.md) | Resolved (2026-10-21) |

The mouse/UX assessment's pty driver was promoted from gitignored scratch on 2026-11-20 to
[`2026-10-21-tui-mouse-ux-assessment/probe.py`](2026-10-21-tui-mouse-ux-assessment/probe.py)
(self-contained; run instructions in its header). The record's "(scratch, gitignored)" note
predates the move.
