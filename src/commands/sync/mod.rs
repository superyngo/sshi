pub(crate) mod collect;
mod decide;
mod distribute;
mod report;
mod types;

pub(crate) use types::SyncOutputStyle;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::Semaphore;

use crate::commands::report::{CommandReport, HostOutcome, ProgressSink};
use crate::config::schema::HostEntry;
use crate::host::pool::SshPool;
use crate::host::session_pool::{RusshSessionPool, SessionPool};
use crate::output::printer;
use crate::output::summary::SyncSummary;

use super::Context;

use collect::{
    batch_collect_all_metadata, collect_sync_paths, expand_directory_paths, requested_sync_paths,
    union_dir_expansions,
};
use decide::{make_decisions, make_decisions_fixed_source, skip_conflict_hosts};
use distribute::distribute_pooled;
use report::build_sync_report;
use types::{DirExpandResult, FileInfo, PathSourceMap, RecursiveEntry, SyncDecision};

pub async fn run(
    ctx: &Context,
    dry_run: bool,
    positional: &[String],
    names: &[String],
    cli_source: Option<&str>,
    output: &crate::cli::OutputArgs,
) -> Result<HostOutcome> {
    ctx.ensure_report_path(output)?;
    ctx.ensure_sync_names(names)?;
    let report = sync_inner(
        ctx,
        dry_run,
        positional,
        names,
        cli_source,
        SyncOutputStyle::Verbose,
        None,
    )
    .await?;
    crate::output::report::maybe_write_report(
        &report,
        &ctx.mode,
        output.out.as_deref(),
        "sync",
        ctx.config.settings.default_output_format.as_deref(),
    )?;
    Ok(report.host_outcome())
}

pub async fn sync_core(
    ctx: &Context,
    positional: &[String],
    names: &[String],
    dry_run: bool,
    cli_source: Option<&str>,
    progress: Option<&(dyn ProgressSink + Sync)>,
) -> Result<CommandReport> {
    sync_inner(
        ctx,
        dry_run,
        positional,
        names,
        cli_source,
        SyncOutputStyle::Quiet,
        progress,
    )
    .await
}

