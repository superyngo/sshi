//! Execute scripts or commands on remote hosts with shell wrapping.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::config::schema::{HostEntry, ShellType};
use crate::host::cancel::CancelFlag;
use crate::host::pool::SshPool;
use crate::host::session_pool::{Interrupted, RemoteOutput};
use crate::host::sftp::UploadAttrs;
use crate::host::shell;
use crate::output::printer;
use crate::output::report::maybe_write_report;
use crate::output::summary::Summary;

use super::fanout::FanOut;
use super::report::{
    default_printer_sink, CommandReport, ExecHostResult, ExecReport, HostOutcome, HostStatus,
    ProgressSink,
};
use super::Context;

/// Resolve the compatible remote shell for a script from its file extension.
pub fn script_extension_to_shell(path: &Path) -> Option<ShellType> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match extension.as_str() {
        "sh" => Some(ShellType::Sh),
        "ps1" => Some(ShellType::PowerShell),
        "bat" | "cmd" => Some(ShellType::Cmd),
        _ => None,
    }
}

/// Pure command core: uploads and executes a script on each host, writes to
/// the operation log, and returns a typed `ExecReport`.
///
/// `dry_run` is handled by the CLI wrapper before calling this.
pub async fn exec_core(
    ctx: &Context,
    script: &str,
    sudo: bool,
    keep: bool,
    progress: Option<&dyn ProgressSink>,
) -> Result<ExecReport> {
    let script_path = crate::util::expand_tilde(Path::new(script));
    if !script_path.exists() {
        bail!("Script not found: {}", script);
    }

    let hosts = ctx.resolve_hosts()?;
    let executed_at = chrono::Utc::now().to_rfc3339();

    let (pool, _connected) = SshPool::setup(
        &hosts,
        ctx.timeout,
        ctx.concurrency(),
        ctx.per_host_concurrency(),
        ctx.auth_sender.clone(),
    )
    .await?;

    ctx.cancel.arm();

    let request = ExecRequest {
        script,
        script_path: &script_path,
        sudo,
        keep,
    };
    exec_on(ctx, &hosts, pool, request, executed_at, progress).await
}

/// What [`exec_on`] runs on each host.
pub(crate) struct ExecRequest<'a> {
    pub script: &'a str,
    pub script_path: &'a Path,
    pub sudo: bool,
    pub keep: bool,
}

