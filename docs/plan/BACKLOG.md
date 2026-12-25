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
| B123 | 2026-12-24 | 2026-12-24 | P2 | The cmd metric probes call `wmic`, which newer Windows 11 builds no longer install by default, so those metrics cannot be collected there | `src/metrics/probes/cmd.rs` `command_for` | S | On a Windows host without `wmic`, a cmd host's `cpu_arch`, `memory`, `swap`, `disk`, `cpu_load` and `battery` are collected |
| B128 | 2026-12-25 | 2026-12-25 | P3 | On a `cmd` host with a non-UTF-8 code page, non-ASCII output is likely garbled (B126 fixed PowerShell hosts only). Under the PowerShell default shell, `chcp 65001` left cmd's `echo` in code page 950; no real `cmd` host tried | `src/host/shell.rs` `utf8_output` | M | On a real `cmd` host, `run`, `exec` and `check` show non-ASCII output correctly |
| B130 | 2026-12-25 | 2026-12-25 | P3 | `sync` and `cp` cannot overwrite a read-only file on a Windows host: the rename over it fails with `PermissionDenied` (seen on `ezpad`) | `src/host/sftp.rs` `upload` renames the temp file over the target | S | Decided behaviour (overwrite and keep read-only, or a clearer message) works on a Windows host |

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

## Done

