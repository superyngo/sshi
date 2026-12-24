//! Unified field schema for the Config tab.
//!
//! Single source of truth for both right-panel inline editing and entry-form
//! popups. Two free functions per entry kind:
//!
//! - `fields(entry) -> Vec<FieldDescriptor>` — what to render and what `key` to
//!   pass to `apply()`. Optional fields (proxy_jump, mode, source) are ALWAYS
//!   included; they render with an empty `display_value` when unset.
//! - `apply(entry, key, val) -> ()` — write `val` (raw form) into the field
//!   identified by `key`. Unknown keys are no-ops.
//!
//! ### Raw vs display contract
//! `display_value` on `FieldDescriptor` is human-formatted (`"(none)"`,
//! `"[a, b]"`). `apply()` accepts the **raw** form: empty string for unset
//! optionals; for Vec keys the input is either bracketed display (`"[a, b]"`,
//! `"(none)"`) or a comma-joined string — `parse_bracket_list()` normalises
//! both, so callers can safely pass display values for Vec keys.
//!
//! ### Path key
//! Check.path entries are keyed by index: `path:0`, `path:1`, … Indices are
//! stable for the duration of a single edit (no reorder happens between
//! `fields()` and `apply()` within one mutation).

use std::num::NonZeroUsize;

use crate::config::schema::{
    AppConfig, CheckEntry, ConflictStrategy, HostEntry, Settings, ShellType, SyncEntry,
};

// ── Field descriptor types ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum FieldKind {
    U64,
    Bool,
    String,
    OptionalString,
    Enum {
        variants: Vec<&'static str>,
    },
    VecString,
    #[allow(dead_code)]
    VecCheckPath,
    /// Fixed multi-select for `Check.enabled`.
    CheckEnabled,
    ShellEnum,
}

#[derive(Debug, Clone)]
pub struct FieldDescriptor {
    pub key: String,
    pub display_value: String,
    pub kind: FieldKind,
    pub editable: bool,
}

impl FieldDescriptor {
    pub fn scalar(key: &str, value: String, kind: FieldKind) -> Self {
        Self {
            key: key.to_string(),
            display_value: value,
            kind,
            editable: true,
        }
    }

    pub fn readonly(key: &str, value: String) -> Self {
        Self {
            key: key.to_string(),
            display_value: value,
            kind: FieldKind::String,
            editable: false,
        }
    }

    pub fn vec_field(key: &str, display: String, kind: FieldKind) -> Self {
        Self {
            key: key.to_string(),
            display_value: display,
            kind,
            editable: true,
        }
    }
}

// ── Constants ────────────────────────────────────────────────────────────────

pub use crate::config::schema::DEFAULT_CHECK_ENABLED as CHECK_ENABLED_OPTIONS;

// ── Field definitions (canonical) ────────────────────────────────────────────