/// [`exec_core`] after connecting: everything that works on the pool.
pub(crate) async fn exec_on(
    ctx: &Context,
    hosts: &[Arc<HostEntry>],
    pool: SshPool,
    request: ExecRequest<'_>,
    executed_at: String,
    progress: Option<&dyn ProgressSink>,
) -> Result<ExecReport> {
    let ExecRequest {
        script,
        script_path,
        sudo,
        keep,
    } = request;
    let compatible_shell = script_extension_to_shell(script_path);
    let targets: Vec<String> = hosts.iter().map(|h| h.name.clone()).collect();
    let mut host_results: Vec<ExecHostResult> = Vec::new();

    // Report unreachable hosts.
    for (name, err) in pool.failed_hosts() {
        let detail = format!("unreachable — {}", err);
        if let Some(p) = progress {
            p.host_completed(&name, HostStatus::Unreachable, &detail, 0);
        }
        crate::commands::report::record_operation_log(
            &ctx.db,
            chrono::Utc::now().timestamp(),
            "exec",
            &name,
            script,
            HostStatus::Unreachable,
            0,
            Some(&detail),
            None,
        )
        .await;
        host_results.push(ExecHostResult {
            host: name.clone(),
            status: HostStatus::Unreachable,
            duration_ms: None,
            detail,
            stdout: String::new(),
            stderr: err.clone(),
        });
    }

    let reachable = pool.filter_reachable(hosts);

    let mut fan = FanOut::new(&pool);
    for host in &reachable {
        // Check shell compatibility — skipped hosts are reported immediately.
        if let Some(required) = compatible_shell {
            if required != host.shell {
                let detail = format!(
                    "skipped (shell mismatch: need {:?}, have {:?})",
                    required, host.shell
                );
                if let Some(p) = progress {
                    p.host_completed(&host.name, HostStatus::Skipped, &detail, 0);
                }
                host_results.push(ExecHostResult {
                    host: host.name.clone(),
                    status: HostStatus::Skipped,
                    duration_ms: None,
                    detail,
                    stdout: String::new(),
                    stderr: String::new(),
                });
                continue;
            }
        }

        let task_host = Arc::clone(host);
        let script_path = script_path.to_path_buf();
        let timeout = ctx.timeout;
        let sessions = pool.session_pool.clone();
        let cancel = ctx.cancel.clone();
        fan.spawn(host, progress, async move {
            exec_on_host_pooled(
                &task_host,
                &script_path,
                timeout,
                keep,
                sudo,
                sessions,
                &cancel,
            )
            .await
        });
    }

    while let Some(done) = fan.next().await {
        let (host, result, elapsed) = done?;
        let ms = elapsed.as_millis() as u64;
        let now = chrono::Utc::now().timestamp();

        // B96: a failed or stopped script keeps the output it produced.
        let (stdout, stderr, error) = match result {
            Ok(out) if out.success => (out.stdout, out.stderr, None),
            Ok(out) => {
                let mut error = format!("Script failed (exit {})", out.exit_code.unwrap_or(-1));
                if !out.stderr.trim().is_empty() {
                    error = format!("{error}: {}", out.stderr.trim());
                }
                (out.stdout, out.stderr, Some(error))
            }
            Err(e) => {
                let (stdout, mut stderr) = e
                    .downcast_ref::<Interrupted>()
                    .map(|i| (i.stdout.clone(), i.stderr.clone()))
                    .unwrap_or_default();
                if !stderr.is_empty() && !stderr.ends_with('\n') {
                    stderr.push('\n');
                }
                stderr.push_str(&format!("{e:#}"));
                (stdout, stderr, Some(format!("{e:#}")))
            }
        };
        let first_line = stdout.lines().next().filter(|l| !l.trim().is_empty());
        let (status, mut detail) = match &error {
            None => (
                HostStatus::Online,
                format!("ok ({:.1}s)", elapsed.as_secs_f64()),
            ),
            Some(error) => (
                HostStatus::Error,
                format!("error ({:.1}s) — {}", elapsed.as_secs_f64(), error),
            ),
        };
        if let Some(line) = first_line {
            detail = format!("{detail} — {line}");
        }
        if let Some(p) = progress {
            p.host_completed(&host.name, status, &detail, ms);
        }
        let first_line = first_line.map(|l| l.trim_end().to_string());
        crate::commands::report::record_operation_log(
            &ctx.db,
            now,
            "exec",
            &host.name,
            script,
            status,
            elapsed.as_millis() as i64,
            error.as_deref(),
            first_line.as_deref(),
        )
        .await;
        host_results.push(ExecHostResult {
            host: host.name.clone(),
            status,
            duration_ms: Some(ms),
            detail,
            stdout,
            stderr,
        });
    }

    pool.shutdown().await;

    Ok(ExecReport {
        executed_at,
        script: script.to_string(),
        targets,
        hosts: host_results,
    })
}

/// Thin CLI wrapper: handles dry-run, calls `exec_core`, prints summary,
/// writes `--out` reports.
pub async fn run(
    ctx: &Context,
    script: &str,
    sudo: bool,
    keep: bool,
    dry_run: bool,
    output: &crate::cli::OutputArgs,
) -> Result<HostOutcome> {
    ctx.ensure_report_path(output)?;
    let script_path = crate::util::expand_tilde(Path::new(script));

    if dry_run {
        if !script_path.exists() {
            bail!("Script not found: {}", script);
        }
        let compatible_shell = script_extension_to_shell(&script_path);
        crate::outln!("[dry-run] Script: {}", script);
        crate::outln!("[dry-run] Compatible shell: {:?}", compatible_shell);
        let hosts = ctx.resolve_hosts()?;
        for host in &hosts {
            let compat = compatible_shell.is_none_or(|s| s == host.shell);
            if !compat {
                printer::print_host_line(&host.name, "skip", "shell mismatch");
            } else if let Some(Err(e)) = sudo.then(|| shell::sudo_wrap(host.shell, "")) {
                printer::print_host_line(&host.name, "error", &format!("{e:#}"));
            } else {
                printer::print_host_line(&host.name, "ok", "would execute");
            }
        }
        return Ok(HostOutcome::default());
    }

    let sink = default_printer_sink();
    let report = exec_core(ctx, script, sudo, keep, Some(&sink)).await?;

    let mut summary = Summary::default();
    for h in &report.hosts {
        crate::commands::report::update_summary(&mut summary, &h.host, h.status, &h.detail);
    }

    summary.print();

    let raw = CommandReport::from(report);
    maybe_write_report(
        &raw,
        &ctx.mode,
        output.out.as_deref(),
        "exec",
        ctx.config.settings.default_output_format.as_deref(),
    )?;

    Ok(raw.host_outcome())
}