async fn sync_inner(
    ctx: &Context,
    dry_run: bool,
    positional: &[String],
    names: &[String],
    cli_source: Option<&str>,
    output_style: SyncOutputStyle,
    progress: Option<&(dyn ProgressSink + Sync)>,
) -> Result<CommandReport> {
    let verbose = output_style.is_verbose();
    let executed_at = chrono::Utc::now().to_rfc3339();
    let mode = if positional.is_empty() {
        "config_entries"
    } else {
        "adhoc"
    };
    let push_missing = true;
    let hosts = ctx.resolve_hosts()?;
    let host_names: Vec<String> = hosts.iter().map(|h| h.name.clone()).collect();
    let mut host_file_map: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut summary = SyncSummary::default();

    let requested_paths = requested_sync_paths(ctx, names, positional);
    // Refuses a bad `mode` before anything is contacted. Files of recursive
    // entries take theirs in `run_recursive_entries`.
    let mut modes: HashMap<String, u32> = HashMap::new();
    for entry in ctx.resolve_syncs(names) {
        if let Some(mode) = entry.mode_bits()?.filter(|_| !entry.recursive) {
            for path in &entry.paths {
                modes.entry(path.clone()).or_insert(mode);
            }
        }
    }

    for host in &hosts {
        host_file_map
            .entry(host.name.clone())
            .or_insert((Vec::new(), Vec::new()));
    }

    if let Some(p) = progress {
        for host in &host_names {
            p.host_started(host);
        }
    }

    let (mut all_paths, recursive_entries, mut path_source_map) =
        collect_sync_paths(ctx, &hosts, names, positional, cli_source);
    if all_paths.is_empty() && recursive_entries.is_empty() {
        if verbose {
            if names.is_empty() && positional.is_empty() {
                crate::outln!(
                    "Nothing to sync. Pass paths and/or -n/--name (named [[sync]] entries)."
                );
            } else {
                crate::outln!(
                    "No sync paths resolved. Check -n/--name values or pass paths directly."
                );
            }
        } else {
            tracing::info!("No sync paths resolved from --name entries or positional paths");
        }
        let report = build_sync_report(
            executed_at,
            mode,
            dry_run,
            &host_names,
            &host_file_map,
            &summary,
            &[],
            &requested_paths,
        );
        return Ok(CommandReport::Sync(report));
    }

    if hosts.len() < 2 && (!all_paths.is_empty() || !recursive_entries.is_empty()) {
        if verbose {
            crate::outln!("Need at least 2 hosts for sync (found {})", hosts.len());
        } else {
            tracing::info!("Need at least 2 hosts for sync (found {})", hosts.len());
        }
        let report = build_sync_report(
            executed_at,
            mode,
            dry_run,
            &host_names,
            &host_file_map,
            &summary,
            &[],
            &requested_paths,
        );
        return Ok(CommandReport::Sync(report));
    }

    let label = match &ctx.mode {
        super::TargetMode::All => "global".to_string(),
        super::TargetMode::Groups(g) => g.join(", "),
        super::TargetMode::Hosts(h) => h.join(", "),
        super::TargetMode::Shell(s) => s
            .iter()
            .map(|sh| sh.to_string())
            .collect::<Vec<_>>()
            .join(", "),
    };
    if verbose {
        crate::outln!("\n── Sync: {} ──", label);
    }

    let (pool, _connected) = SshPool::setup_with_options(
        &hosts,
        ctx.timeout,
        ctx.concurrency(),
        ctx.per_host_concurrency(),
        true,
        ctx.auth_sender.clone(),
    )
    .await?;

    for (name, err) in pool.failed_hosts() {
        if verbose {
            printer::print_host_line(&name, "error", &format!("unreachable: {}", err));
        } else {
            tracing::warn!(host = %name, error = %err, "unreachable");
        }
        summary.add_host_failure(&name, &err);
    }

    for (name, err) in pool.sftp_failed_hosts() {
        if verbose {
            printer::print_host_line(&name, "error", &format!("sftp-failed: {}", err));
        } else {
            tracing::warn!(host = %name, error = %err, "sftp probe failed");
        }
        summary.add_host_failure(&name, &format!("sftp probe failed: {}", err));
    }

    let reachable_hosts = pool.filter_sftp_capable(&hosts);
    if let Some(src) = cli_source {
        if !reachable_hosts.iter().any(|h| h.name == src) {
            pool.shutdown().await;
            anyhow::bail!("Source host '{}' is unreachable or SFTP-incapable", src);
        }
    }

    if reachable_hosts.len() < 2 && !all_paths.is_empty() {
        if verbose {
            crate::outln!(
                "Need at least 2 reachable hosts for sync (found {})",
                reachable_hosts.len()
            );
        } else {
            tracing::info!(
                "Need at least 2 reachable hosts for sync (found {})",
                reachable_hosts.len()
            );
        }
        let failed_host_names: Vec<String> = pool
            .failed_hosts()
            .into_iter()
            .map(|(n, _)| n)
            .chain(pool.sftp_failed_hosts().into_iter().map(|(n, _)| n))
            .collect();
        pool.shutdown().await;
        if !dry_run {
            log_sync(ctx, &host_file_map, &summary).await?;
        }
        let report = build_sync_report(
            executed_at,
            mode,
            dry_run,
            &host_names,
            &host_file_map,
            &summary,
            &failed_host_names,
            &requested_paths,
        );
        return Ok(CommandReport::Sync(report));
    }

    // ── Phase 1: expand directory paths (steps 3.5 + 3.6) ──────────────────
    // Coerce `Arc<RusshSessionPool>` → `Arc<dyn SessionPool>` once; the four
    // phase helpers + `sync_path_across` take the trait object so test code
    // can substitute a `MockSessionPool` (audit §2.8 HIGH ×2). The two-step
    // binding lets `CoerceUnsized` fire on the second assignment (a direct
    // `Arc::clone(..) as Arc<dyn _>` cast is rejected; unsized coercion
    // requires the destination type to be inferred from context, not via `as`).
    let concrete: Arc<RusshSessionPool> = Arc::clone(&pool.session_pool);
    let sessions: Arc<dyn SessionPool> = concrete;
    // Phases 1–4 run in one block so every exit path reaches the shutdown
    // below, and `sessions` is dropped first: `SshPool::shutdown` can only
    // close the SSH sessions while it holds the sole reference (B72).
    let phases: Result<()> = async {
        expand_paths(
            ctx,
            &reachable_hosts,
            &mut all_paths,
            &mut path_source_map,
            &mut modes,
            &sessions,
            verbose,
            &mut summary,
        )
        .await?;

        // ── Phase 2: batch-collect metadata + make decisions (steps 4–5) ───
        let all_decisions = decide_batch(
            ctx,
            &reachable_hosts,
            &all_paths,
            &path_source_map,
            &sessions,
            cli_source,
            push_missing,
            verbose,
            &mut summary,
        )
        .await?;

        // ── Phase 3: distribute (step 6, dry-run or real) ──────────────────
        distribute_batch(
            ctx,
            &reachable_hosts,
            &all_decisions,
            &modes,
            &pool.limiter,
            &sessions,
            dry_run,
            verbose,
            &mut summary,
            &mut host_file_map,
        )
        .await?;

        // ── Phase 4: recursive entries (batch flow) ────────────────────────
        run_recursive_entries(
            ctx,
            &reachable_hosts,
            &recursive_entries,
            &pool.limiter,
            &sessions,
            dry_run,
            push_missing,
            verbose,
            &mut summary,
            &mut host_file_map,
        )
        .await
    }
    .await;
    drop(sessions);

    let failed_host_names: Vec<String> = {
        let mut names = Vec::new();
        for (name, _) in pool.failed_hosts() {
            names.push(name);
        }
        for (name, _) in pool.sftp_failed_hosts() {
            names.push(name);
        }
        names
    };

    pool.shutdown().await;
    // Before `phases?`: transfers that already happened stay on record.
    if !dry_run {
        log_sync(ctx, &host_file_map, &summary).await?;
    }
    phases?;

    if verbose {
        summary.print();
    }

    let report = build_sync_report(
        executed_at,
        mode,
        dry_run,
        &host_names,
        &host_file_map,
        &summary,
        &failed_host_names,
        &requested_paths,
    );

    if let Some(p) = progress {
        for hr in &report.hosts {
            p.host_completed(&hr.host, hr.status, &hr.detail, hr.duration_ms.unwrap_or(0));
        }
    }

    Ok(CommandReport::Sync(report))
}

