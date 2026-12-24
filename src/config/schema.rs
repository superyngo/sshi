//! Serializable configuration types: hosts, groups, check, and sync entries.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Generate a short stable identifier for a new entry (AD-18).
/// Uses BLAKE3 over (name_bytes + unix_nanos) and takes the first 8 hex chars.
pub fn generate_entry_id(name: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = blake3::Hasher::new();
    hasher.update(name.as_bytes());
    hasher.update(&nanos.to_le_bytes());
    let hash = hasher.finalize();
    let bytes = hash.as_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub settings: Settings,

    #[serde(default)]
    pub host: Vec<Arc<HostEntry>>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check: Vec<CheckEntry>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync: Vec<SyncEntry>,
}

/// The check probe catalog: `(metric key, description)`. The single source for
/// the default `[[check]]` entry, the TUI picker and the new-config template.
pub const DEFAULT_CHECK_ENABLED: &[(&str, &str)] = &[
    ("online", "Check if host is online"),
    ("system_info", "System info (uname / systeminfo)"),
    ("cpu_arch", "CPU architecture"),
    ("memory", "Memory usage"),
    ("swap", "Swap usage"),
    ("disk", "Disk usage"),
    ("cpu_load", "CPU load"),
    ("network", "Network interface info"),
    ("battery", "Battery status"),
    ("ip_address", "IP address"),
];

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            host: Vec::new(),
            check: vec![CheckEntry {
                name: Some("default".to_string()),
                id: String::new(),
                enabled: DEFAULT_CHECK_ENABLED
                    .iter()
                    .map(|(k, _)| (*k).to_string())
                    .collect(),
                path: Vec::new(),
            }],
            sync: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_timeout")]
    pub default_timeout: u64,

    #[serde(default = "default_retention")]
    pub data_retention_days: u64,

    #[serde(default = "default_conflict_strategy")]
    pub conflict_strategy: ConflictStrategy,

    #[serde(default = "default_concurrency", deserialize_with = "at_least_one")]
    pub max_concurrency: usize,

    #[serde(
        default = "default_per_host_concurrency",
        deserialize_with = "at_least_one"
    )]
    pub max_per_host_concurrency: usize,

    /// Hosts to skip during init (persisted across re-init)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_hosts: Vec<String>,

    /// Override the state directory (where sshi.db is stored).
    /// Default: `$XDG_STATE_HOME/sshi`, else ~/.local/state/sshi (Linux),
    /// ~/Library/Application Support/sshi (macOS) or %LOCALAPPDATA%/sshi (Windows)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,

    /// Default output format when --out is used without an extension.
    /// Priority: path extension > this setting > "json".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_output_format: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_timeout: default_timeout(),
            data_retention_days: default_retention(),
            conflict_strategy: default_conflict_strategy(),
            max_concurrency: default_concurrency(),
            max_per_host_concurrency: default_per_host_concurrency(),
            skipped_hosts: Vec::new(),
            state_dir: None,
            default_output_format: None,
        }
    }
}

/// B102: a concurrency limit of 0 would make every task wait forever.
fn at_least_one<'de, D: serde::Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    match usize::deserialize(d)? {
        0 => Err(serde::de::Error::custom("must be at least 1")),
        n => Ok(n),
    }
}

