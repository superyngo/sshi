# Code audit
Status: In progress

Whole-crate audit at `0c740e1` covering architecture, code quality, security, performance, testing and
maintainability. Six read-only reviewers each took one module group. The controller ran the tooling,
re-read the code behind the High findings and most Medium ones, and reproduced what could be
reproduced. Findings are filed in [`plan/BACKLOG.md`](../plan/BACKLOG.md) as B85–B117. No source,
dependency or configuration file was changed.

**Verification legend** (column `V`): **R** reproduced on the built binary; **C** controller re-read
the code and confirmed the mechanism; **A** reviewer quoted the code, not independently re-read.
Re-measure an **A** item before fixing it. A row with several items lists the strongest level first
and names the exceptions.

**Effort**: S = one function or file, M = several files, L = a cross-module change.

## Executive summary

- **Health: 6.5 / 10** (a judgement, not a computed metric). The merge gate is green, host-key checks
  fail closed, and shell quoting is centralised. The weak spots are silent data loss in `sync` and in
  the TUI's config editing, and command cores that have no tests.
- **Critical: 0. High: 10 backlog rows. Medium: 21. Low: 2.**
- **Top three priorities**
  1. Stop `cargo test` writing to the developer's real `config.toml` (B85).
  2. Fix the upload step: preserve mtime, mode and symlinks (B86, B87).
  3. Stop the TUI overwriting config it did not load or did not mean to edit (B89, B90).

## Baseline

| Check | Result |
|---|---|
| `cargo fmt --check` | clean |
| `cargo clippy --all-targets`, default and `--no-default-features` | 0 warnings, `RUSTFLAGS=-D warnings` |
| `cargo test` | 472 + 1 pass |
| `cargo test --no-default-features` | 295 + 1 pass |
| `cargo llvm-cov` (default features) | 63.3 % lines, 64.3 % regions |
| `cargo audit` | 10 vulnerabilities, 3 unmaintained/unsound warnings, 4 yanked crates |
| Size | 80 Rust files, 34,680 lines; `tui/app.rs` 5,325 and `tui/tabs/config_tab.rs` 4,070 |
| Complexity | 29 functions over 100 lines and 8 over cognitive complexity 25 (clippy, tests included) |

Coverage is 0 % for `commands/check.rs`, `run.rs`, `fanout.rs`, `init/mod.rs` and
`state/retention.rs`, and 9 % for `commands/exec.rs`.

## Side effect of this audit

The baseline test runs hit B85 and rewrote the developer's real `config.toml`. Its content is
byte-identical to the 2026-09-25 legacy copy in `~/.config/sshi/`, which already contained the test's
`host-x` entry, so no loss was found. No backup from immediately before the runs exists to compare
with. Later runs used a temporary `HOME`.

## Reproductions

Lab: the debug binary against two loopback `sshd` instances on ports 2201 and 2202, each with its own
`HOME`, a temporary client `HOME`, and no agent. TUI cases ran in a pty with a pyte screen.

- **B86.** `h1:~/f` = `v1-old` (20 Dec), synced to h2, whose copy got the time of the sync (23 Dec).
  `h1:~/f` was then set to `v2-later-edit` (22 Dec), standing in for a host that had been offline.
  `sync -a ~/f` replaced it with `v1-old` and reported `1 synced`.
- **B87.** Targets with mode `0600` and `0755` both became `0644`. A target symlink `rc → repo/rc`
  became a regular file and `repo/rc` kept its old content.
- **B88.** `h1:~/u` = `aaa` and `h2:~/u` = `bbb`, both mode `000`: `sync -a -S h1 ~/u` printed
  `all in sync`, `1 synced`, exit 0. `sync -a ~/typo` printed "not found", then an empty summary, exit 0.
- **B89.** Edit `alpha.ssh_host`, type `10.9.9.9`, click `bravo`, press Enter: the file has
  `bravo.ssh_host = "10.9.9.9"` and `alpha` unchanged.
- **B90, B107.** With the TUI open, append a `[[host]]` to the file, then toggle one field: the
  appended host is gone, and so is the comment above the first `[[host]]`.
