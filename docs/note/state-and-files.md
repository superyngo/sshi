# User state and files

### 1. Tests never reach the developer's real config or state

Two tests saved the developer's real `config.toml`, adding a host and rebuilding its tables, and opened the
real database (B85). They now use a temporary directory, and the function that resolves the default folder
panics under `cfg!(test)`, so a new test of this kind fails instead of writing.

- Absorbed (2026-12-26): wens-dev-principles 2.6.0 `debug.tests-off-real-files`

### 2. A copy keeps the source's modification time and the target's attributes

Copies were stamped with the upload time, so a later `newest` sync overwrote a later edit with an older copy
(B86). On Windows, writing over a file dropped Hidden and System (B127), and a read-only file could not be
replaced (B130). `files.save-contract` covers mode and owner, not these. B86 was reproduced over SSH;
B127 and B130 on a Windows 10 host.

- Absorbed (2026-12-26): wens-dev-principles 2.6.0 `files.copy-keeps-time` and `files.save-contract`

### 3. The first open of a database must survive several processes

Processes started together failed with "database is locked" or "duplicate column name", in up to 432 of 500
rounds (B121). SQLite does not always call the busy handler when switching to WAL, so that switch is
retried; a migration takes the write lock first and reads the schema version again inside it.

- Absorbed (2026-12-26): wens-dev-principles 2.6.0 `cli.shared-database`

### 4. Check where the result goes before doing the work

A wrong `--out` format or a missing folder was noticed only after the remote work had run (B99); the fix
missed a path that is a folder, found afterwards (B119). Both are now refused before any work, dry runs
included.

- Absorbed (2026-12-26): wens-dev-principles 2.6.0 `cli.check-output-first`

## Cases

B85, B86, B99, B119, B121, B127, B130 in [BACKLOG](../plan/BACKLOG.md) and
[BACKLOG-done](../plan/BACKLOG-done.md).
