//! `cp` command — copy local files or directories to remote hosts (scp-style
//! fan-out). The local argument may be a single file, a directory (copied
//! recursively), or a single-level wildcard pattern (`dir/*.ext`) expanded by
//! sshi itself. The optional remote argument defaults to the remote home
//! directory; a leading `~` is expanded per host.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::host::sftp::UploadAttrs;
use anyhow::{bail, Result};

use crate::config::schema::HostEntry;
use crate::host::pool::SshPool;
use crate::output::printer;
use crate::output::report::maybe_write_report;
use crate::output::summary::Summary;

use super::fanout::FanOut;
use super::report::{
    default_printer_sink, CommandReport, CpHostResult, CpReport, HostOutcome, HostStatus,
    ProgressSink,
};
use super::Context;

/// A single planned file transfer: local source → remote destination path.
#[derive(Debug, Clone)]
pub(crate) struct Transfer {
    local: PathBuf,
    remote: String,
}

/// Pure command core: plans the transfers, uploads them to each reachable
/// SFTP-capable host, writes the operation log, and returns a typed `CpReport`.
pub async fn cp_core(
    ctx: &Context,
    local: &str,
    remote: Option<&str>,
    progress: Option<&dyn ProgressSink>,
) -> Result<CpReport> {
    let transfers = plan_transfers(local, remote)?;
    let remote_base = remote.unwrap_or("~").to_string();

    let hosts = ctx.resolve_hosts()?;
    let executed_at = chrono::Utc::now().to_rfc3339();

    // Probe SCP/SFTP capability during setup (cp transfers exclusively via SFTP).
    let (pool, _connected) = SshPool::setup_with_options(
        &hosts,
        ctx.timeout,
        ctx.concurrency(),
        ctx.per_host_concurrency(),
        true,
        ctx.auth_sender.clone(),
    )
    .await?;

    cp_on(
        ctx,
        &hosts,
        pool,
        &transfers,
        local,
        remote_base,
        executed_at,
        progress,
    )
    .await
}

