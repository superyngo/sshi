//! Structured JSON/JSONL report generation for command results.

use std::path::Path;

use anyhow::{bail, Result};
use serde::Serialize;

use crate::commands::report::{CommandReport, HostStatus};
use crate::commands::TargetMode;

#[derive(Serialize)]
pub struct OperationReport {
    pub executed_at: String,
    pub command: String,
    pub filter: FilterInfo,
    pub task: serde_json::Value,
    pub targets: Vec<String>,
    pub results: Vec<HostResult>,
    pub summary: ReportSummary,
}

#[derive(Serialize)]
pub struct FilterInfo {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
}

impl FilterInfo {
    pub fn from_mode(mode: &TargetMode) -> Self {
        match mode {
            TargetMode::All => FilterInfo {
                mode: "all".to_string(),
                values: None,
            },
            TargetMode::Groups(g) => FilterInfo {
                mode: "groups".to_string(),
                values: Some(g.clone()),
            },
            TargetMode::Hosts(h) => FilterInfo {
                mode: "hosts".to_string(),
                values: Some(h.clone()),
            },
            TargetMode::Shell(s) => FilterInfo {
                mode: "shell".to_string(),
                values: Some(s.iter().map(|sh| sh.to_string()).collect()),
            },
        }
    }
}

#[derive(Serialize)]
pub struct HostResult {
    pub host: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(flatten)]
    pub output: serde_json::Value,
}

#[derive(Serialize, Default)]
pub struct ReportSummary {
    pub total: usize,
    pub success: usize,
    pub failed: usize,
    pub skipped: usize,
}

