//! Subcommand implementations and shared command context.

pub mod check;
pub mod checkout;
pub mod config;
pub mod cp;
pub mod exec;
pub(crate) mod fanout;
pub mod init;
pub mod list;
pub mod log;
pub mod report;
pub mod run;
pub mod sync;

use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cli::TargetArgs;
use crate::config::schema::{AppConfig, CheckEntry, HostEntry, SyncEntry};
use crate::host::auth::SshAuthSender;
use crate::host::cancel::CancelFlag;
use crate::state::db::DbHandle;

/// Target mode derived from CLI flags.
#[derive(Debug, Clone, PartialEq)]
pub enum TargetMode {
    /// --all: all configured hosts
    All,
    /// --host: specific hosts by name
    Hosts(Vec<String>),
    /// --group: hosts belonging to named groups
    Groups(Vec<String>),
    /// --shell: hosts with the specified shell type(s)
    Shell(Vec<crate::config::schema::ShellType>),
}

/// Shared context available to all commands.
pub struct Context {
    pub config: Arc<AppConfig>,
    pub config_path: Option<PathBuf>,
    pub db: DbHandle,
    pub timeout: u64,
    pub mode: TargetMode,
    pub serial: bool,
    pub skip: Vec<String>,
    /// When `Some`, SSH credential prompts route through the TUI auth bridge
    /// instead of blocking `rpassword`. Always `None` on the CLI path.
    pub auth_sender: Option<SshAuthSender>,
    /// Set to stop a running `run` / `exec` and clean up after it.
    pub cancel: CancelFlag,
}

impl Context {
    pub async fn new(target: &TargetArgs, config_path: Option<&Path>) -> Result<Self> {
        let config = load_config(config_path, false)?;
        let conn = crate::state::db::open(config.settings.state_dir.as_deref())?;
        let db = DbHandle::new(conn);
        let timeout = target.timeout.unwrap_or(config.settings.default_timeout);
        let mode = resolve_target_mode(target, &config)?;
        ensure_targets_exist(&config, &mode, &target.skip)?;

        Ok(Self {
            config: Arc::new(config),
            config_path: config_path.map(|p| p.to_path_buf()),
            db,
            timeout,
            mode,
            serial: target.serial,
            skip: target.skip.clone(),
            auth_sender: None,
            cancel: CancelFlag::on_ctrl_c(),
        })
    }

    /// Build a `Context` for a single TUI-driven operation (per
    /// docs/spec/2026-05-06-tui-reconstruct.md §6.4 and AD-5/AD-6/AD-16).
    ///
    /// The caller has already cloned `config` from `App.config` (AD-6 ownership
    /// rule). A fresh `rusqlite::Connection` is opened per call against the
    /// resolved state directory; `App.db` is never moved or shared (AD-5).
    #[cfg(feature = "tui")]
    #[allow(clippy::too_many_arguments)]
    pub fn from_tui_parts(
        config: Arc<AppConfig>,
        config_path: Option<PathBuf>,
        mode: TargetMode,
        serial: bool,
        timeout: u64,
        skip: Vec<String>,
        auth_sender: Option<SshAuthSender>,
    ) -> Result<Self> {
        let conn = crate::state::db::open(config.settings.state_dir.as_deref())?;
        let db = DbHandle::new(conn);
        Ok(Self {
            config,
            config_path,
            db,
            timeout,
            mode,
            serial,
            skip,
            auth_sender,
            cancel: CancelFlag::default(),
        })
    }

    /// Create a context without target args (for commands like init, config, log).
    /// `allow_missing_config`: a missing explicit `-c` file is OK (`init` creates it).
    pub async fn new_without_targets(
        config_path: Option<&Path>,
        timeout_override: Option<u64>,
        allow_missing_config: bool,
    ) -> Result<Self> {
        let config = load_config(config_path, allow_missing_config)?;
        let conn = crate::state::db::open(config.settings.state_dir.as_deref())?;
        let db = DbHandle::new(conn);
        let timeout = timeout_override.unwrap_or(config.settings.default_timeout);

        Ok(Self {
            config: Arc::new(config),
            config_path: config_path.map(|p| p.to_path_buf()),
            db,
            timeout,
            mode: TargetMode::All,
            serial: false,
            skip: Vec::new(),
            auth_sender: None,
            cancel: CancelFlag::default(),
        })
    }