async fn exec_on_host_pooled(
    host: &crate::config::schema::HostEntry,
    script_path: &Path,
    timeout: u64,
    keep: bool,
    sudo: bool,
    sessions: std::sync::Arc<dyn crate::host::session_pool::SessionPool>,
    cancel: &CancelFlag,
) -> Result<RemoteOutput> {
    if sudo {
        // Refuse before uploading anything: Windows `--sudo` is unsupported (B31).
        shell::sudo_wrap(host.shell, "")?;
    }
    let temp_dir = get_expanded_temp_dir_pooled(host, timeout, sessions.clone()).await?;
    let script_name = script_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sshi_script");

    // Unique per upload: two entries may name the same machine.
    static UPLOADS: AtomicU64 = AtomicU64::new(0);
    let suffix = format!(
        "sshi_{}_{}_{}",
        std::process::id(),
        UPLOADS.fetch_add(1, Ordering::Relaxed),
        script_name
    );
    // Private to the user: a script may carry secrets (ignored on Windows).
    let attrs = UploadAttrs {
        mode: Some(0o700),
        ..Default::default()
    };

    // Upload — for Sh shells, try /tmp first then fall back to ~/ (like scp_probe)
    let remote_path = if host.shell == ShellType::Sh {
        let primary = format!("{}/{}", temp_dir, suffix);
        match sessions
            .upload(host, script_path, &primary, attrs, timeout)
            .await
        {
            Ok(()) => primary,
            Err(_) => {
                let fallback = format!("~/{}", suffix);
                sessions
                    .upload(host, script_path, &fallback, attrs, timeout)
                    .await?;
                fallback
            }
        }
    } else {
        let path = format!("{}/{}", temp_dir, suffix);
        sessions
            .upload(host, script_path, &path, attrs, timeout)
            .await?;
        path
    };

    // One literal argument for the remote shell (B26): the path embeds the
    // local script's file name, which may contain spaces or shell syntax.
    let remote_path_quoted = crate::host::quote::quote_path(host.shell, &remote_path)?;

    // The upload is in place: from here every path goes through the cleanup.
    let exec_cmd = match host.shell {
        ShellType::Sh | ShellType::Cmd => remote_path_quoted.clone(),
        // B129: without the `exit`, the outer PowerShell reports any failure as 1.
        ShellType::PowerShell => {
            format!("powershell -File {remote_path_quoted}; exit $LASTEXITCODE")
        }
    };

    let exec_cmd = if sudo {
        shell::sudo_wrap(host.shell, &exec_cmd)?
    } else {
        exec_cmd
    };

    let exec_cmd = shell::utf8_output(host.shell, &exec_cmd);
    let output = sessions
        .exec_cancellable(&host.ssh_host, &exec_cmd, timeout, cancel)
        .await;

    // Cleanup (unless --keep)
    if !keep {
        let rm_cmd = match host.shell {
            ShellType::Sh => format!("rm -f {}", remote_path_quoted),
            ShellType::PowerShell => format!("Remove-Item -Force {}", remote_path_quoted),
            ShellType::Cmd => format!("del /f {}", remote_path_quoted),
        };
        let _ = sessions.exec(&host.ssh_host, &rm_cmd, timeout).await;
    }

    output
}

async fn get_expanded_temp_dir_pooled(
    host: &crate::config::schema::HostEntry,
    timeout: u64,
    sessions: std::sync::Arc<dyn crate::host::session_pool::SessionPool>,
) -> Result<String> {
    let temp_dir = shell::temp_dir(host.shell);

    // For sh, /tmp is already a literal path
    if host.shell == ShellType::Sh {
        return Ok(temp_dir.to_string());
    }

    // For PowerShell and Cmd, need to expand the variable
    let echo_cmd = match host.shell {
        ShellType::PowerShell => "echo $env:TEMP".to_string(),
        ShellType::Cmd => "echo %TEMP%".to_string(),
        ShellType::Sh => unreachable!(),
    };

    let echo_cmd = shell::utf8_output(host.shell, &echo_cmd);
    let output = sessions.exec(&host.ssh_host, &echo_cmd, timeout).await?;

    if output.truncated {
        bail!(
            "Failed to get temp directory: {}",
            crate::host::session_pool::TRUNCATED_ERROR
        );
    }
    if !output.success {
        bail!("Failed to get temp directory: {}", output.stderr.trim());
    }

    Ok(output.stdout.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_script_extension_to_shell() {
        assert_eq!(
            script_extension_to_shell(Path::new("test.sh")),
            Some(ShellType::Sh)
        );
        assert_eq!(
            script_extension_to_shell(Path::new("TEST.SH")),
            Some(ShellType::Sh)
        );
        assert_eq!(
            script_extension_to_shell(Path::new("test.ps1")),
            Some(ShellType::PowerShell)
        );
        assert_eq!(
            script_extension_to_shell(Path::new("test.bat")),
            Some(ShellType::Cmd)
        );
        assert_eq!(
            script_extension_to_shell(Path::new("test.cmd")),
            Some(ShellType::Cmd)
        );
        assert_eq!(script_extension_to_shell(Path::new("test.py")), None);
        assert_eq!(script_extension_to_shell(Path::new("test")), None);
    }
}