/// Phase 1: expand directory paths for entries with a fixed source (step 3.5)
/// and entries with no fixed source (step 3.6). Rewrites `all_paths` and
/// `path_source_map` in place to substitute the expanded file list for any
/// directory entry.
///
/// Extracted verbatim from the legacy `sync_inner` body (audit §2.5 HIGH,
/// §3.7 HIGH). Behaviour byte-identical.
#[allow(clippy::too_many_arguments)]
async fn expand_paths(
    ctx: &Context,
    reachable_hosts: &[Arc<HostEntry>],
    all_paths: &mut Vec<String>,
    path_source_map: &mut PathSourceMap<'_>,
    modes: &mut HashMap<String, u32>,
    sessions: &Arc<dyn SessionPool>,
    verbose: bool,
    summary: &mut SyncSummary,
) -> Result<()> {
    // Step 3.5: Expand directory paths for entries with a fixed source.
    {
        let source_paths: Vec<(String, &str)> = all_paths
            .iter()
            .filter_map(|p| {
                path_source_map
                    .get(p.as_str())
                    .and_then(|s| s.as_ref())
                    .map(|src| (p.clone(), *src))
            })
            .collect();

        if !source_paths.is_empty() {
            let mut by_source: HashMap<&str, Vec<String>> = HashMap::new();
            for (path, src) in &source_paths {
                by_source.entry(src).or_default().push(path.clone());
            }

            let mut dirs_expanded: HashMap<String, Vec<String>> = HashMap::new();

            for (src_name, paths_for_src) in &by_source {
                if let Some(source_host) = reachable_hosts.iter().find(|h| h.name == *src_name) {
                    match expand_directory_paths(
                        source_host,
                        paths_for_src,
                        false,
                        ctx.timeout,
                        sessions,
                    )
                    .await
                    {
                        Ok(expansions) => {
                            record_partial_listings(src_name, &expansions, summary, verbose);
                            for (path, result) in expansions {
                                match result {
                                    DirExpandResult::Directory(files)
                                    | DirExpandResult::Partial(files) => {
                                        dirs_expanded.insert(path, files);
                                    }
                                    // Missing paths and plain files stay as given.
                                    DirExpandResult::Missing | DirExpandResult::File => {}
                                }
                            }
                        }
                        Err(e) => {
                            record_listing_failure(src_name, &format!("{e:#}"), summary, verbose);
                            // Unknown contents: nothing to compare.
                            all_paths.retain(|p| !paths_for_src.contains(p));
                        }
                    }
                }
            }

            if !dirs_expanded.is_empty() {
                let mut new_paths = Vec::new();
                let mut new_paths_seen: HashSet<String> = HashSet::new();
                for path in all_paths.iter() {
                    if let Some(expanded_files) = dirs_expanded.get(path) {
                        let src = path_source_map.get(path.as_str()).copied().flatten();
                        for file_path in expanded_files {
                            if new_paths_seen.insert(file_path.clone()) {
                                new_paths.push(file_path.clone());
                                path_source_map.entry(file_path.clone()).or_insert(src);
                                if let Some(mode) = modes.get(path).copied() {
                                    modes.entry(file_path.clone()).or_insert(mode);
                                }
                            }
                        }
                        if verbose && expanded_files.is_empty() {
                            crate::outln!("  {} (empty directory on source, skipping)", path);
                        }
                    } else {
                        new_paths.push(path.clone());
                    }
                }
                *all_paths = new_paths;
            }
        }
    }

    // Step 3.6: Expand directory paths for entries with no fixed source.
    {
        let no_source_paths: Vec<String> = all_paths
            .iter()
            .filter(|p| path_source_map.get(p.as_str()).is_none_or(|s| s.is_none()))
            .cloned()
            .collect();

        if !no_source_paths.is_empty() {
            let semaphore = Arc::new(Semaphore::new(ctx.concurrency()));
            let mut set = tokio::task::JoinSet::new();

            for host in reachable_hosts {
                let host = Arc::clone(host);
                let paths = no_source_paths.clone();
                let sessions = Arc::clone(sessions);
                let timeout = ctx.timeout;
                let sem = semaphore.clone();

                set.spawn(async move {
                    let _permit = sem.acquire().await.unwrap();
                    let result =
                        expand_directory_paths(&host, &paths, false, timeout, &sessions).await;
                    (host.name.clone(), result)
                });
            }

            let mut host_results: Vec<HashMap<String, DirExpandResult>> = Vec::new();
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((host, Ok(expansions))) => {
                        record_partial_listings(&host, &expansions, summary, verbose);
                        host_results.push(expansions)
                    }
                    Ok((host, Err(e))) => {
                        record_listing_failure(&host, &format!("{e:#}"), summary, verbose)
                    }
                    Err(e) => tracing::warn!(error = %e, "Directory expand task panicked"),
                }
            }

            // No host could list: a directory must not be compared as a file.
            if host_results.is_empty() {
                all_paths.retain(|p| !no_source_paths.contains(p));
            }
            let dirs_expanded = union_dir_expansions(host_results);

            if !dirs_expanded.is_empty() {
                let mut new_paths = Vec::new();
                let mut new_paths_seen: HashSet<String> = HashSet::new();
                for path in all_paths.iter() {
                    if let Some(expanded_files) = dirs_expanded.get(path) {
                        for file_path in expanded_files {
                            if new_paths_seen.insert(file_path.clone()) {
                                new_paths.push(file_path.clone());
                                path_source_map.entry(file_path.clone()).or_insert(None);
                                if let Some(mode) = modes.get(path).copied() {
                                    modes.entry(file_path.clone()).or_insert(mode);
                                }
                            }
                        }
                        if verbose && expanded_files.is_empty() {
                            crate::outln!("  {} (empty directory on all hosts, skipping)", path);
                        }
                    } else {
                        new_paths.push(path.clone());
                    }
                }
                *all_paths = new_paths;
            }
        }
    }

    Ok(())
}