/// [`cp_core`] after connecting: everything that works on the pool.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn cp_on(
    ctx: &Context,
    hosts: &[Arc<HostEntry>],
    pool: SshPool,
    transfers: &[Transfer],
    local: &str,
    remote_base: String,
    executed_at: String,
    progress: Option<&dyn ProgressSink>,
) -> Result<CpReport> {
    let targets: Vec<String> = hosts.iter().map(|h| h.name.clone()).collect();
    let mut host_results: Vec<CpHostResult> = Vec::new();

    for (name, err) in pool.failed_hosts() {
        let detail = format!("unreachable — {}", err);
        if let Some(p) = progress {
            p.host_completed(&name, HostStatus::Unreachable, &detail, 0);
        }
        crate::commands::report::record_operation_log(
            &ctx.db,
            chrono::Utc::now().timestamp(),
            "cp",
            &name,
            &format!("cp {} -> {}", local, remote_base),
            HostStatus::Unreachable,
            0,
            Some(&detail),
            None,
        )
        .await;
        host_results.push(CpHostResult {
            host: name.clone(),
            status: HostStatus::Unreachable,
            duration_ms: None,
            detail,
            files_copied: 0,
            files_failed: transfers.len(),
            errors: vec![err],
        });
    }
    for (name, err) in pool.sftp_failed_hosts() {
        let detail = format!("sftp unavailable — {}", err);
        if let Some(p) = progress {
            p.host_completed(&name, HostStatus::Error, &detail, 0);
        }
        crate::commands::report::record_operation_log(
            &ctx.db,
            chrono::Utc::now().timestamp(),
            "cp",
            &name,
            &format!("cp {} -> {}", local, remote_base),
            HostStatus::Error,
            0,
            Some(&detail),
            None,
        )
        .await;
        host_results.push(CpHostResult {
            host: name.clone(),
            status: HostStatus::Error,
            duration_ms: None,
            detail,
            files_copied: 0,
            files_failed: transfers.len(),
            errors: vec![format!("sftp probe failed: {}", err)],
        });
    }

    let reachable = pool.filter_sftp_capable(hosts);

    let mut fan = FanOut::new(&pool);
    for host in &reachable {
        let task_host = Arc::clone(host);
        let transfers = transfers.to_vec();
        let timeout = ctx.timeout;
        let sessions = pool.session_pool.clone();
        fan.spawn(host, progress, async move {
            let mut copied = 0usize;
            let mut errors: Vec<String> = Vec::new();
            for t in &transfers {
                match sessions
                    .upload(
                        &task_host,
                        &t.local,
                        &t.remote,
                        attrs_for(&t.local),
                        timeout,
                    )
                    .await
                {
                    Ok(()) => copied += 1,
                    Err(e) => errors.push(format!("{}: {:#}", t.remote, e)),
                }
            }
            (copied, errors)
        });
    }

    while let Some(done) = fan.next().await {
        let (host, (copied, errors), elapsed) = done?;
        let ms = elapsed.as_millis() as u64;
        let now = chrono::Utc::now().timestamp();
        let failed = errors.len();

        let (status, detail) = if failed == 0 {
            (
                HostStatus::Online,
                format!("{} file(s) copied ({:.1}s)", copied, elapsed.as_secs_f64()),
            )
        } else if copied == 0 {
            (
                HostStatus::Error,
                format!(
                    "all {} transfer(s) failed ({:.1}s) — {}",
                    failed,
                    elapsed.as_secs_f64(),
                    errors.first().map(|s| s.as_str()).unwrap_or("unknown")
                ),
            )
        } else {
            (
                // A partial copy is a failed one: exit 3 or 4.
                HostStatus::Error,
                format!(
                    "{} of {} file(s) copied; {} failed ({:.1}s) — {}",
                    copied,
                    copied + failed,
                    failed,
                    elapsed.as_secs_f64(),
                    errors.first().map(|s| s.as_str()).unwrap_or("unknown")
                ),
            )
        };

        let note = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };

        crate::commands::report::record_operation_log(
            &ctx.db,
            now,
            "cp",
            &host.name,
            &format!("cp {} -> {}", local, remote_base),
            status,
            ms as i64,
            note.as_deref(),
            None,
        )
        .await;

        if let Some(p) = progress {
            p.host_completed(&host.name, status, &detail, ms);
        }
        host_results.push(CpHostResult {
            host: host.name.clone(),
            status,
            duration_ms: Some(ms),
            detail,
            files_copied: copied,
            files_failed: failed,
            errors,
        });
    }

    pool.shutdown().await;

    Ok(CpReport {
        executed_at,
        local: local.to_string(),
        remote: remote_base,
        planned_files: transfers.len(),
        targets,
        hosts: host_results,
    })
}

/// A file `cp` creates gets the local file's permissions (B87). Its time stays
/// the time of the copy: `cp` is a deliberate new write.
fn attrs_for(local: &std::path::Path) -> UploadAttrs {
    #[cfg(unix)]
    let source_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(local)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let source_mode = {
        let _ = local;
        None
    };
    UploadAttrs {
        source_mode,
        ..Default::default()
    }
}

/// Thin CLI wrapper: handles dry-run, calls `cp_core`, prints summary, writes
/// `--out` reports.
pub async fn run(
    ctx: &Context,
    local: &str,
    remote: Option<&str>,
    dry_run: bool,
    output: &crate::cli::OutputArgs,
) -> Result<HostOutcome> {
    ctx.ensure_report_path(output)?;
    if dry_run {
        let transfers = plan_transfers(local, remote)?;
        let remote_base = remote.unwrap_or("~");
        crate::outln!(
            "[dry-run] local: {}  →  remote base: {}",
            local,
            remote_base
        );
        crate::outln!("[dry-run] {} file(s) per host:", transfers.len());
        for t in &transfers {
            crate::outln!("  {} → {}", t.local.display(), t.remote);
        }
        let hosts = ctx.resolve_hosts()?;
        for host in &hosts {
            printer::print_host_line(&host.name, "ok", "would copy");
        }
        return Ok(HostOutcome::default());
    }

    let sink = default_printer_sink();
    let report = cp_core(ctx, local, remote, Some(&sink)).await?;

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
        "cp",
        ctx.config.settings.default_output_format.as_deref(),
    )?;

    Ok(raw.host_outcome())
}