- **B91.** `name = "web2"`, `ssh_host = "h2"`: check once, stop its sshd, check again (exit 3).
  `checkout -a` still shows `web2 ✓ online`.
- **B92.** A host with `proxy_jump = "no-such-bastion"` connected directly and succeeded.
- **B95.** Compared with `ssh -G`: `HostName %h.example.invalid`, `Port 2200 # custom`,
  `User alice # login` gave `alice # login@%h.example.invalid:22`; `ProxyJump none` gave
  `proxy_jump=Some("none")`; `Host *` in a file included under `Host inc` changed the user of an
  unrelated host; a `Match host other exec "test x = x"` block's `User root` applied to host `plain`.
- **B96.** `exec --timeout 3 slow.sh` left `/tmp/sshi_<pid>_slow.sh` and its processes running.
  `run --timeout 4 cat` waited for the full timeout instead of ending at EOF.
- **B99.** `run -a 'touch $HOME/ran' --out r.csv` ran on both hosts, then exited 1.
- **B102.** `max_concurrency = 0` hung until killed at 12 s with `--timeout 3`.
- **B103.** `-v` debug lines appear on stdout. `\e[1A\e[2K` in remote output reaches the terminal
  unchanged. `log --last 0 | head -1` panicked with exit 101.
- **B106.** `sshi.db` is created `0644`.
- **B109.** `L` shows `(log capture not available)`. With `default_timeout = 120`, the Operate tab
  shows `Timeout: 30s`.
- **B112.** An upload temp file left in a directory was copied to the other host by `sync`.

## Findings by category

### Architecture and design

#### High

| Row | V | Finding | Impact | Recommendation | Effort |
|---|---|---|---|---|---|
| B91 | R | Failed hosts are keyed by `ssh_host`, not `name`: `host/pool.rs:89`, used at `commands/check.rs:91`, `run.rs:47`, `exec.rs:71`, `cp.rs:59`, `sync/mod.rs:224`. B63 fixed only part of sync | `checkout` shows a dead host as online; logs and reports use an unknown name | Re-key once inside `SshPool` | S |
| B92 | R | Documented settings do nothing. `[[host]].proxy_jump` (`config/schema.rs:160`) never reaches `connect_one` (`host/session_pool.rs:661`). `propagate_deletes` (`schema.rs:88,247`) has no reader in `commands/sync` (C) | Bastions are bypassed; deleted files stay, or come back | Wire `proxy_jump` through; implement or remove `propagate_deletes` | M |

#### Medium

| Row | V | Finding | Impact | Recommendation | Effort |
|---|---|---|---|---|---|
| B116 | C | `sync_path_across` (`sync/mod.rs:963`) is a near copy of the flat decide-and-distribute path; `config_tab.rs` holds two parallel list/picker editors; `app.rs` mixes results, view data, operations and overlays | Fixes land in one copy only (B66 and B48 both left gaps) | Extract `results`, `view_data`, `operation` from `app.rs`; `list_editor`, `entry_form` from `config_tab.rs`; one sync path | L |

### Security

#### High

| Row | V | Finding | Impact | Recommendation | Effort |
|---|---|---|---|---|---|
| B87 | R | Uploads create a new file and rename it (`host/sftp.rs:265-290`) with no mode or symlink handling. Regression from B24. `[[sync]].mode` is never read. `stat` without `-L` compares the link's mtime (`sync/collect.rs:291`) | Private files become readable, scripts lose `+x`, dotfile links are replaced | Create the temp `0600`; apply the configured mode, else the old target's; resolve links first | M |
| B93 | C | PowerShell quoting doubles only ASCII `'` (`host/quote.rs:18`); PowerShell also treats U+2018–U+201B as single quotes | A crafted file name on one host runs commands on Windows hosts; `Bob’s notes.txt` breaks the batch. Not run on a real PowerShell | Double all five characters; extend `NASTY` | S |

#### Medium

