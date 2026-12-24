# Config schema reference

This document describes the complete TOML configuration schema for `sshi` (`config.toml`), the comment-preservation behavior on save, and the rules used to parse and resolve `~/.ssh/config`.

---

## Configuration file locations

The configuration file is resolved in the following order:

1. Custom path passed via CLI `--config <path>` (supports `~` tilde expansion).
2. `$XDG_CONFIG_HOME/sshi/config.toml`, if `XDG_CONFIG_HOME` is set to an absolute path.
3. Default platform config path (`util::resolve_app_dir`):
   - **Linux**: `~/.config/sshi/config.toml`
   - **macOS**: `~/Library/Application Support/sshi/config.toml`
   - **Windows**: `%APPDATA%\sshi\config.toml`

**Legacy migration** (`util::app_dir`, `util::migrate_dir`): if the pre-B44 directory `~/.config/sshi` exists and the resolved directory has no `.migrated-config` marker, its files are copied in (existing files are never overwritten, the legacy directory is never modified), the marker is written, and one `sshi: migrated … → …` line goes to stderr. If the copy fails, sshi keeps using the legacy directory. No-op on Windows and whenever the legacy and resolved directories coincide (Linux default).

If the file does not exist, `sshi` operates with default settings or prompts for initialization (`sshi init`).

---

## `[settings]` table

The `[settings]` table contains global application settings. All fields are optional and fall back to their built-in defaults.

| Field | Type | Default | Description |
|---|---|---|---|
| `default_timeout` | `integer` (`u64`) | `30` | Default timeout in seconds for SSH commands and operations. Each connection step (DNS, connect, every authentication round-trip, SFTP open) gets its own limit; time at a credential prompt is not counted. For SFTP transfers it is an idle limit per step (no progress for this long), not a cap on the whole transfer. |
| `data_retention_days` | `integer` (`u64`) | `90` | Number of days to retain historical snapshot and operation log data in SQLite. |
| `conflict_strategy` | `string` (`"newest"` \| `"skip"`) | `"newest"` | Default conflict resolution strategy during file sync when contents differ. `newest` copies from the host with the latest mtime; a tie on the latest mtime with different contents is skipped as a conflict. `skip` skips every file whose contents differ. |
| `max_concurrency` | `integer` (`usize`) | `10` | Global maximum number of concurrent operations across all hosts. Must be at least 1; `0` is refused when the file is loaded and in the TUI. |
| `max_per_host_concurrency` | `integer` (`usize`) | `4` | Maximum number of concurrent operations permitted against a single host. Must be at least 1, as above. |
| `skipped_hosts` | `array of strings` (`Vec<String>`) | `[]` | List of host aliases to skip during `sshi init` host-key scanning and shell probing. Persisted across re-initialization runs. |
| `state_dir` | `string` (`Option<PathBuf>`) | `None` | Custom path override for the state directory where SQLite database (`sshi.db`) is stored. Defaults to the platform state directory (see [state-schema.md](state-schema.md)). |
| `default_output_format` | `string` (`Option<String>`) | `None` | Default format when `--out` is specified without an explicit file extension. Precedence: path extension > this setting > `"json"`. |

### Example

```toml
[settings]
default_timeout = 30
data_retention_days = 90
conflict_strategy = "newest"
max_concurrency = 10
max_per_host_concurrency = 4
skipped_hosts = ["backup-server"]
state_dir = "/var/lib/sshi"
default_output_format = "json"
```

---

## `[[host]]` table array

Each `[[host]]` entry represents a managed remote host.

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | `string` | *(required)* | Unique display name and selection identifier for the host (e.g. `web-1`). |
| `ssh_host` | `string` | *(required)* | SSH hostname, IP address, or `~/.ssh/config` host alias used to connect. |
| `shell` | `string` (`"sh"` \| `"powershell"` \| `"cmd"`) | *(required)* | Remote execution environment and shell type. Dictates metric probe command syntax, directory path formatting, and escaping. |
| `groups` | `array of strings` | `[]` | List of group names the host belongs to (used for `--group` / `-g` filtering). |
| `proxy_jump` | `string` (`Option<String>`) | `None` | Jump host, `[user@]host[:port]` (`host` is looked up in ssh_config). Wins over ssh_config's `ProxyJump`; `none` connects directly; unset follows ssh_config. Hosts sharing an `ssh_host` share one connection, so they must resolve to the same jump host, or all of them fail. |

### Example