/// Expand the local argument into concrete per-file transfers with their remote
/// destination paths.
///
/// Rules (scp-like):
/// - The remote base is the remote argument, or `~` when omitted.
/// - A single regular file with an explicit remote that does NOT end in `/` is
///   copied to that exact path (rename); otherwise files land under the base by
///   name.
/// - A directory is copied recursively, preserving its own name under the base.
pub(crate) fn plan_transfers(local: &str, remote: Option<&str>) -> Result<Vec<Transfer>> {
    let matches = expand_glob(local)?;
    let multi = matches.len() > 1;
    let base = remote.unwrap_or("~");
    // A wildcard always copies into the remote directory, however many match.
    let wildcard = Path::new(local)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains(['*', '?']));
    let rename_target = !multi && !wildcard && remote.map(|r| !r.ends_with('/')).unwrap_or(false);

    let mut transfers = Vec::new();
    for mut m in matches {
        // `dir/..` has no name of its own; a `..` left in the remote path
        // would climb out of the target directory.
        if m.components().next_back() == Some(std::path::Component::ParentDir) {
            m = std::fs::canonicalize(&m)
                .map_err(|e| anyhow::anyhow!("Cannot resolve {}: {}", m.display(), e))?;
        }
        let meta = std::fs::metadata(&m)
            .map_err(|e| anyhow::anyhow!("Cannot stat {}: {}", m.display(), e))?;
        if meta.is_dir() {
            let parent = m.parent().unwrap_or_else(|| Path::new(""));
            let files = walk_files(&m)?;
            if files.is_empty() {
                continue;
            }
            for f in files {
                let rel = f.strip_prefix(parent).unwrap_or(&f);
                let rel_str = path_to_remote_rel(rel);
                transfers.push(Transfer {
                    local: f.clone(),
                    remote: join_remote(base, &rel_str),
                });
            }
        } else {
            std::fs::File::open(&m)
                .map_err(|e| anyhow::anyhow!("Cannot read file {}: {}", m.display(), e))?;
            let name = m
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| anyhow::anyhow!("Invalid file name: {}", m.display()))?;
            let dest = if rename_target {
                base.to_string()
            } else {
                join_remote(base, name)
            };
            transfers.push(Transfer {
                local: m.clone(),
                remote: dest,
            });
        }
    }

    if transfers.is_empty() {
        bail!("No files to copy for '{}'", local);
    }
    Ok(transfers)
}

/// Expand a possibly-wildcarded local path into matching paths.
///
/// Only the final path component may contain `*` / `?` wildcards (single
/// directory level — the documented `dir/*.ext` form). A literal path must
/// exist or this errors. Leading `~` is expanded to the current user's home
/// directory (both Unix `~/…` and Windows `~\…` forms).
fn expand_glob(local: &str) -> Result<Vec<PathBuf>> {
    // Expand a leading `~` to the home directory before anything else.
    let expanded = crate::util::expand_tilde(Path::new(local))
        .to_string_lossy()
        .into_owned();
    let local = expanded.as_str();

    let path = Path::new(local);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();

    if !file_name.contains('*') && !file_name.contains('?') {
        if !path.exists() {
            bail!("Local path not found: {}", local);
        }
        return Ok(vec![path.to_path_buf()]);
    }

    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = dir.unwrap_or_else(|| Path::new("."));
    let mut matches: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("Cannot read directory {}: {}", dir.display(), e))?;
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if wildcard_match(file_name, name) {
                matches.push(entry.path());
            }
        }
    }
    matches.sort();
    if matches.is_empty() {
        bail!("No files matched pattern: {}", local);
    }
    Ok(matches)
}

/// Recursively collect all regular files under `dir`.
///
/// Symlinks are not followed (to prevent recursion loops) and are logged as
/// warnings. Unreadable entries or files return an error.
fn walk_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = std::fs::read_dir(&d)
            .map_err(|e| anyhow::anyhow!("Cannot read directory {}: {}", d.display(), e))?;
        for entry in entries {
            let entry = entry.map_err(|e| {
                anyhow::anyhow!("Cannot read directory entry in {}: {}", d.display(), e)
            })?;
            let p = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| anyhow::anyhow!("Cannot read file type for {}: {}", p.display(), e))?;
            if ft.is_symlink() {
                tracing::warn!("skipping symlink: {}", p.display());
                continue;
            }
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                std::fs::File::open(&p)
                    .map_err(|e| anyhow::anyhow!("Cannot read file {}: {}", p.display(), e))?;
                out.push(p);
            } else {
                tracing::warn!("skipping special file: {}", p.display());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Join a remote base directory with a relative path using forward slashes
/// (SFTP path separator), trimming a trailing slash on the base.
fn join_remote(base: &str, rel: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), rel)
}