/// Phase 2: batch-collect metadata for non-recursive files and produce a
/// decision per file. Files that are already in sync (empty decision list)
/// are tallied into `summary` via `file_in_sync`; the rest are returned for
/// the distribute phase to act on.
///
/// Extracted verbatim from the legacy `sync_inner` body. Behaviour
/// byte-identical.
#[allow(clippy::too_many_arguments)]
async fn decide_batch(
    ctx: &Context,
    reachable_hosts: &[Arc<HostEntry>],
    all_paths: &[String],
    path_source_map: &PathSourceMap<'_>,
    sessions: &Arc<dyn SessionPool>,
    cli_source: Option<&str>,
    push_missing: bool,
    verbose: bool,
    summary: &mut SyncSummary,
) -> Result<Vec<SyncDecision>> {
    if all_paths.is_empty() {
        return Ok(Vec::new());
    }

    let batch_result = batch_collect_all_metadata(
        reachable_hosts,
        all_paths,
        ctx.timeout,
        ctx.concurrency(),
        sessions,
    )
    .await?;
    record_collect_failures(&batch_result.failed, summary, verbose);

    let mut all_decisions: Vec<SyncDecision> = Vec::new();
    for path in all_paths {
        let Some(collect) = batch_result.per_file.get(path) else {
            continue;
        };
        let (scoped_found, scoped_missing) = (&collect.found, &collect.missing);

        if record_unreadable(summary, path, scoped_found, verbose) {
            continue;
        }

        if scoped_found.is_empty() {
            if !scoped_missing.is_empty() {
                record_not_found(summary, path, scoped_missing);
            }
            if verbose {
                if !scoped_missing.is_empty() {
                    crate::outln!("  {}: file not found on any reachable host", path);
                } else {
                    crate::outln!("  {}: no data collected", path);
                }
            } else if !scoped_missing.is_empty() {
                tracing::debug!(path, "file not found on any reachable host");
            } else {
                tracing::debug!(path, "no data collected");
            }
            continue;
        }

        let effective_source =
            cli_source.or_else(|| path_source_map.get(path.as_str()).copied().flatten());
        let decisions = if let Some(src) = effective_source {
            let (decs, skip_info) =
                make_decisions_fixed_source(scoped_found, path, push_missing, scoped_missing, src)?;
            if let Some((source, skipped_path)) = skip_info {
                if verbose {
                    printer::print_host_line(
                        &source,
                        "skip",
                        &format!("does not have '{}'", skipped_path),
                    );
                }
                summary.add_skip_with_reason(
                    &skipped_path,
                    &source,
                    &format!("source '{}' does not have '{}'", source, skipped_path),
                );
                continue;
            }
            decs
        } else {
            if let Some((hosts, reason)) =
                skip_conflict_hosts(scoped_found, &ctx.config.settings.conflict_strategy)
            {
                record_conflict_skip(summary, path, &hosts, reason, verbose);
                continue;
            }
            make_decisions(
                scoped_found,
                &ctx.config.settings.conflict_strategy,
                path,
                push_missing,
                scoped_missing,
            )
        };

        if decisions.is_empty() {
            let hosts_list: Vec<&str> = scoped_found.iter().map(|f| f.host.as_str()).collect();
            if verbose {
                crate::outln!("  {} (all in sync)", path);
                printer::print_host_line("passed", "ok", &hosts_list.join(", "));
            } else {
                tracing::debug!(path, hosts = %hosts_list.join(", "), "all in sync");
            }
            summary.file_in_sync(&hosts_list);
        } else {
            all_decisions.extend(decisions);
        }
    }

    Ok(all_decisions)
}

