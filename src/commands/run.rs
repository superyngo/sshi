//! Run a shell command on remote hosts.

use std::sync::Arc;

use anyhow::Result;

use crate::config::schema::HostEntry;
use crate::host::pool::SshPool;
use crate::host::session_pool::Interrupted;
use crate::host::shell;
use crate::output::printer;
use crate::output::report::maybe_write_report;
use crate::output::summary::Summary;

use super::fanout::FanOut;
use super::report::{
    default_printer_sink, CommandReport, HostOutcome, HostStatus, ProgressSink, RunHostResult,
    RunReport,
};
use super::Context;

/// Pure command core: resolves targets, spawns per-host `run` tasks, writes
/// to the operation log, and returns a typed `RunReport`.
///
/// No `crate::outln!`, no `output::printer` calls — those belong to the CLI
/// wrapper. Per-host events are surfaced via the optional `ProgressSink`.
pub async fn run_core(
    ctx: &Context,
    command: &str,
    sudo: bool,
    progress: Option<&dyn ProgressSink>,
) -> Result<RunReport> {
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

    run_on(ctx, &hosts, pool, command, sudo, executed_at, progress).await
}

/// [`run_core`] after connecting: everything that works on the pool.
pub(crate) async fn run_on(
    ctx: &Context,
    hosts: &[Arc<HostEntry>],
    pool: SshPool,
    command: &str,
    sudo: bool,
    executed_at: String,
    progress: Option<&dyn ProgressSink>,
) -> Result<RunReport> {
    let targets: Vec<String> = hosts.iter().map(|h| h.name.clone()).collect();
    let mut host_results: Vec<RunHostResult> = Vec::new();

    // Report unreachable hosts.
    for (name, err) in pool.failed_hosts() {
        let detail = format!("unreachable — {}", err);
        if let Some(p) = progress {
            p.host_completed(&name, HostStatus::Unreachable, &detail, 0);
        }
        crate::commands::report::record_operation_log(
            &ctx.db,
            chrono::Utc::now().timestamp(),
            "run",
            &name,
            command,
            HostStatus::Unreachable,
            0,
            Some(&detail),
            None,
        )
        .await;
        host_results.push(RunHostResult {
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
        let host = Arc::clone(host);
        let cmd = if sudo {
            match shell::sudo_wrap(host.shell, command) {
                Ok(cmd) => cmd,
                // Windows hosts: refused up front rather than reporting a
                // success whose elevated exit status was never seen (B31).
                Err(e) => {
                    let detail = format!("error — {e:#}");
                    if let Some(p) = progress {
                        p.host_completed(&host.name, HostStatus::Error, &detail, 0);
                    }
                    crate::commands::report::record_operation_log(
                        &ctx.db,
                        chrono::Utc::now().timestamp(),
                        "run",
                        &host.name,
                        command,
                        HostStatus::Error,
                        0,
                        Some(&format!("{e:#}")),
                        None,
                    )
                    .await;
                    host_results.push(RunHostResult {
                        host: host.name.clone(),
                        status: HostStatus::Error,
                        duration_ms: None,
                        detail,
                        stdout: String::new(),
                        stderr: format!("{e:#}"),
                    });
                    continue;
                }
            }
        } else {
            command.to_string()
        };
        let timeout = ctx.timeout;
        let sessions = pool.session_pool.clone();
        let ssh_host = host.ssh_host.clone();
        let cancel = ctx.cancel.clone();
        fan.spawn(&host, progress, async move {
            sessions
                .exec_cancellable(&ssh_host, &cmd, timeout, &cancel)
                .await
        });
    }

    while let Some(done) = fan.next().await {
        let (host, result, elapsed) = done?;
        let ms = elapsed.as_millis() as u64;
        let now = chrono::Utc::now().timestamp();

        match result {
            Ok(exec_output) => {
                let (status, detail) = if exec_output.success {
                    let first_line = exec_output.stdout.lines().next().unwrap_or("").to_string();
                    let detail = if first_line.is_empty() {
                        format!("ok ({:.1}s)", elapsed.as_secs_f64())
                    } else {
                        format!("ok ({:.1}s) — {}", elapsed.as_secs_f64(), first_line)
                    };
                    (HostStatus::Online, detail)
                } else {
                    let msg = exec_output.stderr.trim().to_string();
                    (
                        HostStatus::Error,
                        format!("error ({:.1}s) — {}", elapsed.as_secs_f64(), msg),
                    )
                };

                if let Some(p) = progress {
                    p.host_completed(&host.name, status, &detail, ms);
                }

                let note = if matches!(status, HostStatus::Error) {
                    Some(exec_output.stderr.trim())
                } else {
                    None
                };
                let stdout_preview = exec_output
                    .stdout
                    .lines()
                    .next()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| l.trim_end());

                crate::commands::report::record_operation_log(
                    &ctx.db,
                    now,
                    "run",
                    &host.name,
                    command,
                    status,
                    elapsed.as_millis() as i64,
                    note,
                    stdout_preview,
                )
                .await;

                host_results.push(RunHostResult {
                    host: host.name.clone(),
                    status,
                    duration_ms: Some(ms),
                    detail,
                    stdout: exec_output.stdout,
                    stderr: exec_output.stderr,
                });
            }
            Err(e) => {
                // B96: keep what the command printed before it was stopped.
                let (stdout, mut stderr) = e
                    .downcast_ref::<Interrupted>()
                    .map(|i| (i.stdout.clone(), i.stderr.clone()))
                    .unwrap_or_default();
                let mut detail = format!(
                    "error ({:.1}s) — {}",
                    elapsed.as_secs_f64(),
                    format!("{e:#}")
                );
                let preview = stdout.lines().next().filter(|l| !l.trim().is_empty());
                if let Some(line) = preview {
                    detail = format!("{detail} — {line}");
                }
                if !stderr.is_empty() && !stderr.ends_with('\n') {
                    stderr.push('\n');
                }
                stderr.push_str(&format!("{e:#}"));
                if let Some(p) = progress {
                    p.host_completed(&host.name, HostStatus::Error, &detail, ms);
                }
                crate::commands::report::record_operation_log(
                    &ctx.db,
                    now,
                    "run",
                    &host.name,
                    command,
                    HostStatus::Error,
                    elapsed.as_millis() as i64,
                    Some(&format!("{e:#}")),
                    preview.map(str::trim_end),
                )
                .await;
                host_results.push(RunHostResult {
                    host: host.name.clone(),
                    status: HostStatus::Error,
                    duration_ms: Some(ms),
                    detail,
                    stdout,
                    stderr,
                });
            }
        }
    }

    pool.shutdown().await;

    Ok(RunReport {
        executed_at,
        command: command.to_string(),
        targets,
        hosts: host_results,
    })
}

/// Thin CLI wrapper: invokes `run_core` with a printer-driven `ProgressSink`,
/// prints the run summary, and writes `--out` reports.
pub async fn run(
    ctx: &Context,
    command: &str,
    sudo: bool,
    dry_run: bool,
    output: &crate::cli::OutputArgs,
) -> Result<HostOutcome> {
    ctx.ensure_report_path(output)?;
    if dry_run {
        crate::outln!("[dry-run] Command: {}", command);
        let hosts = ctx.resolve_hosts()?;
        for host in &hosts {
            // Preview the command as each host's shell would receive it (B31).
            match sudo.then(|| shell::sudo_wrap(host.shell, command)) {
                None => printer::print_host_line(&host.name, "ok", "would execute"),
                Some(Ok(wrapped)) => {
                    printer::print_host_line(&host.name, "ok", &format!("would execute: {wrapped}"))
                }
                Some(Err(e)) => printer::print_host_line(&host.name, "error", &format!("{e:#}")),
            }
        }
        return Ok(HostOutcome::default());
    }

    let sink = default_printer_sink();
    let report = run_core(ctx, command, sudo, Some(&sink)).await?;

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
        "run",
        ctx.config.settings.default_output_format.as_deref(),
    )?;

    Ok(raw.host_outcome())
}