```toml
[[host]]
name = "web-prod-1"
ssh_host = "192.168.1.10"
shell = "sh"
groups = ["web", "production"]
proxy_jump = "bastion"

[[host]]
name = "win-build"
ssh_host = "win-builder.corp.internal"
shell = "powershell"
groups = ["ci", "windows"]
```

---

## `[[check]]` table array

Each `[[check]]` entry configures a periodic metric inspection or health check task.

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | `string` (`Option<String>`) | `None` | Selection identifier (`sshi check -n <name>`) and TUI sidebar label. When `-n` is omitted on the CLI, `sshi check` selects the entry explicitly named `"default"`. Entries with an omitted or empty `name` cannot be selected by CLI commands and trigger a warning on load. |
| `id` | `string` | `""` | Stable 8-hex-character identifier used for TUI persistence state. Automatically generated via BLAKE3 on creation; falls back to vector index if empty. |
| `enabled` | `array of strings` | `[]` | List of system metric probes enabled for this check task. |
| `path` | `array of tables` (`[[check.path]]`) | `[]` | Custom path monitoring rules for tracking directory and file status. |

### Built-in probe names (`enabled`)

- `"online"` — Host reachability check
- `"system_info"` — Operating system and kernel details (`uname` / `systeminfo`)
- `"cpu_arch"` — CPU architecture
- `"memory"` — Total, used, and free RAM
- `"swap"` — Swap memory statistics
- `"disk"` — Disk partition usage
- `"cpu_load"` — CPU load averages
- `"network"` — Network interface statistics and status
- `"battery"` — Battery charge level and status (where available)
- `"ip_address"` — Network interface IP addresses

A probe that prints nothing it can read is recorded as failed, so the host shows `partial`. Empty output from `swap` or `battery` on a Windows host means "none". `sh` hosts run the probes with `LC_ALL=C`.

### `[[check.path]]` sub-table

| Field | Type | Description |
|---|---|---|
| `path` | `string` | Remote file or directory path to inspect. |
| `label` | `string` | Display label for reports and TUI metrics view. |

Path sizes on `cmd` hosts are measured with PowerShell, so it must be installed there.

### Example

```toml
[[check]]
name = "default"
id = "a1b2c3d4"
enabled = [
    "online",
    "system_info",
    "cpu_arch",
    "memory",
    "swap",
    "disk",
    "cpu_load",
    "network",
    "battery",
    "ip_address",
]

[[check]]
name = "web-logs"
id = "e5f6a7b8"
enabled = ["online", "disk"]

[[check.path]]
path = "/var/log/nginx"
label = "Nginx Logs"
```

---

## `[[sync]]` table array

Each `[[sync]]` entry defines a file synchronization task.

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | `string` (`Option<String>`) | `None` | Selection identifier (`sshi sync -n <name>`) and TUI sidebar label. |
| `id` | `string` | `""` | Stable 8-hex-character identifier used for TUI persistence state. |
| `paths` | `array of strings` | *(required)* | File or directory paths to synchronize across hosts. |
| `recursive` | `boolean` (`bool`) | `false` | Whether to synchronize directories recursively. |
| `mode` | `string` (`Option<String>`) | `None` | Permissions, as three or four octal digits (e.g. `"0644"`), given to every file this entry writes on a Unix host. Files whose content already matches are not touched. Without it, an existing file keeps its permissions and a new one gets the source's. Any other value stops `sync` before it contacts a host. |
| `source` | `string` (`Option<String>`) | `None` | Fixed source host alias. If specified, bypasses automatic source selection (e.g. newest mtime). |

### Example

```toml
[[sync]]
name = "nginx-config"
id = "10203040"
paths = ["/etc/nginx/nginx.conf", "/etc/nginx/conf.d"]
recursive = true
mode = "0644"
source = "web-prod-1"
```

---

## Comment preservation and file save behavior

Configuration file I/O is managed by `src/config/app.rs` using `toml_edit::DocumentMut` for structured editing:

1. **UTF-8 BOM Stripping**: On load, leading UTF-8 Byte Order Marks (`\u{feff}`) are stripped automatically.
2. **First-time File Creation**: When no existing `config.toml` exists, the configuration is serialized and default explanatory comment templates (`inject_config_comments`) are added for `[settings]`, `[[check]]`, and `[[sync]]`.
3. **Structured In-Place Updates**:
   - `[settings]` scalars are mutated in place via `set_scalar`, preserving whitespace, formatting, and per-key inline comments (e.g. `max_concurrency = 10  # max 50`). An inline `settings = { … }` table is accepted and rewritten as a `[settings]` section.
   - Unknown top-level keys inside `[settings]` or the document root are retained across saves.
   - `[[host]]`, `[[check]]`, `[[check.path]]` and `[[sync]]` entries are merged into the matching existing entry (non-empty `id`, else `name` or `path`; a renamed entry by position), so comments, layout and keys that are not schema fields are kept; removed schema fields stay removed.
   - A file that is not valid TOML is never rewritten; the save fails.
   - The TUI also refuses to save while the file differs from what it loaded (see [tui.md](tui.md)).
   - `propagate_deletes` (`[settings]` and `[[sync]]`) was removed because sync never deleted files. A file that still has it loads; the next save drops it. While it is `true`, commands that load the config print a warning to stderr; the TUI prints it before opening, so it is visible after quitting.
