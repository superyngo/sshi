# Backlog
Status: In progress

The one living record of open work. Rows move to Done with the commit that closed them and are
never deleted. Evidence is file + symbol, never a line number. `Verified` is the date the row was
last checked against the tree — not when it was opened.

Seeded 2026-09-25 from the scope gaps in [2026-07-18-audit-fixes.md](2026-07-18-audit-fixes.md),
ADR 0001/0002 follow-ups, [the 2026-05-21 TUI audit](../audit/2026-05-21-tui-audit.md) deferred list,
the one `TODO` in `src/`, and code defects found by
[the 2026-09-25 documentation audit](../audit/2026-09-25-documentation-audit.md) and
[the 2026-09-25 code audit](../audit/2026-09-25-code-audit.md) (B20–B61). Items closed before
this file existed are recorded in those source documents, not here.

## Open

| ID | Opened | Verified | Pri | Finding | Evidence | Effort | Acceptance |
|---|---|---|---|---|---|---|---|
| B84 | 2026-11-20 | 2026-11-20 | P3 | Keyboard-interactive auth (ADR 0001 §a) is not in the auth chain. Promoted from Watching: its trigger "russh API confirmed" has fired — the pinned `russh` 0.63.3 client has `Handle::authenticate_keyboard_interactive_start` / `authenticate_keyboard_interactive_respond` | `src/host/auth.rs` `authenticate` (agent → key files → passphrase → password only); `russh` `client::Handle::authenticate_keyboard_interactive_start` | M | Against a server with password auth off and `keyboard-interactive` on, `sshi check` authenticates through the CLI prompt and through the TUI `AuthPopup`, showing each server prompt and hiding input when the server asks for no echo |

## Pending verification

Landed, but the check needs a platform or environment not available locally.

| Item | Closed by | Verifies when | Fallback |
|---|---|---|---|
| Closing the Windows console window quits the TUI cleanly and restores the terminal (B12) | `67d823b` | Run `sshi` in Windows Terminal / conhost and click the window's close button; the next shell prompt is usable. The branch type-checks for `x86_64-pc-windows-msvc` (scratch crate); the full crate cannot be cross-checked here (C build scripts) | Register `SetConsoleCtrlHandler` directly via `windows-sys` |
| 30 s SSH keepalive prevents idle drops | `e4a3ebe` | Run against a server with `ClientAliveInterval 10`, `ClientAliveCountMax 0` | Lower the interval |
| WAL + `busy_timeout=5000` removes lock contention | `268cbc6` | CLI commands run while the TUI writes operation logs | Single-writer DB actor |
| Windows path checks report real sizes (B40): cmd `dir /s /-c` totals parsed, PowerShell empty dir reads 0 not `MISSING` | `144de58` | `sshi check` with `[[check.path]]` entries against a real Windows host as `cmd` and as `powershell`: an existing dir shows its size, an empty dir 0, a missing path missing. Only fixtures have run so far | Capture the real output into the `parse_path_size` fixtures and fix the parser |

## Awaiting external

Blocked on a person or third party. **Not counted as open.**

| Item | Blocked on | Ready when |
|---|---|---|
| `rsa` Marvin timing side channel RUSTSEC-2023-0071 (via `russh` → `ssh-key`; accepted after B64) | Upstream: no fixed `rsa` release; `russh` pins `rsa` 0.10 pre-release | A `russh` release depends on a fixed `rsa`; re-run `cargo audit` |

## Watching

| Item | Why not now | Trigger | Re-read |
|---|---|---|---|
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