/// Phase 3: distribute each decision via SFTP. In dry-run mode, just emits
/// the planned transfer lines + `printer::print_host_line` calls. In real
/// mode, runs `distribute_pooled`, accumulates per-host outcomes into
/// `summary` / `host_file_map`, and writes the DB rows inside one
/// transaction (Phase B2 optimisation, preserved verbatim).
///
/// Extracted from the legacy `sync_inner` body. Behaviour byte-identical.
#[allow(clippy::too_many_arguments)]
async fn distribute_batch(
    ctx: &Context,
    reachable_hosts: &[Arc<HostEntry>],
    all_decisions: &[SyncDecision],
    modes: &HashMap<String, u32>,
    limiter: &crate::host::concurrency::ConcurrencyLimiter,
    sessions: &Arc<dyn SessionPool>,
    dry_run: bool,
    verbose: bool,
    summary: &mut SyncSummary,
    host_file_map: &mut HashMap<String, (Vec<String>, Vec<String>)>,
) -> Result<()> {
    if dry_run {
        for d in all_decisions {
            let mut all_targets: Vec<&str> = d.synced_hosts.iter().map(|s| s.as_str()).collect();
            all_targets.extend(d.target_hosts.iter().map(|s| s.as_str()));
            if verbose {
                crate::outln!(
                    "  {} → source: {} → targets: [{}] ({})",
                    d.path,
                    d.source_host,
                    all_targets.join(", "),
                    d.reason
                );
                if !d.synced_hosts.is_empty() {
                    printer::print_host_line("passed", "ok", &d.synced_hosts.join(", "));
                }
            } else {
                tracing::debug!(path = %d.path, source = %d.source_host, "[dry-run] would sync");
            }
            summary.plan(&d.target_hosts, &d.path);
            for h in &d.synced_hosts {
                host_file_map
                    .entry(h.clone())
                    .or_default()
                    .1
                    .push(d.path.clone());
            }
        }
        if verbose && !all_decisions.is_empty() {
            crate::outln!("  [dry-run] No changes applied.");
        }
        return Ok(());
    }

    for decision in all_decisions {
        if verbose {
            let mut all_targets: Vec<&str> =
                decision.synced_hosts.iter().map(|s| s.as_str()).collect();
            all_targets.extend(decision.target_hosts.iter().map(|s| s.as_str()));
            crate::outln!(
                "  {} → source: {} → targets: [{}] ({})",
                decision.path,
                decision.source_host,
                all_targets.join(", "),
                decision.reason
            );
            if !decision.synced_hosts.is_empty() {
                printer::print_host_line("passed", "ok", &decision.synced_hosts.join(", "));
            }
        } else {
            tracing::debug!(
                path = %decision.path, source = %decision.source_host,
                targets = %decision.target_hosts.join(", ")
            );
            if !decision.synced_hosts.is_empty() {
                tracing::debug!(hosts = %decision.synced_hosts.join(", "), "already in sync");
            }
        }

        let mode = modes.get(&decision.path).copied();
        match distribute_pooled(
            reachable_hosts,
            decision,
            ctx.timeout,
            limiter,
            sessions,
            mode,
        )
        .await
        {
            Ok((succeeded, failed_uploads)) => {
                if !succeeded.is_empty() {
                    if verbose {
                        printer::print_host_line("synced", "ok", &succeeded.join(", "));
                    } else {
                        tracing::debug!(hosts = %succeeded.join(", "), "synced");
                    }
                }

                if !failed_uploads.is_empty() {
                    if verbose {
                        let failed_names: Vec<&str> =
                            failed_uploads.iter().map(|(n, _)| n.as_str()).collect();
                        printer::print_host_line("failed", "error", &failed_names.join(", "));
                    } else {
                        tracing::warn!(hosts = %failed_uploads.iter().map(|(n,_)| n.as_str()).collect::<Vec<_>>().join(", "), "upload failed");
                    }
                }

                summary.complete_file(
                    &decision.path,
                    &decision.synced_hosts,
                    &succeeded,
                    &failed_uploads,
                );
                for target in &succeeded {
                    host_file_map
                        .entry(target.clone())
                        .or_default()
                        .0
                        .push(decision.path.clone());
                }
                for h in &decision.synced_hosts {
                    host_file_map
                        .entry(h.clone())
                        .or_default()
                        .1
                        .push(decision.path.clone());
                }
            }
            Err(e) => {
                if verbose {
                    printer::print_host_line("failed", "error", &decision.source_host);
                } else {
                    tracing::warn!(host = %decision.source_host, error = %e, "download from source failed");
                }
                let all_failed: Vec<(String, String)> =
                    std::iter::once((decision.source_host.clone(), e.to_string()))
                        .chain(
                            decision
                                .target_hosts
                                .iter()
                                .map(|t| (t.clone(), format!("source download failed: {}", e))),
                        )
                        .collect();
                summary.complete_file(&decision.path, &decision.synced_hosts, &[], &all_failed);
            }
        }
    }

    Ok(())
}