4. **Validation**: Before writing to disk, the generated TOML is round-trip validated with `toml::from_str::<AppConfig>` to ensure syntactic validity.
5. **Atomic Write**: Saves write to a temporary file (`.sshi-config-*.tmp`) next to the config, give it the existing file's mode (a new file is `0600`), `fsync` it, and atomically rename it (`tempfile::persist`) to prevent corrupted or partial writes. If the config path is a symlink, it is resolved first so the target file is replaced and the link is kept.

---

## `~/.ssh/config` parsing and resolution

SSH host aliases and connection parameters are parsed directly from `~/.ssh/config` via `src/config/ssh_config.rs`.

### Parser implementation

- **Hand-rolled parser**: `sshi` uses a custom, self-contained parser (`load_ssh_config` → `parse_ssh_config_content_with_dir`) implemented in `src/config/ssh_config.rs`.
- **Line syntax** (as `ssh`): an optional `=` after the keyword, `"…"` / `'…'` quoting, and `#` starting a comment at the start of an argument. `%h` and `%%` expand in `HostName`; `%h %n %r %p %u %d %%` in `IdentityFile`. `Include` takes several paths, and files included under a `Host` block apply only to hosts that block matches.
- **No external parser crate**: The `ssh2-config` crate was removed to avoid a transitive C library dependency (`openssl-sys` via `git2`/`libgit2-sys`). No external SSH configuration parsing dependency is used.

### Supported directives

The parser matches directives case-insensitively and supports both space-delimited (`Key Value`) and equal-delimited (`Key=Value`) formats:

| Directive | Behavior | Default / Fallback |
|---|---|---|
| `Host` | Starts a block for one or more whitespace-separated patterns (`Host s1 s2`). `*` and `?` are wildcards, `!pattern` excludes; matching is case-insensitive. | — |
| `Match` | Only `Match all` is honoured (it applies to every host). Other `Match` blocks are skipped with a warning, so their directives never leak into the preceding `Host`. | — |
| `Include` | Reads the named file(s); relative paths resolve against `~/.ssh`, a glob in the file name is expanded in sorted order, nesting is limited to 5 levels. Missing or unreadable files are warned about. An `Include` inside a `Host` block applies to that host; the block continues after it. | — |
| `HostName` | Target DNS hostname or IP address. | Host alias name |
| `User` | Remote SSH login username. | Current system username (`whoami::username`) |
| `Port` | Remote SSH port number (`u16`). | `22` |
| `IdentityFile` | Path to a private key. Supports `~` tilde expansion. Repeatable: every matching line is kept in file order, duplicates dropped. | The existing ones of `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` (`ssh_config::default_identity_files`) |
| `IdentitiesOnly` | `yes` limits ssh-agent keys to those matching a listed `IdentityFile`'s `.pub` and disables the password fallback. | `no` |
| `ProxyJump` | Jump host, `[user@]host[:port]` or `ssh://…`; `none` disables. Of a comma-separated chain only the first hop is used, and the jump host's own `ProxyJump` is not followed. | `None` (direct connection) |

### Parsing and inheritance rules

These follow OpenSSH for the directives above (`ParsedSshConfig::query`):

1. **First obtained value wins**: every block whose patterns match the alias is applied in file order, and each directive keeps the first value it gets. Put host-specific blocks before general ones (`Host *`), as with OpenSSH. Duplicate `Host` blocks for the same alias therefore merge.
2. **Options before the first `Host`** apply to every host (as an implicit `Host *` at the top of the file); options at the top of a file `Include`d inside a `Host` block apply to that host only (B75).
3. **Multi-alias expansion**: `Host alias1 alias2` creates distinct lookup entries for each alias sharing the block's parameters (used by `sshi init`).
4. **Comments and unknown directives**: Lines starting with `#` and empty lines are ignored. Directives not recognized by `sshi` (such as `ServerAliveInterval` or `ForwardAgent`) are ignored without error.