| Row | V | Finding | Impact | Recommendation | Effort |
|---|---|---|---|---|---|
| B96 | R | On timeout or cancel, `exec` skips cleanup (`commands/exec.rs:324`) and the remote process keeps running (`host/session_pool.rs:854`). stdin never gets EOF. The script name can collide when two entries reach one machine (A) | Scripts, and any secrets in them, stay in `/tmp`; partial output is lost | Always clean up; signal and close the channel; send EOF; unique name, mode `0700` | M |
| B106 | R | `sshi.db` is `0644` (`state/db.rs:120-124`) and stores full commands and stderr | Local users can read passwords passed on a command line | Create `0600`, directory `0700`; tighten existing files | S |
| B114 | R | 9 advisories beyond the accepted `rsa` one; see [Dependencies](#dependencies) | Outdated crypto and SQLite | `cargo update`; plan `rusqlite` and `russh` upgrades; run `cargo audit` in CI | S–M |
| B115 | C | `release.yml`: a `workflow_dispatch` build checks out the dispatched ref but publishes it under `inputs.version`, and skips the version check. No tests run before release, Windows is never tested in CI, and `cross` is installed unpinned from git in a workflow with `contents: write` | A release can contain code other than its tag | Check out the requested tag in `build`; run the gate first; pin `cross`; add a Windows CI job | M |

### Correctness and code quality

#### High

| Row | V | Finding | Impact | Recommendation | Effort |
|---|---|---|---|---|---|
| B86 | R | `newest` picks the highest mtime (`sync/decide.rs:67`), but uploads stamp the copy with the time of the sync (`host/sftp.rs:265`) | A stale copy beats a genuinely newer edit and overwrites it | Set the source's mtime on the temp file before the rename | M |
| B88 | R | Unknown state counts as success: files with no hash compare equal (`sync/decide.rs:168`), a failed source expansion falls back to the directory path (`sync/mod.rs:836-843`, C), one host's failed expansion is only a warning (`:869`, C), and a path found nowhere is not counted | "All in sync", exit 0, with nothing copied | Return `InSync`, `Decisions` or `Unknown`; record failures against the host | M |
| B89 | R | A mouse click during an inline edit moves the selection but keeps the edit (`tui/app.rs:1707`, `config_tab.rs:1696`); the commit then uses the new selection (`:1033`) | One host's address is written to another host and saved | Commit before the click; store the target entry with the edit | S |
| B90 | R | `save_config` never checks whether the file changed (`tui/app.rs:3176`), and a failed reload after `E` still allows saves (`:3518`, C) | Hosts added by `sshi init` or an editor are erased; a typo can cost the whole edit | Compare mtime or hash before saving; block saves until a reload succeeds | M |
| B94 | C | Windows sync paths (not run on Windows): no `-LiteralPath` or `-Force`, so names with `[ ]` and hidden files read as missing (`sync/collect.rs:277,305`); expansion returns `~\dir\f`, which `resolve_remote_path` cannot expand (`:408,448`) | Existing files are overwritten; directory sync from Windows fails | Literal paths; normalise output to `~/…` | S–M |

#### Medium

| Row | V | Finding | Recommendation | Effort |
|---|---|---|---|---|
| B95 | R | `ssh_config` parsing differs from OpenSSH (`config/ssh_config.rs:178-380`): any `=` breaks the keyword, so `Match` leaks (B42 partly regressed); comments, quotes and `%h` are literal; `ProxyJump none` and `user@host:port` are read as aliases; included `Host` blocks lose their scope; `Include a b` loads neither (C) | One argument splitter, token expansion, and a test table taken from `ssh -G` | M |
| B97 | C | Connection setup: agent calls have no timeout (`host/auth.rs:169`); only the first DNS address is tried (`session_pool.rs:692`). Agent keys are not ordered by `IdentityFile`, so `MaxAuthTries` can run out, and a password is asked for even when the server refuses passwords (`auth.rs:135`) (A) | Bound the agent; try every address; order keys; read `remaining_methods` | M |
| B98 | C | SFTP: russh-sftp's 10 s default request timeout overrides `--timeout` (`host/sftp.rs:55,226`). The rename fallback treats a timeout as "target exists" and deletes the target (`:281`). An empty home lookup is cached (`:38`, A) | Pass the timeout; fall back only on an explicit refusal; reject an empty home | S–M |
| B99 | R | `--out` format is checked after the remote work (`output/report.rs:359`), though `cli.md` promises an immediate error | Validate before connecting | S |
| B100 | C | A mistyped name in `--host` or `--group` is dropped if another matches (`commands/mod.rs:382`) | Error on unknown names, as `-n` does | S |
| B101 | C | `cp`: a partial failure exits 0 while its report says `error` (`cp.rs:135`); a wildcard matching one file is treated as a rename (`:255`); `..` escapes the target directory (A) | Count a partial copy as failed; no rename for wildcards; canonicalise | S |
| B102 | R | `max_concurrency = 0` hangs every SSH command (`session_pool.rs:279`); the TUI accepts it (`config_schema.rs:228`) | Reject 0 on load and in the editor | S |
| B103 | R | Terminal output: diagnostics go to stdout (`main.rs:75`), remote control sequences are printed raw (`output/printer.rs:42`), and a closed pipe panics | Write diagnostics to stderr; escape control characters; handle `BrokenPipe` | S–M |
| B104 | C | Audit trail: `sync` logs only successes, under the source host (`sync/mod.rs:928`); unreachable hosts are not logged by `run`, `exec`, `cp`. Sync reports omit errors, recursive entries and dry-run plans (A). A retention error aborts `check` after all probes ran (`check.rs:293`) | One row per target with status and note; warn on cleanup failure | M |
| B105 | C | `run --sudo` elevates only the first command of a compound line (`host/shell.rs:70`). `init` runs `ssh-keyscan` directly for hosts behind a jump host (`init/core.rs:96`, A) | `sudo sh -c <quoted>`; capture the key through the tunnel | M |
| B107 | R | Config saves drop comments above `[[host]]`, `[[check]]`, `[[sync]]` (`config/app.rs:299`). List values are split on commas and stripped of brackets (`config_schema.rs:336`, C), so `/data/a,b` becomes two paths. File mode is reset (C) | Keep table decor; pass lists as typed values; copy the mode | M |
| B108 | C | View → List `e` uses the filtered index on the full config (`tui/app.rs:620`), so it opens the wrong host. View data is not refreshed after config changes (A) | Resolve by name or id; one `on_config_changed()` | S |
| B109 | R | TUI: the log overlay is never connected (`tui/entry.rs:63`); `default_timeout` is ignored (`tui/state/persist.rs:100`). Multi-line paste runs as shortcuts (C). Wrapped result rows cannot be scrolled to, and View query errors look like empty results (A) | Pass the handle; default the timeout to unset; enable bracketed paste; pre-wrap rows | M |
| B110 | A | Metrics: empty probe output counts as success (`metrics/parser.rs:89`); non-English `free` and `dir` output is misread; duplicate labels share one size; a `df` that exits 1 adds a second table; cmd probes after `ip_address` run inside its loop | Return errors from parsers; `LC_ALL=C`; index markers | M |

### Performance

| Row | Severity | V | Finding | Recommendation | Effort |
|---|---|---|---|---|---|
| B111 | Medium | C | "Latest snapshot" reads every row's `raw_json` (`checkout/core.rs:167`): 1.65 s against under 1 ms with an indexed lookup, on 200,000 rows (reviewer's measurement, sqlite3 CLI). `sync` moves one file at a time and re-creates parent directories for each (`sync/mod.rs:674`). Retention scans the whole table on every `check` (A). Command output is buffered without a limit | Pick ids by index, then join; bounded `JoinSet`; index `collected_at`; cap output | M |