    /// Resolve targeted hosts based on mode.
    /// For --all: all hosts. For --host: named hosts. For --group: hosts in group.
    pub fn resolve_hosts(&self) -> Result<Vec<Arc<HostEntry>>> {
        let hosts = select_hosts(&self.config, &self.mode, &self.skip);

        if hosts.is_empty() {
            let mut hint = String::from("No hosts matched the specified filter.");
            if let TargetMode::Shell(shells) = &self.mode {
                hint = format!(
                    "No hosts matched shell type: {}",
                    shells
                        .iter()
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                let mut shell_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for h in &self.config.host {
                    shell_map
                        .entry(h.shell.to_string())
                        .or_default()
                        .push(h.name.clone());
                }
                if !shell_map.is_empty() {
                    let parts: Vec<String> = shell_map
                        .iter()
                        .map(|(shell, hosts)| format!("{} ({})", shell, hosts.join(", ")))
                        .collect();
                    hint.push_str(&format!("\nAvailable shells: {}", parts.join(", ")));
                }
            } else {
                append_available_hints(&self.config, &mut hint);
            }
            bail!("{}", hint);
        }

        Ok(hosts)
    }

    /// Get the global concurrency limit.
    pub fn concurrency(&self) -> usize {
        if self.serial {
            1
        } else {
            self.config.settings.max_concurrency
        }
    }

    /// Get the per-host concurrency limit.
    pub fn per_host_concurrency(&self) -> usize {
        if self.serial {
            1
        } else {
            self.config.settings.max_per_host_concurrency
        }
    }

    /// Resolve check entries selected by `--name`. With no names, falls back to
    /// the entry named `"default"` (if any). Target mode selects hosts, not
    /// entries.
    pub fn resolve_checks(&self, names: &[String]) -> Vec<&CheckEntry> {
        select_named(
            &self.config.check,
            |e| e.name.as_deref(),
            names,
            Some("default"),
            "check",
        )
    }

    /// Resolve sync entries selected by `--name`. No default: with no names this
    /// returns nothing (the caller combines named entries with positional paths).
    pub fn resolve_syncs(&self, names: &[String]) -> Vec<&SyncEntry> {
        select_named(
            &self.config.sync,
            |e| e.name.as_deref(),
            names,
            None,
            "sync",
        )
    }

    /// B99: error if the `--out` report could not be written, before any work.
    pub fn ensure_report_path(&self, output: &crate::cli::OutputArgs) -> Result<()> {
        let default = self.config.settings.default_output_format.as_deref();
        match &output.out {
            Some(out) => crate::output::report::check_report_path(out, default),
            None => Ok(()),
        }
    }

    /// B36: error if an explicit `-n` name matches no `[[check]]` entry.
    pub fn ensure_check_names(&self, names: &[String]) -> Result<()> {
        let avail: Vec<&str> = self
            .config
            .check
            .iter()
            .filter_map(|e| e.name.as_deref())
            .collect();
        ensure_names_exist("check", &avail, names)
    }

    /// B36: error if an explicit `-n` name matches no `[[sync]]` entry.
    pub fn ensure_sync_names(&self, names: &[String]) -> Result<()> {
        let avail: Vec<&str> = self
            .config
            .sync
            .iter()
            .filter_map(|e| e.name.as_deref())
            .collect();
        ensure_names_exist("sync", &avail, names)
    }
}

/// Error naming every requested name absent from `available` (B36).
pub(crate) fn ensure_names_exist(kind: &str, available: &[&str], names: &[String]) -> Result<()> {
    let unknown: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| !available.contains(n))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let avail = if available.is_empty() {
        "none".to_string()
    } else {
        available.join(", ")
    };
    anyhow::bail!(
        "no [[{kind}]] entry named '{}' (available: {avail})",
        unknown.join("', '")
    )
}

