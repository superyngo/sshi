# Reference

Current behavior only. Anything historical — a superseded design, a shipped plan, a resolved
investigation — lives in `../spec/`, `../plan/`, `../debug/`, or `../audit/`, not here.

- **[glossary.md](glossary.md)** — canonical vocabulary; read first.
- **[cli.md](cli.md)** — every subcommand, global/target flags, and exit behavior.
- **[config-schema.md](config-schema.md)** — `config.toml` schema and `~/.ssh/config` parsing rules.
- **[ssh-transport.md](ssh-transport.md)** — russh-based session pool, auth chain, SFTP transfer.
- **[sync-algorithm.md](sync-algorithm.md)** — the 3-stage sync protocol (collect / decide / distribute).
- **[state-schema.md](state-schema.md)** — SQLite schema, migrations, and retention policy.
- **[tui.md](tui.md)** — TUI tab structure, keybindings, persisted state, and architecture invariants.
- **[development.md](development.md)** — build, test, lint and format commands, the merge gate, and code style guidelines.
- **[changelog/](changelog/README.md)** — archived changelog series (v0.x).

Machine-checked: none. No test reads these files; every claim is verified by hand (see the
latest `../audit/*-documentation-audit.md`).

See also [`../adr/`](../adr/README.md) for decision records.
