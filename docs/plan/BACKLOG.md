# Backlog
Status: In progress

The one living record of open work. Rows move to Done with the commit that closed them and are
never deleted. Evidence is file + symbol, never a line number. `Verified` is the date the row was
last checked against the tree — not when it was opened.

Seeded 2026-09-25 from the scope gaps in [2026-07-18-audit-fixes.md](2026-07-18-audit-fixes.md),
ADR 0001/0002 follow-ups, [the 2026-05-21 TUI audit](../audit/2026-05-21-tui-audit.md) deferred list,
the one `TODO` in `src/`, and code defects found by
[the 2026-09-25 documentation audit](../audit/2026-09-25-documentation-audit.md) and
[the 2026-09-25 code audit](../audit/2026-09-25-code-audit.md) (B20–B61). B85–B117 come from
[the 2026-12-23 code audit](../audit/2026-12-23-code-audit.md). Items closed before
this file existed are recorded in those source documents, not here.

## Batches

Grouped 2026-12-24 by shared code. Each batch gets one diagnosis report and approval, one branch and one CI run, with a commit per item.

| Batch | Items | Theme | Needs |
|---|---|---|---|
| 1 | B86, B87 | What an upload preserves (done 2026-12-24) | |
| 2 | B88, B101, B103, B104 | Truthful results, exit codes, output and logs (done 2026-12-24) | |
| 3 | B90, B107, B109 | Config saving and TUI behaviour (done 2026-12-24) | |
| 4 | B92, B95, B97, B105, B118 | Connections and `ssh_config` (done 2026-12-24) | |
| 5 | B96, B98 | Remote execution and transfer timeouts (done 2026-12-24) | |
| 6 | B111, B113, B116 | Tests first, then performance and structure (done 2026-12-24) | |
| 7 | B94, B110, B112, B123 | Windows and output parsing (B110, B112 done 2026-12-24; B94 done 2026-12-25) | A real Windows host |
| 8 | B84, B117, B122 | Keyboard-interactive auth and small items (done 2026-12-25) | |

## Open

| ID | Opened | Verified | Pri | Finding | Evidence | Effort | Acceptance |
|---|---|---|---|---|---|---|---|

## Pending verification

Landed, but the check needs a platform or environment not available locally.

| Item | Closed by | Verifies when | Fallback |
|---|---|---|---|
| Closing the Windows console window quits the TUI cleanly and restores the terminal (B12) | `67d823b` | Run `sshi` in Windows Terminal / conhost and click the window's close button; the next shell prompt is usable. The branch type-checks for `x86_64-pc-windows-msvc` (scratch crate); the full crate cannot be cross-checked here (C build scripts) | Register `SetConsoleCtrlHandler` directly via `windows-sys` |
| `check` path sizes on a real Windows `cmd` host are measured through PowerShell (B110), and the parenthesised `ip_address` probe runs once | commits of B110 (2026-12-24) | `sshi check` against a real Windows `cmd` host with `[[check.path]]` entries and `ip_address` enabled. Only a simulated cmd host (path sizes) has run | Adjust the probe in `src/metrics/probes/cmd.rs` |
| `sync` on a host whose default shell is `cmd` sees hidden and `[ ]` names and lists `~/` paths (B94) | commit "fix: Windows sync reads names literally and sees hidden files (B94)" | Folder `sync` against a real `cmd`-default host. On `ezpad` (PowerShell default) only the generated `cmd` commands were run directly | Adjust `windows_listing_script` / `remote_home_dir` |
| SFTP paths and `exec` work on a PowerShell host whose Windows user name is not ASCII (B126) | commit "fix: read PowerShell host output as UTF-8 (B126)" | `cp` and `exec` against such a host. `ezpad` has an ASCII user name | Check `remote_home_dir` and the `%TEMP%` lookup |
| 30 s SSH keepalive prevents idle drops | `e4a3ebe` | Run against a server with `ClientAliveInterval 10`, `ClientAliveCountMax 0` | Lower the interval |
| WAL + `busy_timeout=5000` removes lock contention | `268cbc6` | CLI commands run while the TUI writes operation logs | Single-writer DB actor |
| Windows path checks report real sizes (B40): cmd (since B110 through the PowerShell probe) and PowerShell empty dir reads 0 not `MISSING` | `144de58` | `sshi check` with `[[check.path]]` entries against a real Windows host as `cmd` and as `powershell`: an existing dir shows its size, an empty dir 0, a missing path missing. Only fixtures have run so far | Capture the real output into the `parse_path_size` fixtures and fix the parser |

## Awaiting external

Blocked on a person or third party. **Not counted as open.**

