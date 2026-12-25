# User state and files

### 1. Tests never reach the developer's real config or state

Two tests saved the developer's real `config.toml`, adding a host and rebuilding its tables, and opened the
real database (B85). They now use a temporary directory, and the function that resolves the default folder
panics under `cfg!(test)`, so a new test of this kind fails instead of writing.

- Sent (2026-12-25) → wens-dev-principles: new `debug` rule, tests are isolated from real user files by the path resolver

### 2. A copy keeps the source's modification time and the target's attributes

Copies were stamped with the upload time, so a later `newest` sync overwrote a later edit with an older copy
(B86). On Windows, writing over a file dropped Hidden and System (B127), and a read-only file could not be
replaced (B130). `files.save-contract` covers mode and owner, not these. B86 was reproduced over SSH;
B127 and B130 on a Windows 10 host.

- Sent (2026-12-25) → wens-dev-principles: `files` rules for copy times and Windows attributes

### 3. The first open of a database must survive several processes

Processes started together failed with "database is locked" or "duplicate column name", in up to 432 of 500
rounds (B121). SQLite does not always call the busy handler when switching to WAL, so that switch is
retried; a migration takes the write lock first and reads the schema version again inside it.

- Sent (2026-12-25) → wens-dev-principles: rule for a local database shared by concurrent processes

### 4. Check where the result goes before doing the work

A wrong `--out` format or a missing folder was noticed only after the remote work had run (B99); the fix
missed a path that is a folder, found afterwards (B119). Both are now refused before any work, dry runs
included.

- Sent (2026-12-25) → wens-dev-principles: `cli` rule on validating output destinations first

## Cases

B85, B86, B99, B119, B121, B127, B130 in [BACKLOG](../plan/BACKLOG.md) and
[BACKLOG-done](../plan/BACKLOG-done.md).
