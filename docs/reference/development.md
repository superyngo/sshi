# Development

Moved here from `AGENTS.md` when the repo adopted repo-guides 4.0.0. Subsystem behavior (CLI,
config, transport, sync, state, TUI) is the [reference index](README.md); the TUI architecture
invariants are in [tui.md §Invariants](tui.md#invariants).

## Build, Test, and Quality Commands

```bash
# Build (single sshi binary; TUI enabled by default)
cargo build                                       # with TUI (default)
cargo build --no-default-features                 # headless
cargo build --release                             # Release with TUI (default)
cargo build --release --no-default-features       # Release headless

# Check without building (faster)
cargo check
cargo check --no-default-features

# Run tests (both feature configurations must pass)
cargo test
cargo test --no-default-features
cargo test test_name                              # Run single test
cargo test -- --nocapture                         # Show print! output

# Linting (run for both feature configs)
cargo clippy --all-targets
cargo clippy --all-targets --no-default-features

# Formatting
cargo fmt
cargo fmt --check
```

The SFTP tests (`src/host/sftp_tests.rs`, macOS and Linux) run OpenSSH's `sftp-server` as a child
process; without that binary they are skipped, except under `CI`, where they fail. Timeouts, remote
signals and the pool's own upload steps need an SSH server and have no automated test.

## Merge gate

Every change merges into `main` only after `cargo test`, `cargo test --no-default-features`,
`cargo clippy --all-targets`, `cargo clippy --all-targets --no-default-features`, and
`cargo fmt --check` all pass with no warnings (CI, `.github/workflows/ci.yml`, enforces this with
`RUSTFLAGS=-D warnings` on ubuntu and windows; macos is paused while GitHub has no free runners). To revert a regression, revert the merge commit on
`main` — the branch history is the rollback.

CI also runs `cargo audit`, which fails on any known vulnerability in `Cargo.lock`, so a newly
published advisory can fail an unrelated change. Unmaintained-crate notices do not fail it.

## Release workflow

`.github/workflows/release.yml` runs on a pushed `v*.*.*` tag. It resolves the tag to one commit, runs
all of `ci.yml` on that commit (`cargo audit` included, so an open advisory blocks a release), builds
every target from it, and publishes. A tag that does not match `version` in `Cargo.toml` stops the run.

A manual run builds the tag or branch it is given and publishes nothing, unless `publish` is ticked;
only a tag can be published. Use it on a branch to try a change on every release target:
`gh workflow run release.yml -f version=<branch>`.

## Code Style Guidelines

### Error Handling
- Use `anyhow::Result<T>` throughout command handlers and library modules
- Propagate with `?` and add context: `.context("description")?`
- Example: `fs::read_to_string(path).context("Failed to read config")?`

### Imports
- Group imports: std -> third-party crates -> local (`crate::`) modules, with a blank line
  between groups (`cargo fmt` sorts within each contiguous block, so the blank lines keep the order)
- Use `use crate::module::item` for local imports
- Keep imports at file top, sorted alphabetically within groups
- Example:
  ```rust
  use std::path::PathBuf;

  use anyhow::{Context, Result};
  use tokio::process::Command;

  use crate::config::schema::HostEntry;
  ```

### Types and Naming
- Use `snake_case` for functions, modules, variables
- Use `PascalCase` for structs, enums, types
- Use `SCREAMING_SNAKE_CASE` for constants
- Prefer explicit types over `impl Trait` in public APIs
- Use `&str` for borrowable data, `String` for owned data

### Testing
- Place tests in `#[cfg(test)]` modules at file bottom
- Write helper functions for test data setup
- Use in-memory SQLite for DB tests: `Connection::open_in_memory()`
- Pass a temporary `config_path` / `state_dir`: resolving the default directory (`util::app_dir`) panics in unit tests
- Test public APIs, not implementation details
- Use descriptive test function names; `test_` prefix is optional

### Feature Flags
- TUI features guarded with `#[cfg(feature = "tui")]`
- Default feature set includes `tui` (ratatui, crossterm)
- Test builds with `--no-default-features` for TUI-less configs

### Comments and Documentation
- Document public APIs with `///` doc comments
- Keep comments concise and purpose-focused
- Avoid obvious comments, add for "why" not "what"