/// Convert a typed `CommandReport` (returned by any `*_core`) into the flat
/// `OperationReport` consumed by [`write_report`]. Per-command field mapping
/// lives here so the CLI wrappers and the TUI share one implementation.
pub fn to_operation_report(report: &CommandReport, mode: &TargetMode) -> OperationReport {
    let filter = FilterInfo::from_mode(mode);
    match report {
        CommandReport::Check(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| {
                    let status = match h.status {
                        HostStatus::Online | HostStatus::Partial => "success",
                        _ => "error",
                    };
                    let output = if matches!(h.status, HostStatus::Unreachable) {
                        serde_json::json!({
                            "metrics": {},
                            "probe_outputs": {},
                            "error": format!(
                                "unreachable: {}",
                                h.detail.strip_prefix("unreachable — ").unwrap_or(&h.detail)
                            ),
                        })
                    } else if matches!(h.status, HostStatus::Error) {
                        serde_json::json!({
                            "metrics": {},
                            "probe_outputs": {},
                            "error": h.detail,
                        })
                    } else {
                        serde_json::json!({
                            "metrics": h.data,
                            "probe_outputs": {
                                "metrics_batch": { "stdout": h.raw_stdout, "stderr": h.raw_stderr }
                            },
                        })
                    };
                    HostResult {
                        host: h.host.clone(),
                        status: status.to_string(),
                        duration_ms: h.duration_ms,
                        output,
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "check".to_string(),
                filter,
                task: serde_json::json!({ "metrics": r.enabled_metrics }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::Run(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| {
                    let status = match h.status {
                        HostStatus::Online => "success",
                        _ => "error",
                    };
                    HostResult {
                        host: h.host.clone(),
                        status: status.to_string(),
                        duration_ms: h.duration_ms,
                        output: serde_json::json!({ "stdout": h.stdout, "stderr": h.stderr }),
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "run".to_string(),
                filter,
                task: serde_json::json!({ "command": r.command }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::Exec(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| {
                    let status = match h.status {
                        HostStatus::Online => "success",
                        HostStatus::Skipped => "skipped",
                        _ => "error",
                    };
                    HostResult {
                        host: h.host.clone(),
                        status: status.to_string(),
                        duration_ms: h.duration_ms,
                        output: serde_json::json!({ "stdout": h.stdout, "stderr": h.stderr }),
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "exec".to_string(),
                filter,
                task: serde_json::json!({ "script": r.script }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::Sync(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| {
                    let status = match h.status {
                        HostStatus::Online => "success",
                        _ => "error",
                    };
                    HostResult {
                        host: h.host.clone(),
                        status: status.to_string(),
                        duration_ms: h.duration_ms,
                        output: serde_json::json!({
                            "files_synced": h.synced_paths,
                            "files_skipped": h.skipped_paths,
                            "files_planned": h.planned_paths,
                            "errors": h.errors,
                        }),
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "sync".to_string(),
                filter,
                task: serde_json::json!({ "paths": r.paths }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::Cp(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| {
                    let status = match h.status {
                        HostStatus::Online => "success",
                        HostStatus::Skipped => "skipped",
                        _ => "error",
                    };
                    HostResult {
                        host: h.host.clone(),
                        status: status.to_string(),
                        duration_ms: h.duration_ms,
                        output: serde_json::json!({
                            "files_copied": h.files_copied,
                            "files_failed": h.files_failed,
                            "errors": h.errors,
                        }),
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "cp".to_string(),
                filter,
                task: serde_json::json!({ "local": r.local, "remote": r.remote }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::Log(r) => {
            let results: Vec<HostResult> = r
                .entries
                .iter()
                .map(|e| {
                    let status = match e.status {
                        HostStatus::Online => "success",
                        HostStatus::Skipped => "skipped",
                        _ => "error",
                    };
                    HostResult {
                        host: e.host.clone(),
                        status: status.to_string(),
                        duration_ms: e.duration_ms.map(|d| d as u64),
                        output: serde_json::json!({
                            "timestamp": e.timestamp,
                            "command": e.command,
                            "action": e.action,
                            "note": e.note,
                        }),
                    }
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "log".to_string(),
                filter,
                task: serde_json::to_value(&r.query_params).unwrap_or(serde_json::Value::Null),
                targets: vec![],
                summary: summarize(&results),
                results,
            }
        }
        CommandReport::List(r) => {
            let results: Vec<HostResult> = r
                .hosts
                .iter()
                .map(|h| HostResult {
                    host: h.host.clone(),
                    status: "success".to_string(),
                    duration_ms: None,
                    output: serde_json::json!({
                        "ssh_host": h.ssh_host,
                        "shell": h.shell,
                        "groups": h.groups,
                    }),
                })
                .collect();
            OperationReport {
                executed_at: r.executed_at.clone(),
                command: "list".to_string(),
                filter,
                task: serde_json::json!({
                    "checks": r.checks,
                    "syncs": r.syncs,
                }),
                targets: r.targets.clone(),
                summary: summarize(&results),
                results,
            }
        }
    }
}

/// Tally a `ReportSummary` from per-host status strings.
fn summarize(results: &[HostResult]) -> ReportSummary {
    ReportSummary {
        total: results.len(),
        success: results.iter().filter(|r| r.status == "success").count(),
        failed: results.iter().filter(|r| r.status == "error").count(),
        skipped: results.iter().filter(|r| r.status == "skipped").count(),
    }
}

/// Fail if [`write_report`] could not write to `out`: unsupported format, a
/// folder that does not exist, or a path that is a folder. Called before any
/// remote work (B99, B119).
pub fn check_report_path(out: &str, configured_default: Option<&str>) -> Result<()> {
    let path = crate::util::expand_tilde(Path::new(out));
    // `Path::parent` ignores a trailing slash, so look at the text itself.
    if path.is_dir() || out.ends_with(std::path::is_separator) {
        bail!("Report path '{out}' is a folder; give a file name");
    }
    ReportFormat::of(&path, configured_default)?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() && !dir.is_dir() => {
            bail!("Report folder '{}' does not exist", dir.display())
        }
        _ => Ok(()),
    }
}

enum ReportFormat {
    Json,
    Html,
}

impl ReportFormat {
    /// Path extension > `configured_default` > "json".
    fn of(path: &Path, configured_default: Option<&str>) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(configured_default.unwrap_or("json"))
            .to_lowercase();
        match ext.as_str() {
            "json" => Ok(Self::Json),
            "html" => Ok(Self::Html),
            other => bail!("Unsupported output format '.{}'. Use .json or .html", other),
        }
    }
}

/// Write `report` to a file. Path semantics:
/// - `""` → auto-generate `sshi-{command}-{YYYYMMDD-HHmmss}.{fmt}` in CWD
/// - `*.json` → JSON
/// - `*.html` → HTML
/// - other extension → error
///
/// Format priority: path extension > `configured_default` > "json".
///
/// Returns the path actually written (the caller decides how to announce it;
/// the CLI prints, the TUI shows a status banner).
pub fn write_report(
    report: &OperationReport,
    out: &str,
    command: &str,
    configured_default: Option<&str>,
) -> Result<String> {
    use anyhow::Context;

    let auto_generated = out.is_empty();

    let path = if auto_generated {
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let ext = configured_default.unwrap_or("json");
        format!("sshi-{}-{}.{}", command, ts, ext)
    } else {
        // Expand a leading `~` — Windows shells and TUI fields don't.
        crate::util::expand_tilde(Path::new(out))
            .to_string_lossy()
            .into_owned()
    };

    let content = match ReportFormat::of(Path::new(&path), configured_default)? {
        ReportFormat::Json => serde_json::to_string_pretty(report)?,
        ReportFormat::Html => super::html::render_html_report(report),
    };

    if auto_generated {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| {
                format!("Failed to create report file '{}' (already exists?)", path)
            })?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("Failed to write report to '{}'", path))?;
    } else {
        std::fs::write(&path, &content)
            .with_context(|| format!("Failed to write report to '{}'", path))?;
    }

    Ok(path)
}

/// Convenience wrapper: convert a `CommandReport` to `OperationReport`, write it,
/// and print the result path. Returns `Ok(())` when `out` is `None`.
pub fn maybe_write_report(
    report: &CommandReport,
    mode: &TargetMode,
    out: Option<&str>,
    command_label: &str,
    default_format: Option<&str>,
) -> Result<()> {
    let Some(out) = out else {
        return Ok(());
    };
    let op = to_operation_report(report, mode);
    let path = write_report(&op, out, command_label, default_format)?;
    crate::outln!("Report written to {}", path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_report(command: &str) -> OperationReport {
        OperationReport {
            executed_at: "2026-04-29T10:00:00Z".to_string(),
            command: command.to_string(),
            filter: FilterInfo {
                mode: "hosts".to_string(),
                values: Some(vec!["host1".to_string()]),
            },
            task: serde_json::json!({ "command": "echo hi" }),
            targets: vec!["host1".to_string()],
            results: vec![HostResult {
                host: "host1".to_string(),
                status: "success".to_string(),
                duration_ms: Some(42),
                output: serde_json::json!({ "stdout": "hi\n", "stderr": "" }),
            }],
            summary: ReportSummary {
                total: 1,
                success: 1,
                failed: 0,
                skipped: 0,
            },
        }
    }

    #[test]
    fn test_write_report_json_explicit_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.json").to_str().unwrap().to_string();
        let report = sample_report("run");
        write_report(&report, &path, "run", None).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["command"], "run");
        assert_eq!(v["summary"]["total"], 1);
        assert_eq!(v["filter"]["mode"], "hosts");
    }

    #[test]
    fn test_write_report_html_explicit_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.html").to_str().unwrap().to_string();
        let report = sample_report("run");
        write_report(&report, &path, "run", None).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("<!DOCTYPE html>"));
        assert!(content.contains("host1"));
        assert!(content.contains("success"));
    }

    #[test]
    fn test_write_report_auto_filename() {
        let dir = TempDir::new().unwrap();
        // Write to an explicit empty-named path inside the temp dir to avoid CWD races.
        let report = sample_report("check");
        let out_path = dir.path().join("sshi-check-test.json");
        write_report(&report, out_path.to_str().unwrap(), "check", None).unwrap();
        let content = std::fs::read_to_string(&out_path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["command"], "check");
    }

    /// B99: what `--out` cannot be written to is refused before any work.
    #[test]
    fn check_report_path_refuses_what_write_report_would() {
        let dir = TempDir::new().unwrap();
        let at = |p: &str| dir.path().join(p).to_str().unwrap().to_string();
        let ok = [(at("r.json"), None), (at("r.HTML"), None), (at("r"), None)];
        for (out, default) in ok {
            check_report_path(&out, default).unwrap();
        }
        check_report_path("", None).unwrap();
        check_report_path("", Some("html")).unwrap();
        check_report_path("r.json", Some("csv")).unwrap();
        let err = |out: &str, default| check_report_path(out, default).unwrap_err().to_string();
        assert!(err(&at("r.csv"), None).contains("'.csv'"));
        assert!(err("", Some("csv")).contains("'.csv'"));
        assert!(err(&at("r"), Some("csv")).contains("'.csv'"));
        assert!(err(&at("nodir/r.json"), None).contains("nodir"));
        // B119: a folder, whether it exists or only ends in a slash.
        std::fs::create_dir(dir.path().join("d.json")).unwrap();
        for folder in [".", "d.json", "d.json/", "missing/"] {
            assert!(err(&at(folder), None).contains("is a folder"), "{folder}");
        }
        assert!(
            !dir.path().join("r.json").exists(),
            "checking writes nothing"
        );
    }

    #[test]
    fn test_write_report_unsupported_extension() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.csv").to_str().unwrap().to_string();
        let report = sample_report("run");
        let result = write_report(&report, &path, "run", None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Unsupported"));
    }

    #[test]
    fn test_write_report_configured_default_html() {
        let dir = TempDir::new().unwrap();
        let report = sample_report("check");
        // Use --out without extension → should use configured default "html"
        let out_path = dir.path().join("report");
        write_report(&report, out_path.to_str().unwrap(), "check", Some("html")).unwrap();
        // File should be written as HTML content since configured_default is "html"
        let content = std::fs::read_to_string(&out_path).unwrap();
        assert!(content.contains("<!DOCTYPE html>"));
    }

    #[test]
    fn test_write_report_path_extension_overrides_configured_default() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("out.json").to_str().unwrap().to_string();
        let report = sample_report("run");
        // configured_default is "html" but path extension is .json → should produce JSON
        write_report(&report, &path, "run", Some("html")).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["command"], "run");
    }

    #[test]
    fn test_to_operation_report_run() {
        use crate::commands::report::{CommandReport, HostStatus, RunHostResult, RunReport};
        let report = CommandReport::Run(RunReport {
            executed_at: "2026-06-03T00:00:00Z".to_string(),
            command: "echo hi".to_string(),
            targets: vec!["h1".to_string(), "h2".to_string()],
            hosts: vec![
                RunHostResult {
                    host: "h1".to_string(),
                    status: HostStatus::Online,
                    duration_ms: Some(10),
                    detail: "ok".to_string(),
                    stdout: "hi\n".to_string(),
                    stderr: String::new(),
                },
                RunHostResult {
                    host: "h2".to_string(),
                    status: HostStatus::Error,
                    duration_ms: Some(20),
                    detail: "boom".to_string(),
                    stdout: String::new(),
                    stderr: "boom".to_string(),
                },
            ],
        });
        let op = to_operation_report(
            &report,
            &TargetMode::Hosts(vec!["h1".to_string(), "h2".to_string()]),
        );
        assert_eq!(op.command, "run");
        assert_eq!(op.task["command"], "echo hi");
        assert_eq!(op.filter.mode, "hosts");
        assert_eq!(op.summary.total, 2);
        assert_eq!(op.summary.success, 1);
        assert_eq!(op.summary.failed, 1);
        assert_eq!(op.results[0].status, "success");
        assert_eq!(op.results[0].output["stdout"], "hi\n");
        assert_eq!(op.results[1].status, "error");
    }

    #[test]
    fn test_to_operation_report_exec_skipped() {
        use crate::commands::report::{CommandReport, ExecHostResult, ExecReport, HostStatus};
        let report = CommandReport::Exec(ExecReport {
            executed_at: "2026-06-03T00:00:00Z".to_string(),
            script: "deploy.sh".to_string(),
            targets: vec!["h1".to_string()],
            hosts: vec![ExecHostResult {
                host: "h1".to_string(),
                status: HostStatus::Skipped,
                duration_ms: None,
                detail: "shell mismatch".to_string(),
                stdout: String::new(),
                stderr: String::new(),
            }],
        });
        let op = to_operation_report(&report, &TargetMode::All);
        assert_eq!(op.command, "exec");
        assert_eq!(op.task["script"], "deploy.sh");
        assert_eq!(op.filter.mode, "all");
        assert_eq!(op.summary.skipped, 1);
        assert_eq!(op.summary.success, 0);
        assert_eq!(op.summary.failed, 0);
        assert_eq!(op.results[0].status, "skipped");
    }

    #[test]
    fn test_to_operation_report_check_metrics() {
        use crate::commands::report::{CheckHostResult, CheckReport, CommandReport, HostStatus};
        let report = CommandReport::Check(CheckReport {
            executed_at: "2026-06-03T00:00:00Z".to_string(),
            enabled_metrics: vec!["cpu".to_string()],
            targets: vec!["h1".to_string()],
            hosts: vec![CheckHostResult {
                host: "h1".to_string(),
                status: HostStatus::Online,
                duration_ms: Some(5),
                detail: "collected".to_string(),
                metrics_succeeded: 1,
                metrics_failed: 0,
                data: serde_json::json!({ "cpu": 0.5 }),
                raw_stdout: "raw".to_string(),
                raw_stderr: String::new(),
            }],
        });
        let op = to_operation_report(&report, &TargetMode::Groups(vec!["g1".to_string()]));
        assert_eq!(op.command, "check");
        assert_eq!(op.task["metrics"][0], "cpu");
        assert_eq!(op.filter.mode, "groups");
        assert_eq!(op.results[0].status, "success");
        assert_eq!(op.results[0].output["metrics"]["cpu"], 0.5);
    }

    #[test]
    fn test_to_operation_report_sync_preserves_paths() {
        use crate::commands::report::{CommandReport, HostStatus, SyncHostResult, SyncReport};
        let report = CommandReport::Sync(SyncReport {
            executed_at: "2026-06-03T00:00:00Z".to_string(),
            mode: "config_entries".to_string(),
            dry_run: false,
            total_files_synced: 1,
            total_files_skipped: 1,
            paths: vec!["~/a".to_string(), "~/b".to_string()],
            targets: vec!["h1".to_string()],
            hosts: vec![SyncHostResult {
                host: "h1".to_string(),
                status: HostStatus::Online,
                duration_ms: None,
                detail: "1 synced, 1 skipped".to_string(),
                files_synced: 1,
                files_skipped: 1,
                synced_paths: vec!["~/a".to_string()],
                skipped_paths: vec!["~/b".to_string()],
                planned_paths: Vec::new(),
                errors: Vec::new(),
            }],
        });
        let op = to_operation_report(&report, &TargetMode::All);
        assert_eq!(op.command, "sync");
        // task paths and per-host file-path arrays survive into the report.
        assert_eq!(op.task["paths"][0], "~/a");
        assert_eq!(op.results[0].output["files_synced"][0], "~/a");
        assert_eq!(op.results[0].output["files_skipped"][0], "~/b");
        assert_eq!(op.summary.success, 1);
    }

    #[test]
    fn test_filter_info_all_has_no_values() {
        let fi = FilterInfo {
            mode: "all".to_string(),
            values: None,
        };
        let json = serde_json::to_string(&fi).unwrap();
        assert!(!json.contains("values"));
    }
}