| Item | Blocked on | Ready when |
|---|---|---|

## Watching

| Item | Why not now | Trigger | Re-read |
|---|---|---|---|
| `chrono` is unmaintained (RUSTSEC-2026-0543), the one notice `cargo audit` still prints | Accepted after B114: a notice, not a vulnerability; no fixed release exists, and moving to `jiff` or `time` touches about 14 files | A vulnerability is reported in `chrono`, or the date code is reworked | 2027-03-23 |
| Shift+arrow selection in `InputField` | Deferred in audit-fixes E4; needs selection ranges and rendering | User request | 2026-11-20 |
| Collapse TUI `ShellMode` into `ShellType` | Persisted TUI state uses `ShellMode`; collapsing breaks saved state | A state migration layer exists, or 2.0.0 | 2026-11-20 |
| `thiserror` typed errors | `anyhow` is consistent and sufficient for a binary crate | A library crate is extracted | 2026-11-20 |
| ASCII fallback for `⏱ ▶ ◉ ○` in `GlyphSet` | Status glyphs already fall back; these rarely break | Garbled-glyph report on `TERM=linux` | 2026-11-20 |
| Streaming sync relay instead of local temp file | Disk relay is reliable at current sizes | Benchmarks show local I/O is the bottleneck | 2026-11-20 |
| UI localization | No i18n decision made; ~150 hard-coded strings | Decision to support a second language | 2026-11-20 |
| Drop the legacy `sync_state` table (B19 follow-up): writes stopped, the table and old placeholder rows remain in existing DBs | User decided 2026-09-26 to keep it: the rows are unused and harmless, and a `DROP TABLE` migration deletes them irreversibly and locks out older binaries (B58) | Another schema migration is needed anyway, or 2.0.0 — then add `DROP TABLE IF EXISTS sync_state` to it | 2026-11-20 |
| `check` on a `cmd` host without `wmic` is slower (B131): the metric batch took 12.0-13.8s against 4.2-6.3s with it, run by `cmd.exe` on `ezpad` | Well inside the 30s default timeout; the 28.7-29.9s first recorded was mostly the test shim | A timeout on such a host is reported | 2027-03-23 |

## Done

| ID | Finding | Closed by |
|---|---|---|
| B128 | Non-ASCII output from `cmd` hosts was garbled. Not covered: OEM pages `encoding_rs` lacks (437, 850, 852) | commit "fix: decode cmd host output by its code page (B128)" (2026-12-25) — `run`, `check` with `shell = "cmd"` run by `cmd.exe` on `ezpad` (CP950), before and after |
| B123 | The cmd metric probes needed `wmic`; without it CIM queries now run through PowerShell. With `wmic` present a failed `swap` or `battery` query still counts as collected | commit "fix: cmd metrics without wmic (B123)" (2026-12-25) — `check` with `shell = "cmd"` run by `cmd.exe` on `ezpad`, with and without `wmic` on PATH |
| B129 | `exec` on a PowerShell host reported exit 1 for any script exit code | commit "fix: exec reports a PowerShell script's own exit code (B129)" (2026-12-25) — `exec` on `ezpad`, before and after; `run` keeps the shell's behaviour, as plain `ssh` does |
| B127 | `sync` over a Windows file dropped its Hidden and System attributes | commit "fix: sync keeps Windows Hidden and System attributes (B127)" (2026-12-25) — `sync` to `ezpad`, before and after |
| B126 | Non-ASCII output from PowerShell hosts was garbled | commit "fix: read PowerShell host output as UTF-8 (B126)" (2026-12-25) — `run`, `exec`, `check` on a code page 950 host |
| B94 | Windows `sync` misread `[ ]` and hidden files and listed `~\` paths | commit "fix: Windows sync reads names literally and sees hidden files (B94)" (2026-12-25) — two-way folder sync with a real Windows host (PowerShell) and a Linux peer |
| B125 | TUI `sync` with no entry and no path reported every host ok | commit "fix(tui): refuse a sync with nothing selected (B125)" (2026-12-25) |
| B124 | TUI ran a renamed or deleted `[[check]]` / `[[sync]]` selection: the entry was skipped, and a stale `sync` reported every host ok | commit "fix(tui): refuse a stale check or sync selection (B124)" (2026-12-25) |
| B84 | No `keyboard-interactive` login | commit "feat: keyboard-interactive login (B84)" (2026-12-25) — checked against a Debian PAM sshd in CLI and TUI: password, key then password, visible one-time code |
| B117 | Stale transport reference and popup text, hidden error causes, literal `~` state directory, unchecked host names, unlabelled UTC times | `5c7b6d2`..`f084f6f` — checked against local sshd and in the TUI |