### Testing

| Row | Severity | V | Finding | Recommendation | Effort |
|---|---|---|---|---|---|
| B85 | High | R | `persist_init_result_writes_skip_list` (`commands/init/core.rs:699`) saves to the real per-user config. `from_tui_parts_shares_appconfig_arc_with_caller` (`commands/mod.rs:515`) opens the real database (C) | Use temporary paths; make default path resolution fail under `cfg(test)` | S |
| B113 | Medium | C | `check`, `run`, `exec` and `cp` cores cannot be tested because `SshPool` holds a concrete `RusshSessionPool`; `init` and `sync` already accept `dyn SessionPool`. No test uses a real SFTP server | Accept the trait; add a loopback `sshd` or in-process SFTP test | M |

Missing scenarios that would have caught the High findings: a sync after an offline host returns; mode
and symlink on overwrite; all hosts without a hash; a failed expansion; a click during an inline edit;
saving after an external change; `name != ssh_host` with the host down.

### Maintainability (Low)

| Row | V | Finding | Effort |
|---|---|---|---|
| B112 | R | Leftover upload temp files are synced to other hosts (`sync/collect.rs:486`); names with newlines, or leading or trailing spaces, are misparsed (A) | S–M |
| B117 | A | `ssh-transport.md` still describes Windows elevation and says hashed `known_hosts` entries never match; the TUI Info popup lists old keys; errors are shown with `to_string()`, which hides the cause; `state_dir = "~/…"` creates a literal `~` directory (C); host names are not validated in the TUI; first-run migrations can race; log times are UTC without a label | M |