/// Render a relative path with forward-slash separators for the remote side.
fn path_to_remote_rel(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Match a file name against a simple wildcard pattern supporting `*` (any
/// run, including empty) and `?` (exactly one character). Backtracking glob.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_and_parent_paths_stay_inside_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("up/sub")).unwrap();
        std::fs::write(tmp.path().join("up/c.toml"), "c").unwrap();
        let at = |p: &str| tmp.path().join(p).to_string_lossy().into_owned();

        let one = plan_transfers(&at("up/*.toml"), Some("~/etc")).unwrap();
        assert_eq!(one[0].remote, "~/etc/c.toml");

        let parent = plan_transfers(&at("up/sub/.."), Some("~/in")).unwrap();
        assert_eq!(parent[0].remote, "~/in/up/c.toml");
    }
    use std::fs;

    #[test]
    fn wildcard_basic() {
        assert!(wildcard_match("*.toml", "config.toml"));
        assert!(wildcard_match("*.toml", ".toml"));
        assert!(!wildcard_match("*.toml", "config.txt"));
        assert!(wildcard_match("file?.log", "file1.log"));
        assert!(!wildcard_match("file?.log", "file12.log"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("a*b*c", "axxbyyc"));
    }

    #[test]
    fn single_file_default_remote_uses_name() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("app.conf");
        fs::write(&f, b"x").unwrap();
        let t = plan_transfers(f.to_str().unwrap(), None).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].remote, "~/app.conf");
    }

    #[test]
    fn single_file_explicit_path_is_rename() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("app.conf");
        fs::write(&f, b"x").unwrap();
        let t = plan_transfers(f.to_str().unwrap(), Some("/etc/app/app.conf")).unwrap();
        assert_eq!(t[0].remote, "/etc/app/app.conf");
    }

    #[test]
    fn single_file_trailing_slash_remote_is_dir() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("app.conf");
        fs::write(&f, b"x").unwrap();
        let t = plan_transfers(f.to_str().unwrap(), Some("~/configs/")).unwrap();
        assert_eq!(t[0].remote, "~/configs/app.conf");
    }

    #[test]
    fn directory_is_recursive_and_preserves_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("assets");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();
        fs::write(src.join("sub/b.txt"), b"b").unwrap();
        let t = plan_transfers(src.to_str().unwrap(), Some("~/dest")).unwrap();
        let mut remotes: Vec<String> = t.iter().map(|x| x.remote.clone()).collect();
        remotes.sort();
        assert_eq!(
            remotes,
            vec!["~/dest/assets/a.txt", "~/dest/assets/sub/b.txt"]
        );
    }

    #[test]
    fn wildcard_matches_multiple_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.toml"), b"a").unwrap();
        fs::write(dir.path().join("b.toml"), b"b").unwrap();
        fs::write(dir.path().join("c.txt"), b"c").unwrap();
        let pattern = format!("{}/*.toml", dir.path().display());
        let t = plan_transfers(&pattern, Some("~/configs/")).unwrap();
        assert_eq!(t.len(), 2);
        assert!(t.iter().all(|x| x.remote.starts_with("~/configs/")));
    }

    #[test]
    fn missing_local_errors() {
        assert!(plan_transfers("/no/such/path/xyz", None).is_err());
    }

    #[test]
    fn walk_files_skips_symlink_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("file.txt");
        fs::write(&f, b"hello").unwrap();
        let sym = dir.path().join("link.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&f, &sym).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&f, &sym).unwrap();

        let files = walk_files(dir.path()).unwrap();
        assert_eq!(files, vec![f]);
    }

    #[cfg(unix)]
    #[test]
    fn walk_files_unreadable_file_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("secret.txt");
        fs::write(&f, b"secret").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();

        let res = walk_files(dir.path());
        assert!(res.is_err());
        let err = res.unwrap_err().to_string();
        assert!(err.contains("Cannot read file"));

        // Restore permissions for cleanup
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
    }
}