/// Phase 4: iterate `recursive_entries` (the `recursive = true` [[sync]]
/// entries), expand each entry's directories, and run the per-file
/// sync flow via `sync_path_across`.
///
/// Extracted verbatim from the legacy `sync_inner` body.
#[allow(clippy::too_many_arguments)]
async fn run_recursive_entries(
    ctx: &Context,
    reachable_hosts: &[Arc<HostEntry>],
    recursive_entries: &[RecursiveEntry<'_>],
    limiter: &crate::host::concurrency::ConcurrencyLimiter,
    sessions: &Arc<dyn SessionPool>,
    dry_run: bool,
    push_missing: bool,
    verbose: bool,
    summary: &mut SyncSummary,
    host_file_map: &mut HashMap<String, (Vec<String>, Vec<String>)>,
) -> Result<()> {
    for (entry, hosts_for_entry, effective_source) in recursive_entries {
        let scoped_hosts: Vec<Arc<HostEntry>> = reachable_hosts
            .iter()
            .filter(|h| hosts_for_entry.contains(&h.name))
            .cloned()
            .collect();
        if scoped_hosts.len() < 2 {
            continue;
        }

        let expanded_paths: Vec<String> = if let Some(src_name) = effective_source {
            if let Some(source_host) = scoped_hosts.iter().find(|h| h.name == *src_name) {
                match expand_directory_paths(source_host, &entry.paths, true, ctx.timeout, sessions)
                    .await
                {
                    Ok(expansions) => {
                        record_partial_listings(src_name, &expansions, summary, verbose);
                        let mut paths = Vec::new();
                        for p in &entry.paths {
                            match expansions.get(p) {
                                Some(
                                    DirExpandResult::Directory(files)
                                    | DirExpandResult::Partial(files),
                                ) => {
                                    if files.is_empty() {
                                        if verbose {
                                            crate::outln!(
                                                "  {} (empty directory on source, skipping)",
                                                p
                                            );
                                        }
                                    } else {
                                        paths.extend(files.iter().cloned());
                                    }
                                }
                                Some(DirExpandResult::File) | None => {
                                    paths.push(p.clone());
                                }
                                Some(DirExpandResult::Missing) => {
                                    paths.push(p.clone());
                                }
                            }
                        }
                        paths
                    }
                    Err(e) => {
                        record_listing_failure(src_name, &format!("{e:#}"), summary, verbose);
                        continue;
                    }
                }
            } else {
                entry.paths.clone()
            }
        } else {
            // B66: no fixed source — expand on every scoped host and union the
            // file lists (same as the non-recursive `expand_paths` path).
            let semaphore = Arc::new(Semaphore::new(ctx.concurrency()));
            let mut set = tokio::task::JoinSet::new();
            for host in &scoped_hosts {
                let host = Arc::clone(host);
                let paths = entry.paths.clone();
                let sessions = Arc::clone(sessions);
                let timeout = ctx.timeout;
                let sem = semaphore.clone();
                set.spawn(async move {
                    let _permit = sem.acquire().await.unwrap();
                    let result =
                        expand_directory_paths(&host, &paths, true, timeout, &sessions).await;
                    (host.name.clone(), result)
                });
            }
            let mut host_results: Vec<HashMap<String, DirExpandResult>> = Vec::new();
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((host, Ok(expansions))) => {
                        record_partial_listings(&host, &expansions, summary, verbose);
                        host_results.push(expansions)
                    }
                    Ok((host, Err(e))) => {
                        record_listing_failure(&host, &format!("{e:#}"), summary, verbose)
                    }
                    Err(e) => tracing::warn!(error = %e, "Directory expand task panicked"),
                }
            }
            if host_results.is_empty() {
                continue;
            }
            let dirs_expanded = union_dir_expansions(host_results);
            let mut paths = Vec::new();
            for p in &entry.paths {
                match dirs_expanded.get(p) {
                    Some(files) if files.is_empty() => {
                        if verbose {
                            crate::outln!("  {} (empty directory on all hosts, skipping)", p);
                        }
                    }
                    Some(files) => paths.extend(files.iter().cloned()),
                    None => paths.push(p.clone()),
                }
            }
            paths
        };

        if expanded_paths.is_empty() {
            continue;
        }

        sync_path_across(
            ctx,
            &scoped_hosts,
            &expanded_paths,
            limiter,
            dry_run,
            push_missing,
            *effective_source,
            entry.mode_bits()?,
            Arc::clone(sessions),
            summary,
            !verbose,
            host_file_map,
        )
        .await?;
    }

    Ok(())
}

/// Report every directory a host could list only in part.
fn record_partial_listings(
    host: &str,
    expansions: &HashMap<String, DirExpandResult>,
    summary: &mut SyncSummary,
    verbose: bool,
) {
    for (path, result) in expansions {
        if matches!(result, DirExpandResult::Partial(_)) {
            record_listing_failure(
                host,
                &format!("not all of '{path}' could be read"),
                summary,
                verbose,
            );
        }
    }
}