fn default_timeout() -> u64 {
    30
}
fn default_retention() -> u64 {
    90
}
fn default_conflict_strategy() -> ConflictStrategy {
    ConflictStrategy::Newest
}
fn default_concurrency() -> usize {
    10
}
fn default_per_host_concurrency() -> usize {
    4
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ConflictStrategy {
    Newest,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostEntry {
    pub name: String,
    pub ssh_host: String,
    pub shell: ShellType,
    #[serde(default)]
    pub groups: Vec<String>,
    /// Optional first-hop ProxyJump alias. None = direct connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_jump: Option<String>,
}

impl HostEntry {
    /// Create a placeholder entry with default shell, no groups, no proxy.
    /// Used during init when the real shell type hasn't been detected yet.
    pub fn placeholder(name: impl Into<String>, ssh_host: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ssh_host: ssh_host.into(),
            shell: ShellType::Sh,
            groups: Vec::new(),
            proxy_jump: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[clap(rename_all = "lowercase")]
pub enum ShellType {
    Sh,
    #[serde(rename = "powershell")]
    #[clap(name = "powershell")]
    PowerShell,
    Cmd,
}

impl ShellType {
    pub const ALL: [ShellType; 3] = [ShellType::Sh, ShellType::PowerShell, ShellType::Cmd];
    pub const VARIANTS: [&'static str; 3] = ["sh", "powershell", "cmd"];

    pub const fn as_str(&self) -> &'static str {
        match self {
            ShellType::Sh => "sh",
            ShellType::PowerShell => "powershell",
            ShellType::Cmd => "cmd",
        }
    }
}

impl std::fmt::Display for ShellType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.as_str())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckEntry {
    /// Selection key: `check -n <name>` runs this entry. Absent name → only
    /// reachable via a `name = "default"` entry. Also the TUI sidebar label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Stable random identifier (8 hex chars) for TUI persistence references.
    /// Empty string for legacy configs; falls back to vec index.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,

    #[serde(default)]
    pub enabled: Vec<String>,

    #[serde(default)]
    pub path: Vec<CheckPath>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckPath {
    pub path: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncEntry {
    /// Selection key: `sync -n <name>` runs this entry's paths. Also the TUI
    /// sidebar label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Stable random identifier (8 hex chars) for TUI persistence references.
    /// Empty string for legacy configs; falls back to vec index.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,

    pub paths: Vec<String>,
    #[serde(default)]
    pub recursive: bool,
    pub mode: Option<String>,
    /// Fixed source host — bypass automatic source selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl SyncEntry {
    /// `mode` as permission bits: three or four octal digits.
    pub fn mode_bits(&self) -> anyhow::Result<Option<u32>> {
        let Some(mode) = &self.mode else {
            return Ok(None);
        };
        if matches!(mode.len(), 3 | 4) && mode.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Ok(u32::from_str_radix(mode, 8).ok());
        }
        anyhow::bail!("[[sync]] mode \"{mode}\" is not a permission mode such as \"0644\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_per_host_concurrency_default() {
        let settings = Settings::default();
        assert_eq!(settings.max_per_host_concurrency, 4);
    }

    #[test]
    fn test_per_host_concurrency_from_toml() {
        let toml_str = "max_per_host_concurrency = 8";
        let settings: Settings = toml::from_str(toml_str).unwrap();
        assert_eq!(settings.max_per_host_concurrency, 8);
    }

    #[test]
    fn sync_mode_is_three_or_four_octal_digits() {
        let entry = |mode: &str| SyncEntry {
            name: None,
            id: String::new(),
            paths: vec![],
            recursive: false,
            mode: Some(mode.to_string()),
            source: None,
        };
        assert_eq!(entry("0644").mode_bits().unwrap(), Some(0o644));
        assert_eq!(entry("755").mode_bits().unwrap(), Some(0o755));
        for bad in ["", "64", "0888", "+644", "rw-r--r--", "10644"] {
            assert!(entry(bad).mode_bits().is_err(), "{bad}");
        }
    }

    /// B102: a limit of 0 would make every task wait forever.
    #[test]
    fn concurrency_limits_must_be_at_least_one() {
        for key in ["max_concurrency", "max_per_host_concurrency"] {
            let err = toml::from_str::<AppConfig>(&format!("[settings]\n{key} = 0\n"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("line 2") && err.contains("must be at least 1"),
                "{err}"
            );
            assert!(toml::from_str::<AppConfig>(&format!("[settings]\n{key} = 1\n")).is_ok());
        }
    }

    #[test]
    fn test_host_entry_proxy_jump_roundtrip() {
        let entry = HostEntry {
            name: "backend".to_string(),
            ssh_host: "backend".to_string(),
            shell: ShellType::Sh,
            groups: vec![],
            proxy_jump: Some("bastion".to_string()),
        };
        let toml_str = toml::to_string_pretty(&entry).unwrap();
        let parsed: HostEntry = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.proxy_jump.as_deref(), Some("bastion"));
    }

    #[test]
    fn app_config_host_arc_roundtrips_through_toml() {
        let cfg = AppConfig {
            host: vec![
                Arc::new(HostEntry {
                    name: "h1".to_string(),
                    ssh_host: "h1".to_string(),
                    shell: ShellType::Sh,
                    groups: vec!["web".to_string()],
                    proxy_jump: None,
                }),
                Arc::new(HostEntry {
                    name: "h2".to_string(),
                    ssh_host: "h2.example.com".to_string(),
                    shell: ShellType::PowerShell,
                    groups: vec![],
                    proxy_jump: Some("bastion".to_string()),
                }),
            ],
            ..Default::default()
        };
        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: AppConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.host.len(), 2);
        assert_eq!(parsed.host[0].name, "h1");
        assert_eq!(parsed.host[0].groups, vec!["web".to_string()]);
        assert_eq!(parsed.host[1].name, "h2");
        assert_eq!(parsed.host[1].shell, ShellType::PowerShell);
        assert_eq!(parsed.host[1].proxy_jump.as_deref(), Some("bastion"));
    }

    #[test]
    fn arc_host_entry_clone_increments_strong_count_not_deep_clone() {
        let h = Arc::new(HostEntry {
            name: "h1".to_string(),
            ssh_host: "h1".to_string(),
            shell: ShellType::Sh,
            groups: vec!["g".to_string()],
            proxy_jump: None,
        });
        let clones: Vec<Arc<HostEntry>> = (0..5).map(|_| Arc::clone(&h)).collect();
        assert_eq!(Arc::strong_count(&h), 6);
        let base = Arc::as_ptr(&h);
        assert!(clones.iter().all(|c| std::ptr::eq(Arc::as_ptr(c), base)));
        drop(clones);
        assert_eq!(Arc::strong_count(&h), 1);
    }
}