| ID | Finding | Closed by |
|---|---|---|
| B129 | `exec` on a PowerShell host reported exit 1 for any script exit code | commit "fix: exec reports a PowerShell script's own exit code (B129)" (2026-12-25) — `exec` on `ezpad`, before and after; `run` keeps the shell's behaviour, as plain `ssh` does |
| B127 | `sync` over a Windows file dropped its Hidden and System attributes | commit "fix: sync keeps Windows Hidden and System attributes (B127)" (2026-12-25) — `sync` to `ezpad`, before and after |
| B126 | Non-ASCII output from PowerShell hosts was garbled | commit "fix: read PowerShell host output as UTF-8 (B126)" (2026-12-25) — `run`, `exec`, `check` on a code page 950 host |
| B94 | Windows `sync` misread `[ ]` and hidden files and listed `~\` paths | commit "fix: Windows sync reads names literally and sees hidden files (B94)" (2026-12-25) — two-way folder sync with a real Windows host (PowerShell) and a Linux peer |
| B125 | TUI `sync` with no entry and no path reported every host ok | commit "fix(tui): refuse a sync with nothing selected (B125)" (2026-12-25) |
| B124 | TUI ran a renamed or deleted `[[check]]` / `[[sync]]` selection: the entry was skipped, and a stale `sync` reported every host ok | commit "fix(tui): refuse a stale check or sync selection (B124)" (2026-12-25) |
| B84 | No `keyboard-interactive` login | commit "feat: keyboard-interactive login (B84)" (2026-12-25) — checked against a Debian PAM sshd in CLI and TUI: password, key then password, visible one-time code |
| B117 | Stale transport reference and popup text, hidden error causes, literal `~` state directory, unchecked host names, unlabelled UTC times | `5c7b6d2`..`f084f6f` — checked against local sshd and in the TUI |
| B122 | TUI check with no matching entry showed "0 hosts" and no reason | `4c4dea7` — checked in the TUI |
| B110 | Unreadable metrics counted as success, localized tools misread, shared labels shared a size, `df` ran twice, cmd probes repeated | `48cdd99`, `566d52d` — checked over SSH against a German-locale container with `sh`, PowerShell 7.4 and a simulated cmd host (path sizes only) |
| B112 | Upload temp files were synced; names with newlines or outer spaces misparsed | `261140c` — checked over SSH: temp file not copied, `a ` and ` b` copied, newline name reported (exit 3) |
| B116 | Structure: one sync decide path, one list editor and picker; entry form, results, View data and operations in their own files | `9bc4234`, `90b81a2`, `e11b5a1` |
| B111 | Latest snapshots read the whole history, `sync` moved one file at a time, retention scanned the table, output was unbounded | commit "perf: stay fast as history, files and output grow (B111)" (2026-12-24) — queries timed on 200,000 rows: 377 ms to 0.2 ms; not timed against real hosts |
| B113 | `check`, `run`, `exec`, `cp` cores were untestable and no test used a real SFTP server | commit "test: run the command cores against a mock pool and SFTP against sftp-server (B113)" (2026-12-24) |
| B96 | Timeout or cancel left the remote process and script behind and dropped output; stdin never ended | commit "fix: clean up after timeouts and cancel (B96, B98)" (2026-12-24) — checked against local sshd, incl. TUI Esc and Ctrl-C |
| B98 | SFTP ignored `--timeout`, removed the target after a mere timeout, accepted an empty home | commit "fix: clean up after timeouts and cancel (B96, B98)" (2026-12-24) — checked against local sshd with a delaying sftp-server |
| B92 | `[[host]].proxy_jump` had no effect | commit "fix: connect the way ssh does (B92, B95, B97, B105, B118)" (2026-12-24) — used and wins over ssh_config; checked over SSH |
| B95 | `ssh_config` parsed unlike OpenSSH | commit "fix: connect the way ssh does (B92, B95, B97, B105, B118)" (2026-12-24) — table test with `ssh -G` values |
| B97 | Unbounded agent calls, one DNS address, key order, needless password prompt | commit "fix: connect the way ssh does (B92, B95, B97, B105, B118)" (2026-12-24) — checked against local sshd |
| B105 | `run --sudo` elevated one command; `init` keyscanned jumped hosts directly | commit "fix: connect the way ssh does (B92, B95, B97, B105, B118)" (2026-12-24) — checked over SSH, `init` through a jump host |
| B118 | Hosts sharing an `ssh_host` were miscounted and connected twice | commit "fix: connect the way ssh does (B92, B95, B97, B105, B118)" (2026-12-24) — checked on a terminal |
| B90 | A TUI save erased config changes made outside it | commit "fix(tui): keep your config and follow your settings (B90, B107, B109)" (2026-12-24) — save refused while the file differs or cannot be parsed, `R` reloads; checked in tmux |
| B107 | Config saves dropped entry comments, split list values and reset the file mode | commit "fix(tui): keep your config and follow your settings (B90, B107, B109)" (2026-12-24) — entries merged in place, list items quoted, mode copied; checked in tmux |
| B109 | TUI log overlay, timeout, paste, result scrolling and View errors | commit "fix(tui): keep your config and follow your settings (B90, B107, B109)" (2026-12-24) — checked in tmux; Windows sends no paste events, so paste there is unchanged |
| B88 | `sync` reported unknown state as in sync | commit "fix: report failures truthfully (B88, B101, B103, B104)" (2026-12-24) — unreadable copies and failed or partial listings are errors, a path found nowhere is skipped; checked over SSH. Windows listings do not report an unreadable subfolder |
| B101 | `cp` partial failure exited 0; one-match wildcard renamed; `..` escaped the target | commit "fix: report failures truthfully (B88, B101, B103, B104)" (2026-12-24) — checked over SSH (exit 4, both path cases) |
| B103 | Diagnostics on stdout, raw control sequences, panic on a closed pipe | commit "fix: report failures truthfully (B88, B101, B103, B104)" (2026-12-24) — `sanitize`, `outln!`, stderr logger; checked over SSH |
| B104 | Gaps in the operation log and `sync` reports; retention error failed `check` | commit "fix: report failures truthfully (B88, B101, B103, B104)" (2026-12-24) — `log_sync`, unreachable rows, `errors`/`files_planned` in `--out`; checked over SSH |
| B86 | `sync` with `newest` overwrote a later edit: copies were stamped with the time of the upload | commit "fix: keep edit times, permissions and symlinks when copying (B86, B87)" (2026-12-24) — `download` returns the source's time and `distribute_pooled` passes it to `upload`; the reproduction over SSH now keeps the later edit. Copies stamped by earlier builds keep those times |
| B87 | Uploads reset the target's mode and replaced a symlink; `[[sync]].mode` was ignored; `stat` read a link's own time | commit "fix: keep edit times, permissions and symlinks when copying (B86, B87)" (2026-12-24) — `follow_links` and `UploadAttrs` in `src/host/sftp.rs`, `SyncEntry::mode_bits`, `stat -L`; checked over SSH: modes kept, links kept, `mode` applied to single, folder and recursive entries. Not run against a Windows host |
| B121 | Several `sshi` processes opening a new or a v1 database at once: some failed with "database is locked" or "duplicate column name: stdout" | commit "fix(state): let several processes open a new or old database at once (B121)" (2026-12-24) — `enable_wal` and `migrate` in `src/state/db.rs`; on the real binary, failed rounds went from 11/500, 26/200, 432/500 and 141/200 to 0 (new database with 2 and 8 processes, v1 database with 2 and 8); tests `open_new_database_concurrently`, `open_v1_database_concurrently` |
| B115 | `release.yml`: a manual run published the dispatched branch under the typed version; no tests before release; `cross` unpinned; Windows never tested | commit "ci: release only tested code from its own tag (B115)" (2026-12-23) — job `prepare` in `.github/workflows/release.yml` resolves one commit for every job, `ci.yml` runs on it first and now covers Windows, `cross` is pinned, only job `release` can write; a manual run without publishing built all 13 targets, and `v9.9.9` and `v0.3.0` were refused. Job `release` itself first runs at the next release |
| B120 | TUI View → List showed no checks or syncs when the target filter matched no host | commit "fix(tui): keep checks and syncs in View → List when no host matches (B120)" (2026-12-23) — `refresh_view` in `src/tui/app.rs` keeps the configured checks and syncs; test `list_keeps_checks_when_no_host_matches`; TUI in a terminal |
| B119 | `--out <folder>` failed only after the remote work ran | commit "fix: refuse a folder as the --out path before any work (B119)" (2026-12-23) — `check_report_path` in `src/output/report.rs` refuses an existing folder and a path that ends in a slash; test `check_report_path_refuses_what_write_report_would`; `run` with four such paths contacted no host |
| B114 | `cargo audit`: 9 advisories beyond the accepted `rsa` one, and CI did not run it | commit "chore(deps): upgrade rusqlite, russh and the lockfile, and audit in CI (B114)" (2026-12-23) — `rusqlite` 0.41, `russh` 0.65 (on `rsa` 0.10.0, so RUSTSEC-2023-0071 is gone too) and `cargo update`; job `audit` in `.github/workflows/ci.yml`; `cargo audit` exits 0 with only the `chrono` notice (Watching) and exits 1 on the old lockfile; the built program over real SSH and in the TUI |
| B108 | View → List `e` opened the wrong host when the list was filtered; View data was stale after config changes | commit "fix: open the right host from View and refresh it on config changes (B108)" (2026-12-23) — `open_edit_from_view_list` finds the host by name; `on_config_changed` in `src/tui/app.rs` runs after every save and after the reload from `E`; tests `e_on_filtered_list_opens_the_rows_host`, `saving_the_config_refreshes_the_view`; TUI in a terminal |
| B106 | `sshi.db` was world-readable (`0644`) and stores full commands and stderr | commit "fix: keep the history database private to its owner (B106)" (2026-12-23) — `create_private` and `restrict_to_owner` in `src/state/db.rs`, called by `open` (Unix); tests `open_makes_database_files_private`, `open_makes_symlinked_database_private`; real binary, CLI and TUI, with a new and an existing `0644` database |
| B102 | `max_concurrency = 0` hung every SSH command and `max_per_host_concurrency = 0` hung sync | commit "fix: refuse a concurrency limit of 0 (B102)" (2026-12-23) — `at_least_one` in `src/config/schema.rs` refuses 0 on load; `apply_settings` in `src/tui/tabs/config_schema.rs` refuses it in the Config tab; tests `concurrency_limits_must_be_at_least_one`, `apply_settings_numeric_validation`; real binary (CLI, and the TUI in a terminal) |
| B100 | A mistyped name in `--host`, `--group` or `--skip` was dropped silently, so a command ran on fewer hosts, or on one meant to be skipped | commit "fix: refuse unknown --host, --group and --skip names (B100)" (2026-12-23) — `ensure_targets_exist` in `src/commands/mod.rs`, called by `Context::new` (CLI only; the TUI picks from a list); test `new_rejects_unknown_target_names`; real binary against two `sshd`s that logged no connection |
| B99 | `--out` with a bad format, a bad `default_output_format` or a missing folder was only noticed after the remote work ran | commit "fix: check the --out path and format before any work (B99)" (2026-12-23) — `check_report_path` in `src/output/report.rs`, called through `Context::ensure_report_path` by all eight commands (dry runs too) and by `App::launch_operation`; tests `check_report_path_refuses_what_write_report_would`, `bad_report_path_does_not_start_the_operation`; real binary against two `sshd`s that logged no connection |
| B93 | PowerShell quoting missed U+2018–U+201B, which PowerShell treats as `'`: a crafted file name synced to a PowerShell or cmd host could run commands, and `Bob’s notes.txt` failed the host's whole batch | commit "fix(host): quote PowerShell's typographic single quotes (B93)" (2026-12-23) — `quote_arg` doubles all five characters; tests `every_shell_quotes_or_refuses_every_nasty_value`, `every_site_neutralises_injection_for_every_shell`; real binary syncing both names to PowerShell 7.7.1 behind `sshd` and to a simulated cmd host (Windows PowerShell 5.1 not run) |
| B91 | Failed hosts were recorded under `ssh_host` instead of `name`, so `checkout` kept showing a dead host as online | commit "fix(host): report a failed host under its config name (B91)" (2026-12-23) — `SshPool` re-keys connection and SFTP failures once at setup (`by_host_name` in `src/host/pool.rs`, moved from `sync`), one entry per host; tests `failed_hosts_are_reported_once_by_config_name`, `by_host_name_gives_each_host_one_entry`; real binary against a refused port and an `sshd` without SFTP |
| B89 | Clicking another Config entry during an inline edit wrote the value to that entry and saved it | commit "fix(tui): commit a Config edit to its own entry before a click acts (B89)" (2026-12-23) — `App::handle_mouse` commits any Config text input first (`ConfigTabState::text_input_active`); tests `click_during_inline_edit_commits_to_the_edited_entry`, `click_during_invalid_inline_edit_keeps_editing`, `click_during_entry_form_text_input_commits_it` |
| B85 | `cargo test` wrote the developer's real `config.toml` (added `host-x`, rebuilt the tables) and opened the real state DB | commit "test: keep unit tests off the real config and state directories (B85)" (2026-12-23) — `persist_init_result_writes_skip_list` and `from_tui_parts_shares_appconfig_arc_with_caller` use a temporary directory; `util::app_dir` panics under `cfg!(test)`, so a test that resolves a default path fails |
| B83 | No mouse support (always on, user 2026-10-21) | `ade52db` per-frame `HitMap` recorded by renderers (replaces spec 2026-10-21-tui-ux-structure §3 `layout()`), overlay barrier, capture on/off in `TerminalGuard` / panic hook / editor round-trip; tests `barrier_hides_lower_layers_and_top_wins`, `radio_steps_count_from_selected`, `mouse_clicks_operate_controls_and_confirm`, `mouse_selects_config_rows_and_wheel_scrolls`; real binary at 80×24 via SGR sequences (tab click, radio, checkbox, Config wheel, Confirm `[n]`, click outside popup ignored) |
| B82 | Structural TUI UX (U1–U8): tab-bar focus layer + Esc cycling, per-tab key overloads, no confirm for broad runs, static hints, percent popups, `✗ offline` for never-checked hosts, blank values, 8/24 rows of chrome, confirm blanking the Config body, full config path | `41a22e3` overlay stack · `526c93e` content-sized popups · `bb59533` context hints · `13cbf14` 1-row bars, `? unknown`, `(none)`, `~` path · `02eff63` key map K1–K5 (spec [2026-10-21-tui-ux-structure](../spec/2026-10-21-tui-ux-structure.md)); tests `top_overlay_takes_keys`, `content_rect_fits_content_then_clamps`, `status_hints_follow_top_overlay`, `short_path_elides_middle`, `tab_switches_tabs_esc_goes_to_first_field`, `operate_run_keys_and_broad_confirm`, `y_copies_focused_value`; real binary at 80×24 (confirm over body, picker sized, hints per overlay, Tab/Esc/Ctrl+R confirm/`y` copy). Per-tab `layout()` geometry moved to B83 |
| B81 | Help text was stale (`Tab` "cycles tabs", Operate zones `OpRadio → ParamPanel → TargetRow → Execute`) and wrapped rows lost their indent; the Help popup and the Info popup each carried their own copy of the text | `5e0c6fb` — one text (`App::render_help_body`) used by both, rewritten against the key handlers (`Tab` cycles within a group / a radio value, tab-bar keys, `y` for delete); `wrap_text_to_lines` hangs continuation rows under the description column (`hanging_indent`); test `wrap_text_hangs_continuation_under_description`; real binary at 80×24 |
| B80 | Status-bar hints were 84–93 columns, so at 80 columns `?:Help q:Quit` was cut (D3). Context-aware hints (U3) moved into B82 | `ad98c7d` — `fit_hints` orders hints by importance and drops from the right, always keeping `?:Help q:Quit`; test `fit_hints_keeps_tail`; real binary at 80×24: all three tabs end in `?:Help q:Quit` |
| B79 | Config Confirm popup was 20% of screen height, so at ≤30 rows its key line was clipped; delete was confirmed by a bare Enter | `effe659` — `render_confirm` sized to its text (`popup::fixed_centered_rect`); delete takes `y` only (`[y] Delete   [n/Esc] Cancel`); test `delete_confirm_needs_y_not_enter`; real binary at 60×20 and 80×24: whole popup visible, Enter leaves it open |
| B78 | Operate tab had no scrolling: at 80×24 the 3-row input boxes (Output, Local path, Remote, Script) were squeezed to a bare border and typed text was invisible | `2b2273b` — `render_operate` stacks rows at natural height and skips leading rows (`scroll_skip`) so the focused row is whole; test `scroll_skip_keeps_focus_whole`; real binary at 80×24: Script path box scrolls into view and shows typed `/tmp/abc` (before: collapsed border) |
| B77 | Concurrent uploads of one path shared one temp file `.<name>.sshi-tmp.<pid>`: `cp` to hosts on a shared filesystem (NFS home) failed on all but one host, and could corrupt the upload (found while verifying B65) | `2463499` — `temp_sibling` appends a per-process counter (`<pid>-<n>`); `is_stale_temp` accepts both forms; tests `temp_sibling_is_unique_per_upload` and the legacy-name sweep case; real binary: 3 MB `cp -a` to two hosts sharing `/tmp` — before, one host failed in 3/3 runs; after, both succeed in 5/5 runs, file identical, no temp left |
| B76 | `release.yml` shell steps: the `workflow_dispatch` `version` input was spliced into the script (`${{ github.event.inputs.version }}`), `sha256sum *` took dash-leading names as options, `$GITHUB_OUTPUT` unquoted (shellcheck SC2035/SC2086/SC2129; found while closing B71) | `61c2681` — input passed via `env: INPUT_VERSION`, `sha256sum --`, one quoted grouped write to `"$GITHUB_OUTPUT"`; actionlint + shellcheck clean; step simulated locally with and without the input (same outputs) |
| B75 | `~/.ssh/config` options before the first `Host` (and at the top of an `Include`d file inside a `Host`) were dropped | `380b938` — `parse_ssh_config_content_with_dir(…, scope)`: `*` for the main file, the including `Host`'s patterns for `include_blocks`; test `top_level_and_included_leading_options_apply`; real binary: host whose only port/key come from top-level lines connects (old: tried port 22); `config-schema.md` ssh_config section rewritten |
| B53 | Operation scaffolding duplicated (five `App::execute_*`, four command cores); `*_core` returned an enum callers `unreachable!`d; `App::handle_key` 1,010+ lines | `13ccb55` — commits `6a265eb` (typed `*_core` returns, `From<…> for CommandReport`), `b0562ee` (`FanOut`), `98506ce` (`launch_operation`) and this one (`handle_key` → `handle_popup_key` with seven layer handlers, `handle_navbar_key`, `handle_global_key`, `handle_{config,operate,view}_key`); 456/293 tests unchanged; real binary: run/exec/cp/check via CLI and TUI (launch, list `e`, form Esc, yank, help/info) behave as before |