fn record_listing_failure(host: &str, reason: &str, summary: &mut SyncSummary, verbose: bool) {
    let msg = format!("directory listing failed: {reason}");
    if verbose {
        printer::print_host_line(host, "error", &msg);
    }
    tracing::warn!(host = %host, error = %reason, "directory listing failed");
    summary.add_host_failure(host, &msg);
}

/// A copy that cannot be hashed is unknown, not equal to anything: the file is
/// left alone on every host and the unreadable copies are reported (B88).
fn record_unreadable(
    summary: &mut SyncSummary,
    path: &str,
    found: &[FileInfo],
    show: bool,
) -> bool {
    let failed: Vec<(String, String)> = found
        .iter()
        .filter(|f| f.hash.is_empty())
        .map(|f| (f.host.clone(), "cannot read file to compare it".to_string()))
        .collect();
    if failed.is_empty() {
        return false;
    }
    for (host, msg) in &failed {
        if show {
            printer::print_host_line(host, "error", &format!("{path}: {msg}"));
        }
        tracing::warn!(host = %host, path, "{msg}");
    }
    summary.complete_file(path, &[], &[], &failed);
    true
}

fn record_not_found(summary: &mut SyncSummary, path: &str, missing: &[String]) {
    let mut hosts = missing.to_vec();
    hosts.sort();
    summary.add_skip_with_reason(
        path,
        &hosts.join(", "),
        "file not found on any reachable host",
    );
}

/// Write one `operation_log` row per receiving host and file, and one per
/// failure (B104).
async fn log_sync(
    ctx: &Context,
    host_file_map: &HashMap<String, (Vec<String>, Vec<String>)>,
    summary: &SyncSummary,
) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let mut rows: Vec<(String, String, &str, Option<String>)> = Vec::new();
    for (host, (synced, _)) in host_file_map {
        for path in synced {
            rows.push((host.clone(), format!("sync {path}"), "ok", None));
        }
    }
    for e in &summary.errors {
        let action = match &e.path {
            Some(p) => format!("sync {p}"),
            None => "sync".to_string(),
        };
        rows.push((e.host.clone(), action, "error", Some(e.message.clone())));
    }
    if rows.is_empty() {
        return Ok(());
    }
    ctx.db
        .transaction(move |tx| -> Result<()> {
            for (host, action, status, note) in &rows {
                if let Err(e) = tx.execute(
                    "INSERT INTO operation_log \
                     (timestamp, command, host, action, status, duration_ms, note) \
                     VALUES (?1, 'sync', ?2, ?3, ?4, 0, ?5)",
                    rusqlite::params![now, host, action, status, note],
                ) {
                    tracing::warn!(error = %e, "failed to record operation_log entry");
                }
            }
            Ok(())
        })
        .await
}