pub fn settings_fields(s: &Settings) -> Vec<FieldDescriptor> {
    let mut f = vec![
        FieldDescriptor::scalar(
            "default_timeout",
            format!("{}s", s.default_timeout),
            FieldKind::U64,
        ),
        FieldDescriptor::scalar(
            "data_retention_days",
            format!("{}d", s.data_retention_days),
            FieldKind::U64,
        ),
        FieldDescriptor::scalar(
            "conflict_strategy",
            format!("{:?}", s.conflict_strategy).to_lowercase(),
            FieldKind::Enum {
                variants: vec!["newest", "skip"],
            },
        ),
        FieldDescriptor::scalar(
            "max_concurrency",
            s.max_concurrency.to_string(),
            FieldKind::U64,
        ),
        FieldDescriptor::scalar(
            "max_per_host_concurrency",
            s.max_per_host_concurrency.to_string(),
            FieldKind::U64,
        ),
        FieldDescriptor::scalar(
            "state_dir",
            s.state_dir
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            FieldKind::OptionalString,
        ),
        FieldDescriptor::scalar(
            "default_output_format",
            s.default_output_format.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
    ];
    f.push(FieldDescriptor::vec_field(
        "skipped_hosts",
        fmt_vec(&s.skipped_hosts),
        FieldKind::VecString,
    ));
    f
}

pub fn host_fields(h: &HostEntry) -> Vec<FieldDescriptor> {
    vec![
        FieldDescriptor::scalar("name", h.name.clone(), FieldKind::String),
        FieldDescriptor::scalar("ssh_host", h.ssh_host.clone(), FieldKind::String),
        FieldDescriptor::scalar("shell", h.shell.to_string(), FieldKind::ShellEnum),
        FieldDescriptor::vec_field("groups", fmt_vec(&h.groups), FieldKind::VecString),
        FieldDescriptor::scalar(
            "proxy_jump",
            h.proxy_jump.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
    ]
}

pub fn check_fields(c: &CheckEntry) -> Vec<FieldDescriptor> {
    let mut f = vec![
        FieldDescriptor::scalar(
            "name",
            c.name.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
        FieldDescriptor::vec_field("enabled", fmt_vec(&c.enabled), FieldKind::CheckEnabled),
    ];
    for (i, p) in c.path.iter().enumerate() {
        f.push(FieldDescriptor::readonly(
            &format!("path:{i}"),
            format!("{} → {} (read-only)", p.label, p.path),
        ));
    }
    f
}

pub fn sync_fields(s: &SyncEntry) -> Vec<FieldDescriptor> {
    vec![
        FieldDescriptor::scalar(
            "name",
            s.name.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
        FieldDescriptor::vec_field("paths", fmt_vec(&s.paths), FieldKind::VecString),
        FieldDescriptor::scalar("recursive", s.recursive.to_string(), FieldKind::Bool),
        FieldDescriptor::scalar(
            "mode",
            s.mode.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
        FieldDescriptor::scalar(
            "source",
            s.source.clone().unwrap_or_default(),
            FieldKind::OptionalString,
        ),
    ]
}

// ── Apply (key-routed, complete) ────────────────────────────────────────────

pub fn apply_settings(config: &mut AppConfig, key: &str, val: &str) -> Result<(), String> {
    let s = &mut config.settings;
    match key {
        "default_timeout" => {
            let stripped = strip_suffix(val.trim(), 's').trim();
            let v = stripped.parse::<u64>().map_err(|_| {
                format!("Invalid timeout '{val}': expected a positive integer (seconds)")
            })?;
            s.default_timeout = v;
        }
        "data_retention_days" => {
            let stripped = strip_suffix(val.trim(), 'd').trim();
            let v = stripped.parse::<u64>().map_err(|_| {
                format!("Invalid retention days '{val}': expected a positive integer (days)")
            })?;
            s.data_retention_days = v;
        }
        "conflict_strategy" => {
            s.conflict_strategy = match val {
                "skip" => ConflictStrategy::Skip,
                _ => ConflictStrategy::Newest,
            };
        }
        "max_concurrency" => {
            let trimmed = val.trim();
            let v = trimmed.parse::<NonZeroUsize>().map_err(|_| {
                format!("Invalid max concurrency '{val}': expected a positive integer")
            })?;
            s.max_concurrency = v.get();
        }
        "max_per_host_concurrency" => {
            let trimmed = val.trim();
            let v = trimmed.parse::<NonZeroUsize>().map_err(|_| {
                format!("Invalid max per-host concurrency '{val}': expected a positive integer")
            })?;
            s.max_per_host_concurrency = v.get();
        }
        "state_dir" => {
            s.state_dir = if val.is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(val))
            };
        }
        "default_output_format" => {
            s.default_output_format = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        }
        "skipped_hosts" => s.skipped_hosts = parse_bracket_list(val),
        _ => {}
    }
    Ok(())
}

pub fn apply_host(host: &mut HostEntry, key: &str, val: &str) {
    match key {
        "name" => host.name = val.to_string(),
        "ssh_host" => host.ssh_host = val.to_string(),
        "shell" => {
            host.shell = match val {
                "powershell" => ShellType::PowerShell,
                "cmd" => ShellType::Cmd,
                _ => ShellType::Sh,
            };
        }
        "groups" => host.groups = parse_bracket_list(val),
        "proxy_jump" => {
            host.proxy_jump = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        }
        _ => {}
    }
}

pub fn apply_check(check: &mut CheckEntry, key: &str, val: &str) {
    match key {
        "name" => check.name = opt_string(val),
        "enabled" => check.enabled = parse_bracket_list(val),
        k if k.starts_with("path:") => {
            // path entries are edited via dedicated form, not single-string apply.
        }
        _ => {}
    }
}

pub fn apply_sync(sync: &mut SyncEntry, key: &str, val: &str) {
    match key {
        "name" => sync.name = opt_string(val),
        "paths" => sync.paths = parse_bracket_list(val),
        "recursive" => sync.recursive = val == "true",
        "mode" => {
            sync.mode = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            }
        }
        "source" => {
            sync.source = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            }
        }
        _ => {}
    }
}

// ── Helpers (shared) ─────────────────────────────────────────────────────────

/// Empty string → None, otherwise Some(trimmed-as-is).
fn opt_string(val: &str) -> Option<String> {
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

pub fn fmt_vec(v: &[String]) -> String {
    if v.is_empty() {
        "(none)".to_string()
    } else {
        let items: Vec<String> = v.iter().map(|s| quote_item(s)).collect();
        format!("[{}]", items.join(", "))
    }
}

/// B107: quote an item that would not survive [`parse_bracket_list`] bare.
fn quote_item(s: &str) -> String {
    let bare = !s.is_empty()
        && s != "(none)"
        && s != "(unscoped)"
        && !s.contains(',')
        && !s.starts_with('"')
        && s.trim() == s;
    if bare {
        s.to_string()
    } else {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Inverse of [`fmt_vec`]: one outer bracket pair, comma-separated, items
/// optionally quoted.
pub fn parse_bracket_list(s: &str) -> Vec<String> {
    let inner = s
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(s);
    if inner.is_empty() || inner == "(none)" || inner == "(unscoped)" {
        return vec![];
    }
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let quoted = chars.next_if_eq(&'"').is_some();
        let mut item = String::new();
        if quoted {
            while let Some(c) = chars.next() {
                match c {
                    '\\' => item.extend(chars.next()),
                    '"' => break,
                    c => item.push(c),
                }
            }
        }
        let mut rest = String::new();
        while let Some(c) = chars.next_if(|&c| c != ',') {
            rest.push(c);
        }
        item.push_str(rest.trim());
        if quoted || !item.is_empty() {
            out.push(item);
        }
        if chars.next().is_none() {
            return out;
        }
    }
}

fn strip_suffix(s: &str, c: char) -> &str {
    s.strip_suffix(c).unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::CheckPath;

    /// B107: list values survive the form's string form.
    #[test]
    fn list_values_round_trip() {
        let items: Vec<String> = [
            "/data/a,b",
            "/x/[ab]",
            "[y]",
            " pad ",
            "\"q\",\\",
            "(none)",
            "plain",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(parse_bracket_list(&fmt_vec(&items)), items);
        assert_eq!(fmt_vec(&["a".into(), "b".into()]), "[a, b]");
    }

    fn empty_host() -> HostEntry {
        HostEntry {
            name: "h1".into(),
            ssh_host: "1.2.3.4".into(),
            shell: ShellType::Sh,
            groups: vec![],
            proxy_jump: None,
        }
    }

    fn empty_check() -> CheckEntry {
        CheckEntry {
            name: None,
            id: "c1".into(),
            enabled: vec![],
            path: vec![],
        }
    }

    fn empty_sync() -> SyncEntry {
        SyncEntry {
            name: None,
            id: "s1".into(),
            paths: vec![],
            recursive: false,
            mode: None,
            source: None,
        }
    }

    #[test]
    fn host_groups_round_trip_via_apply() {
        let mut h = empty_host();
        apply_host(&mut h, "groups", "[a, b, c]");
        assert_eq!(h.groups, vec!["a", "b", "c"]);

        // Display value form also accepted.
        apply_host(&mut h, "groups", "(none)");
        assert!(h.groups.is_empty());
    }

    #[test]
    fn host_proxy_jump_empty_clears() {
        let mut h = empty_host();
        apply_host(&mut h, "proxy_jump", "bastion");
        assert_eq!(h.proxy_jump.as_deref(), Some("bastion"));
        apply_host(&mut h, "proxy_jump", "");
        assert_eq!(h.proxy_jump, None);
    }

    #[test]
    fn check_enabled_and_name_apply() {
        let mut c = empty_check();
        apply_check(&mut c, "enabled", "[online, cpu_load]");
        assert_eq!(c.enabled, vec!["online", "cpu_load"]);
        apply_check(&mut c, "name", "default");
        assert_eq!(c.name.as_deref(), Some("default"));
        apply_check(&mut c, "name", "");
        assert_eq!(c.name, None);
    }

    #[test]
    fn sync_paths_and_name_apply() {
        let mut s = empty_sync();
        apply_sync(&mut s, "paths", "[/etc, /var/log]");
        assert_eq!(s.paths, vec!["/etc", "/var/log"]);
        apply_sync(&mut s, "name", "dotfiles");
        assert_eq!(s.name.as_deref(), Some("dotfiles"));
    }

    #[test]
    fn host_fields_always_includes_proxy_jump() {
        let h = empty_host();
        let f = host_fields(&h);
        assert!(f.iter().any(|d| d.key == "proxy_jump"));
    }

    #[test]
    fn check_enabled_kind_is_check_enabled() {
        let c = empty_check();
        let f = check_fields(&c);
        let enabled = f.iter().find(|d| d.key == "enabled").unwrap();
        assert!(matches!(enabled.kind, FieldKind::CheckEnabled));
    }

    #[test]
    fn check_path_keys_are_indexed() {
        let mut c = empty_check();
        c.path = vec![
            CheckPath {
                label: "a".into(),
                path: "/a".into(),
            },
            CheckPath {
                label: "a".into(),
                path: "/b".into(),
            }, // duplicate label OK
        ];
        let f = check_fields(&c);
        assert!(f
            .iter()
            .any(|d| d.key == "path:0" && !d.editable && d.display_value.contains("(read-only)")));
        assert!(f
            .iter()
            .any(|d| d.key == "path:1" && !d.editable && d.display_value.contains("(read-only)")));
    }

    #[test]
    fn apply_settings_numeric_validation() {
        let mut config = AppConfig::default();
        // Bad numbers return Err
        assert!(apply_settings(&mut config, "default_timeout", "abc").is_err());
        assert!(apply_settings(&mut config, "default_timeout", "-1").is_err());
        assert!(apply_settings(&mut config, "data_retention_days", "bad").is_err());
        assert!(apply_settings(&mut config, "max_concurrency", "xyz").is_err());
        assert!(apply_settings(&mut config, "max_per_host_concurrency", "foo").is_err());

        // Good numbers return Ok and update settings
        assert!(apply_settings(&mut config, "default_timeout", "15s").is_ok());
        assert_eq!(config.settings.default_timeout, 15);
        assert!(apply_settings(&mut config, "default_timeout", "42").is_ok());
        assert_eq!(config.settings.default_timeout, 42);

        assert!(apply_settings(&mut config, "data_retention_days", "90d").is_ok());
        assert_eq!(config.settings.data_retention_days, 90);

        assert!(apply_settings(&mut config, "max_concurrency", "8").is_ok());
        assert_eq!(config.settings.max_concurrency, 8);

        assert!(apply_settings(&mut config, "max_per_host_concurrency", "3").is_ok());
        assert_eq!(config.settings.max_per_host_concurrency, 3);

        // B102: 0 is refused and the old value stays.
        for key in ["max_concurrency", "max_per_host_concurrency"] {
            assert!(apply_settings(&mut config, key, "0").is_err(), "{key}");
        }
        assert_eq!(config.settings.max_concurrency, 8);
        assert_eq!(config.settings.max_per_host_concurrency, 3);
        assert!(apply_settings(&mut config, "max_concurrency", "1").is_ok());
        assert!(apply_settings(&mut config, "max_per_host_concurrency", "1").is_ok());
    }
}