/// Load the config; with an explicit `-c` path that does not exist, error
/// unless `allow_missing` (B36). The default path may be missing (empty config).
fn load_config(config_path: Option<&Path>, allow_missing: bool) -> Result<AppConfig> {
    if let Some(warning) = crate::config::app::removed_key_warning(config_path) {
        eprintln!("sshi: {warning}");
    }
    match crate::config::app::load(config_path)? {
        Some(c) => Ok(c),
        None if config_path.is_some() && !allow_missing => {
            let p = crate::config::app::resolve_path(config_path)?;
            anyhow::bail!(
                "Config file not found at {}\nRun 'sshi -c {} init' to create it.",
                p.display(),
                p.display()
            )
        }
        None => Ok(AppConfig::default()),
    }
}

/// Select config entries by `name`. When `names` is empty, `default_name` (if
/// any) is used. Unknown requested names and duplicate config names are logged
/// as warnings; all matching entries are returned.
fn select_named<'a, T>(
    entries: &'a [T],
    get_name: impl Fn(&T) -> Option<&str>,
    names: &[String],
    default_name: Option<&str>,
    kind: &str,
) -> Vec<&'a T> {
    let wanted: Vec<&str> = if names.is_empty() {
        default_name.into_iter().collect()
    } else {
        names.iter().map(|s| s.as_str()).collect()
    };
    if wanted.is_empty() {
        return Vec::new();
    }

    let mut selected: Vec<&T> = Vec::new();
    for name in &wanted {
        let matches: Vec<&T> = entries
            .iter()
            .filter(|e| get_name(e) == Some(*name))
            .collect();
        match matches.len() {
            0 => tracing::warn!("no {} entry named '{}'", kind, name),
            n => {
                if n > 1 {
                    tracing::warn!(
                        "{} {} entries named '{}' — all will be applied",
                        n,
                        kind,
                        name
                    );
                }
                selected.extend(matches);
            }
        }
    }
    selected
}

/// Resolve which target mode the user intended, or show helpful error.
fn resolve_target_mode(target: &TargetArgs, config: &AppConfig) -> Result<TargetMode> {
    let has_all = target.all;
    let has_hosts = !target.host.is_empty();
    let has_groups = !target.group.is_empty();
    let has_shell = !target.shell.is_empty();

    let count = has_all as u8 + has_hosts as u8 + has_groups as u8 + has_shell as u8;

    if count == 0 {
        let mut hint = String::from(
            "Target required. Use --group/-g, --host/-h, --shell/-s, or --all/-a to specify targets.",
        );
        if config.host.is_empty() {
            hint.push_str("\nHint: Run 'sshi init' first to import hosts from ~/.ssh/config.");
        } else {
            append_available_hints(config, &mut hint);
        }
        bail!("{}", hint);
    }

    if count > 1 {
        bail!("Only one of --all/-a, --host/-h, --group/-g, or --shell/-s can be used at a time.");
    }

    if has_all {
        Ok(TargetMode::All)
    } else if has_hosts {
        Ok(TargetMode::Hosts(target.host.clone()))
    } else if has_groups {
        Ok(TargetMode::Groups(target.group.clone()))
    } else {
        Ok(TargetMode::Shell(target.shell.clone()))
    }
}

/// B100: error naming every `--host`, `--group` or `--skip` name that is not in
/// the config. Empty names (`--skip "$UNSET"`, a trailing comma) are ignored.
fn ensure_targets_exist(config: &AppConfig, mode: &TargetMode, skip: &[String]) -> Result<()> {
    let hosts: BTreeSet<String> = config.host.iter().map(|h| h.name.clone()).collect();
    let check = |kind: &str, flag: &str, known: &BTreeSet<String>, names: &[String]| {
        let unknown: Vec<String> = names
            .iter()
            .filter(|n| !n.is_empty() && !known.contains(*n))
            .map(|n| format!("'{n}'"))
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let mut msg = format!("Unknown {kind} in {flag}: {}", unknown.join(", "));
        append_available_hints(config, &mut msg);
        bail!("{msg}")
    };
    match mode {
        TargetMode::Hosts(names) => check("host", "--host", &hosts, names)?,
        TargetMode::Groups(names) => {
            check("group", "--group", &collect_available_groups(config), names)?
        }
        TargetMode::All | TargetMode::Shell(_) => {}
    }
    check("host", "--skip", &hosts, skip)
}

