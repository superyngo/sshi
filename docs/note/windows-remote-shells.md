# Driving Windows hosts from another program

### 1. Windows output is in the console code page, not UTF-8

Non-ASCII output from PowerShell hosts was garbled (B126). Prefixing
`[Console]::OutputEncoding=[Text.Encoding]::UTF8;` fixed it, but programs started there then see code page
65001 and may print in English. On `cmd` hosts, `chcp 65001` was tried and dropped: `findstr` with a
Chinese pattern stopped matching. The fix there leaves the command alone, asks `chcp` once, and decodes
output that is not valid UTF-8 by that page (B128). Tested on a zh-TW Windows 10 host (CP950); no host
whose default shell is `cmd` was tried.

- Absorbed (2026-12-26): rust-crossplatform-app 1.3.0 `references/windows.md`

### 2. A generated PowerShell command needs its own quoting, path and exit-code rules

PowerShell treats U+2018 to U+201B as `'`, so quoting only `'` let a crafted file name run commands (B93).
`[ ]` in a path is a wildcard without `-LiteralPath`, and hidden files are not seen without `-Force` (B94).
A script's exit code was reported as 1 until the command ended with `; exit $LASTEXITCODE` (B129). The
quoting fix was run on PowerShell 7.7.1, not on Windows PowerShell 5.1.

- Absorbed (2026-12-26): rust-crossplatform-app 1.3.0 `references/windows.md`

### 3. Read another program's output only under a known locale

Localized tools were misread and unreadable metrics counted as success (B110): `sh` probes now run in the C
locale, and Windows folder sizes come from PowerShell objects instead of the localized text of `dir`. A
Windows host may also lack `wmic`, so keep a second way to ask (B123). B110 was checked against a
German-locale container and a simulated `cmd` host.

- Absorbed (2026-12-26): rust-crossplatform-app 1.3.0 `references/windows.md`

## Cases

B93, B94, B110, B123, B126, B128, B129 in [BACKLOG](../plan/BACKLOG.md) and
[BACKLOG-done](../plan/BACKLOG-done.md); current behavior in
[ssh-transport](../reference/ssh-transport.md#output-encoding).