The remaining Low items from the reviewers are covered by B101, B104, B109, B110 and B117.

## Dependencies

| Crate | Advisory | Fixed by | Reachability in sshi |
|---|---|---|---|
| `serde_json` 1.0.149 | RUSTSEC-2026-0650, -0649, -0659 | `cargo update` | -0650 needs the `raw_value` feature, which sshi does not enable: the advisory's payload parsed without a crash at the locked version. The other two were not traced |
| `p521`, `ecdsa` | RUSTSEC-2026-0662 | `cargo update` | Affects prehashes of 66 bytes or more; ordinary P-521/SHA-512 signing is stated as safe |
| `crypto-bigint`, `ctutils` | RUSTSEC-2026-0387, -0385 | `cargo update` | Used in SSH cryptography; timing exposure not assessed |
| `curve25519-dalek` 5.0.0 | RUSTSEC-2026-0620 | `cargo update` | AVX-512 backend only; not assessed for the release builds |
| `libsqlite3-sys` 0.28 | RUSTSEC-2026-0459 | `rusqlite` 0.41 (needs Rust 1.89) | Needs a crafted DB and `-wal` file in the state directory |
| `russh` 0.63.3 | RUSTSEC-2026-0495 | `russh` 0.65 | Agent **server** only; sshi uses the agent client |
| `rsa` | RUSTSEC-2023-0071 | The advisory now lists 0.10.0 as fixed; the lockfile has 0.10.0-rc.18 | Accepted after B64; re-check the BACKLOG "Awaiting external" row |

A `cargo update` in a copy of the tree cleared seven advisories, leaving `libsqlite3-sys`, `russh` and
`rsa`. Tests and clippy passed there for both feature sets. `chrono` is now marked unmaintained
(RUSTSEC-2026-0543).

## Prioritised action plan

1. **Small, first:** B85 before anyone runs the tests again, then B89, B91, B93, B99, B100, B102, B106,
   B108, and the lockfile part of B114.
2. **Medium:** B86 with B87 (same upload step), B88, B90, then B96, B95, B98, B104, B107, B115.
3. **Large, or needs a decision:** B92 (`propagate_deletes`: the owner decided on removal, 2026-12-23), B113 before B116, and
   the `rusqlite` and `russh` upgrades.

## Done well

- Unknown, changed and certificate host keys are all refused, for the jump host and the target
  (`host/session_pool.rs:78-125`).
- Remote quoting has one home, and its tests run hostile values through a real `sh` (`host/quote.rs`).
- A host whose metadata query fails is excluded as source and target and counts as failed
  (`sync/collect.rs:143-155`).
- Mouse targets are recorded while drawing, with overlay barriers (`tui/components/hitmap.rs`).
- Every remote string in the HTML report is escaped (`output/html.rs`).

## Limits

- No Windows host or PowerShell was available: B93, B94 and the Windows parts of B110 come from code
  reading.
- The lab hosts were both macOS over loopback, so latency and Linux-specific behaviour were not
  measured.
- `*_core` functions were checked for the no-printing invariant: no violation found.