/// Append available groups and hosts to hint message.
fn append_available_hints(config: &AppConfig, hint: &mut String) {
    let groups = collect_available_groups(config);
    if !groups.is_empty() {
        hint.push_str(&format!(
            "\n\nAvailable groups: {}",
            groups.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !config.host.is_empty() {
        let names: Vec<&str> = config.host.iter().map(|h| h.name.as_str()).collect();
        hint.push_str(&format!("\nAvailable hosts: {}", names.join(", ")));
    }
}

/// Collect available group names from host[].groups tags.
fn collect_available_groups(config: &AppConfig) -> BTreeSet<String> {
    let mut groups = BTreeSet::new();
    for h in &config.host {
        for g in &h.groups {
            if !g.is_empty() {
                groups.insert(g.clone());
            }
        }
    }
    groups
}

/// Hosts `mode` selects from `config`, minus the `skip` names — the single
/// target resolver behind the CLI (`Context::resolve_hosts`, which adds the
/// "no hosts matched" hints) and the TUI (B54).
pub fn select_hosts(config: &AppConfig, mode: &TargetMode, skip: &[String]) -> Vec<Arc<HostEntry>> {
    let hosts: Vec<Arc<HostEntry>> = match mode {
        TargetMode::All => config.host.clone(),
        TargetMode::Hosts(names) => config
            .host
            .iter()
            .filter(|h| names.contains(&h.name))
            .cloned()
            .collect(),
        TargetMode::Groups(groups) => config
            .host
            .iter()
            .filter(|h| h.groups.iter().any(|g| groups.contains(g)))
            .cloned()
            .collect(),
        TargetMode::Shell(shells) => config
            .host
            .iter()
            .filter(|h| shells.contains(&h.shell))
            .cloned()
            .collect(),
    };
    filter_skipped(hosts, skip)
}

/// Drop any host whose name appears in `skip`. Unknown names are ignored here;
/// the CLI rejects them in `ensure_targets_exist`.
fn filter_skipped(hosts: Vec<Arc<HostEntry>>, skip: &[String]) -> Vec<Arc<HostEntry>> {
    if skip.is_empty() {
        return hosts;
    }
    hosts
        .into_iter()
        .filter(|h| !skip.iter().any(|s| s == &h.name))
        .collect()
}

#[cfg(test)]
mod core_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::{HostEntry, ShellType};

    fn host(name: &str) -> HostEntry {
        HostEntry {
            name: name.to_string(),
            ssh_host: name.to_string(),
            groups: vec![],
            shell: ShellType::Sh,
            proxy_jump: None,
        }
    }

    /// B36: an explicit `-n` name that matches no entry is an error listing
    /// the available names; known names and no names are fine.
    #[test]
    fn ensure_names_exist_rejects_unknown() {
        let avail = ["default", "extra"];
        let err = ensure_names_exist("check", &avail, &["typo".to_string()]).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("'typo'") && msg.contains("default, extra"),
            "{msg}"
        );
        assert!(ensure_names_exist("check", &avail, &["extra".to_string()]).is_ok());
        assert!(ensure_names_exist("check", &avail, &[]).is_ok());
        let none = ensure_names_exist("sync", &[], &["x".to_string()]).unwrap_err();
        assert!(none.to_string().contains("available: none"), "{none}");
    }

    /// B100: a `--host`, `--group` or `--skip` name that is not in the config
    /// is an error, even when other names match.
    #[tokio::test]
    async fn new_rejects_unknown_target_names() {
        use clap::Parser;
        #[derive(Parser)]
        #[command(disable_help_flag = true)]
        struct Args {
            #[command(flatten)]
            target: TargetArgs,
        }
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::default();
        cfg.settings.state_dir = Some(dir.path().to_path_buf());
        for (name, group) in [("web1", "g1"), ("web2", "g2")] {
            cfg.host.push(Arc::new(HostEntry {
                groups: vec![group.to_string()],
                ..host(name)
            }));
        }
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();

        let cases: [(&[&str], Option<&str>); 11] = [
            (&["-h", "web1,typo"], Some("Unknown host in --host: 'typo'")),
            (&["-h", "web1, web2"], Some("--host: ' web2'")),
            (
                &["-g", "g1,gtypo"],
                Some("Unknown group in --group: 'gtypo'"),
            ),
            (&["-a", "--skip", "web22"], Some("in --skip: 'web22'")),
            (&["-g", "g1", "--skip", "x,y"], Some("in --skip: 'x', 'y'")),
            (&["-h", "web1,web2"], None),
            (&["-g", "g1,g2"], None),
            (&["-a", "--skip", "web2"], None),
            // A skipped host outside the targeted group is still a known name.
            (&["-g", "g1", "--skip", "web2"], None),
            // Empty names are not typos: `--skip "$UNSET"`, trailing comma.
            (&["-a", "--skip", ""], None),
            (&["-h", "web1,"], None),
        ];
        for (args, want) in cases {
            let args = Args::parse_from([&["sshi"], args].concat());
            let got = Context::new(&args.target, Some(&path)).await;
            match (got.err().map(|e| e.to_string()), want) {
                (None, None) => {}
                (Some(msg), Some(want)) => {
                    assert!(msg.contains(want), "{msg}");
                    assert!(msg.contains("Available hosts: web1, web2"), "{msg}");
                }
                (got, want) => panic!("{:?}: got {got:?}, want {want:?}", args.target),
            }
        }
    }

    /// B36: a missing explicit `-c` path is an error unless the caller allows
    /// it (`init`); the default path (no `-c`) is not affected by this check.
    #[test]
    fn load_config_missing_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let err = load_config(Some(&missing), false).unwrap_err();
        assert!(err.to_string().contains("Config file not found"), "{err}");
        assert!(load_config(Some(&missing), true).unwrap().host.is_empty());
    }

    #[test]
    fn select_named_defaults_and_matches() {
        let entries = vec![
            ("default".to_string(), 1),
            ("extra".to_string(), 2),
            ("default".to_string(), 3),
        ];
        fn get(e: &(String, i32)) -> Option<&str> {
            Some(e.0.as_str())
        }

        // No names → fall back to "default" (matches both entries named default).
        let got: Vec<i32> = select_named(&entries, get, &[], Some("default"), "x")
            .iter()
            .map(|e| e.1)
            .collect();
        assert_eq!(got, vec![1, 3]);

        // Explicit name selects only that entry.
        let got: Vec<i32> =
            select_named(&entries, get, &["extra".to_string()], Some("default"), "x")
                .iter()
                .map(|e| e.1)
                .collect();
        assert_eq!(got, vec![2]);

        // No names and no default → empty (sync semantics).
        assert!(select_named(&entries, get, &[], None, "x").is_empty());

        // Unknown name → empty.
        assert!(select_named(&entries, get, &["nope".to_string()], None, "x").is_empty());
    }

    #[test]
    fn filter_skipped_removes_named_hosts() {
        let h1 = Arc::new(host("h1"));
        let h2 = Arc::new(host("h2"));
        let h3 = Arc::new(host("h3"));
        let all: Vec<Arc<HostEntry>> = vec![h1, h2, h3];

        let kept = filter_skipped(all.clone(), &["h2".to_string()]);
        let names: Vec<&str> = kept.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["h1", "h3"]);

        // unknown skip is a no-op
        let kept = filter_skipped(all.clone(), &["nope".to_string()]);
        assert_eq!(kept.len(), 3);

        // skip-all yields empty
        let kept = filter_skipped(all, &["h1".into(), "h2".into(), "h3".into()]);
        assert!(kept.is_empty());
    }

    #[cfg(feature = "tui")]
    #[test]
    fn from_tui_parts_shares_appconfig_arc_with_caller() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::schema::AppConfig::default();
        cfg.settings.state_dir = Some(dir.path().to_path_buf());
        let cfg = Arc::new(cfg);
        let ctx = Context::from_tui_parts(
            Arc::clone(&cfg),
            None,
            TargetMode::All,
            false,
            30,
            Vec::new(),
            None,
        )
        .unwrap();
        // The Context's `config` field is the SAME Arc — `from_tui_parts` did
        // not deep-clone the AppConfig. This is the perf intent behind G2.
        assert_eq!(Arc::strong_count(&cfg), 2);
        assert!(std::ptr::eq(Arc::as_ptr(&ctx.config), Arc::as_ptr(&cfg)));
    }
}