/// Record hosts whose metadata query failed: they count as failed hosts
/// (exit 3, ADR 0004) instead of silently dropping out of the sync.
fn record_collect_failures(failed: &[(String, String)], summary: &mut SyncSummary, verbose: bool) {
    for (host, reason) in failed {
        let msg = format!("metadata collection failed: {reason}");
        if verbose {
            printer::print_host_line(host, "error", &msg);
        }
        tracing::warn!(host = %host, error = %reason, "metadata collection failed");
        summary.add_host_failure(host, &msg);
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_path_across(
    ctx: &Context,
    hosts: &[Arc<HostEntry>],
    paths: &[String],
    limiter: &crate::host::concurrency::ConcurrencyLimiter,
    dry_run: bool,
    push_missing: bool,
    source_override: Option<&str>,
    mode: Option<u32>,
    sessions: Arc<dyn SessionPool>,
    summary: &mut SyncSummary,
    quiet: bool,
    host_file_map: &mut HashMap<String, (Vec<String>, Vec<String>)>,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }

    let batch_result =
        batch_collect_all_metadata(hosts, paths, ctx.timeout, ctx.concurrency(), &sessions).await?;
    record_collect_failures(&batch_result.failed, summary, !quiet);

    for path in paths {
        let Some(collect_result) = batch_result.per_file.get(path) else {
            continue;
        };

        if record_unreadable(summary, path, &collect_result.found, !quiet) {
            continue;
        }

        if collect_result.found.is_empty() {
            if !collect_result.missing.is_empty() {
                record_not_found(summary, path, &collect_result.missing);
                if !quiet {
                    crate::outln!("  {}: file not found on any reachable host", path);
                } else {
                    tracing::debug!(path, "file not found on any reachable host");
                }
            } else if !quiet {
                crate::outln!("  {}: no data collected", path);
            } else {
                tracing::debug!(path, "no data collected");
            }
            continue;
        }

        let decisions = if let Some(src) = source_override {
            let (decs, skip_info) = make_decisions_fixed_source(
                &collect_result.found,
                path,
                push_missing,
                &collect_result.missing,
                src,
            )?;
            if let Some((source, skipped_path)) = skip_info {
                if !quiet {
                    printer::print_host_line(
                        &source,
                        "skip",
                        &format!("does not have '{}'", skipped_path),
                    );
                } else {
                    tracing::debug!(
                        host = %source,
                        path = %skipped_path,
                        "source does not have path, skipping"
                    );
                }
                summary.add_skip_with_reason(
                    &skipped_path,
                    &source,
                    &format!("source '{}' does not have '{}'", source, skipped_path),
                );
                continue;
            }
            decs
        } else {
            if let Some((conflict_hosts, reason)) = skip_conflict_hosts(
                &collect_result.found,
                &ctx.config.settings.conflict_strategy,
            ) {
                record_conflict_skip(summary, path, &conflict_hosts, reason, !quiet);
                continue;
            }
            make_decisions(
                &collect_result.found,
                &ctx.config.settings.conflict_strategy,
                path,
                push_missing,
                &collect_result.missing,
            )
        };

        if decisions.is_empty() {
            let hosts_list: Vec<&str> = collect_result
                .found
                .iter()
                .map(|f| f.host.as_str())
                .collect();
            if !quiet {
                crate::outln!("  {} (all in sync)", path);
                printer::print_host_line("passed", "ok", &hosts_list.join(", "));
            } else {
                tracing::debug!(path, hosts = %hosts_list.join(", "), "all in sync");
            }
            summary.file_in_sync(&hosts_list);
            continue;
        }

        for decision in &decisions {
            let mut all_targets: Vec<&str> =
                decision.synced_hosts.iter().map(|s| s.as_str()).collect();
            all_targets.extend(decision.target_hosts.iter().map(|s| s.as_str()));
            if !quiet {
                crate::outln!(
                    "  {} → source: {} → targets: [{}] ({})",
                    decision.path,
                    decision.source_host,
                    all_targets.join(", "),
                    decision.reason
                );
            } else {
                tracing::debug!(
                    path = %decision.path,
                    source = %decision.source_host,
                    targets = %all_targets.join(", "),
                    reason = %decision.reason
                );
            }

            if !decision.synced_hosts.is_empty() {
                if !quiet {
                    printer::print_host_line("passed", "ok", &decision.synced_hosts.join(", "));
                } else {
                    tracing::debug!(hosts = %decision.synced_hosts.join(", "), "already in sync");
                }
            }

            for h in &decision.synced_hosts {
                host_file_map
                    .entry(h.clone())
                    .or_default()
                    .1
                    .push(decision.path.clone());
            }
            if dry_run {
                summary.plan(&decision.target_hosts, &decision.path);
                continue;
            }

            match distribute_pooled(hosts, decision, ctx.timeout, limiter, &sessions, mode).await {
                Ok((succeeded, failed_uploads)) => {
                    if !succeeded.is_empty() {
                        if !quiet {
                            printer::print_host_line("synced", "ok", &succeeded.join(", "));
                        } else {
                            tracing::debug!(hosts = %succeeded.join(", "), "synced");
                        }
                    }

                    if !failed_uploads.is_empty() {
                        let failed_names: Vec<&str> =
                            failed_uploads.iter().map(|(n, _)| n.as_str()).collect();
                        if !quiet {
                            printer::print_host_line("failed", "error", &failed_names.join(", "));
                        } else {
                            tracing::warn!(hosts = %failed_names.join(", "), "upload failed");
                        }
                    }

                    for target in &succeeded {
                        host_file_map
                            .entry(target.clone())
                            .or_default()
                            .0
                            .push(decision.path.clone());
                    }
                    summary.complete_file(
                        &decision.path,
                        &decision.synced_hosts,
                        &succeeded,
                        &failed_uploads,
                    );
                }
                Err(e) => {
                    if !quiet {
                        printer::print_host_line("failed", "error", &decision.source_host);
                    } else {
                        tracing::warn!(
                            host = %decision.source_host,
                            error = %e,
                            "download from source failed"
                        );
                    }
                    let all_failed: Vec<(String, String)> =
                        std::iter::once((decision.source_host.clone(), e.to_string()))
                            .chain(
                                decision
                                    .target_hosts
                                    .iter()
                                    .map(|t| (t.clone(), format!("source download failed: {}", e))),
                            )
                            .collect();
                    summary.complete_file(&decision.path, &decision.synced_hosts, &[], &all_failed);
                }
            }
        }
    }

    if dry_run && !quiet {
        crate::outln!("  [dry-run] No changes applied.");
    }

    Ok(())
}
#[cfg(test)]
mod tests;

#[cfg(test)]
mod integration_tests;

/// Report a path left untouched because its copies differ and
/// `conflict_strategy = skip` (B25: previously counted as in sync).
fn record_conflict_skip(
    summary: &mut SyncSummary,
    path: &str,
    hosts: &[String],
    reason: &str,
    show: bool,
) {
    let hosts = hosts.join(", ");
    if show {
        printer::print_host_line(
            "skip",
            "skip",
            &format!("conflict on '{}' between {}", path, hosts),
        );
    }
    summary.add_skip_with_reason(path, &hosts, reason);
}
