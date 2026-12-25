//! The `run`, `exec`, `cp` and `check` cores against [`MockSessionPool`] (B113).

use std::sync::Arc;

use super::report::{HostStatus, RunHostResult};
use super::{Context, TargetMode};
use crate::config::schema::{AppConfig, HostEntry};
use crate::host::pool::SshPool;
use crate::host::session_pool::{RemoteOutput, SessionPool};
use crate::host::session_pool_mock::MockSessionPool;

/// Hosts `ok`, `bad` and `gone`; `gone` is unreachable in [`mock`].
const CONFIG: &str = r#"
[[host]]
name = "ok"
ssh_host = "h-ok"
shell = "sh"
[[host]]
name = "bad"
ssh_host = "h-bad"
shell = "sh"
[[host]]
name = "gone"
ssh_host = "h-gone"
shell = "sh"
[[check]]
name = "default"
[[check.path]]
path = "/a"
label = "a"
[[check.path]]
path = "/b"
label = "b"
"#;

fn context(config: &str) -> (Context, Vec<Arc<HostEntry>>) {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::state::db::migrate_for_test(&conn);
    let config: AppConfig = toml::from_str(config).unwrap();
    let ctx = Context {
        config: Arc::new(config),
        config_path: None,
        db: crate::state::db::DbHandle::new(conn),
        timeout: 5,
        mode: TargetMode::All,
        serial: false,
        skip: vec![],
        auth_sender: None,
        cancel: Default::default(),
    };
    let hosts = ctx.resolve_hosts().unwrap();
    (ctx, hosts)
}

fn mock() -> MockSessionPool {
    MockSessionPool::new(vec!["h-ok".into(), "h-bad".into()]).with_failed_host("h-gone", "refused")
}

fn pool(mock: MockSessionPool, hosts: &[Arc<HostEntry>]) -> (SshPool, Arc<MockSessionPool>) {
    let mock = Arc::new(mock);
    let sessions: Arc<dyn SessionPool> = mock.clone();
    (SshPool::from_sessions(sessions, hosts), mock)
}

fn output(exit: i32, stdout: &str, stderr: &str) -> RemoteOutput {
    RemoteOutput {
        stdout: stdout.into(),
        stderr: stderr.into(),
        exit_code: Some(exit),
        success: exit == 0,
        truncated: false,
    }
}

/// `(command, host, status)` of the operation log, by host.
async fn log_rows(ctx: &Context) -> Vec<(String, String, String)> {
    ctx.db
        .transaction(|tx| {
            let mut stmt =
                tx.prepare("SELECT command, host, status FROM operation_log ORDER BY host")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok::<_, anyhow::Error>(rows)
        })
        .await
        .unwrap()
}

fn by_host<'a>(hosts: &'a [RunHostResult], name: &str) -> &'a RunHostResult {
    hosts.iter().find(|h| h.host == name).unwrap()
}

#[tokio::test]
async fn run_reports_every_host_and_logs_it() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_exec("h-ok", "uptime", output(0, "up 1 day\n", ""))
        .with_exec("h-bad", "uptime", output(2, "", "no such thing\n"));
    let (pool, mock) = pool(mock, &hosts);
    let report = super::run::run_on(&ctx, &hosts, pool, "uptime", false, "now".into(), None)
        .await
        .unwrap();

    let ok = by_host(&report.hosts, "ok");
    assert_eq!(ok.status, HostStatus::Online);
    assert_eq!(ok.stdout, "up 1 day\n");
    let bad = by_host(&report.hosts, "bad");
    assert_eq!(bad.status, HostStatus::Error);
    assert!(bad.detail.contains("no such thing"), "{}", bad.detail);
    assert_eq!(
        by_host(&report.hosts, "gone").status,
        HostStatus::Unreachable
    );
    assert!(mock.is_closed());
    let logged: Vec<String> = log_rows(&ctx).await.into_iter().map(|r| r.1).collect();
    assert_eq!(logged, ["bad", "gone", "ok"]);
}

/// B96: what a stopped command printed is kept.
#[tokio::test]
async fn run_keeps_the_output_of_a_stopped_command() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_interrupted("h-ok", "slow", "step one\n")
        .with_interrupted("h-bad", "slow", "");
    let (pool, _) = pool(mock, &hosts);
    let report = super::run::run_on(&ctx, &hosts, pool, "slow", false, "now".into(), None)
        .await
        .unwrap();
    let ok = by_host(&report.hosts, "ok");
    assert_eq!(ok.status, HostStatus::Error);
    assert_eq!(ok.stdout, "step one\n");
    assert!(ok.detail.contains("step one"), "{}", ok.detail);
}

#[tokio::test]
async fn run_sudo_is_refused_on_windows_without_running_anything() {
    let (ctx, hosts) = context(&CONFIG.replace("\"sh\"", "\"cmd\""));
    let (pool, mock) = pool(mock(), &hosts);
    let report = super::run::run_on(&ctx, &hosts, pool, "whoami", true, "now".into(), None)
        .await
        .unwrap();
    assert_eq!(by_host(&report.hosts, "ok").status, HostStatus::Error);
    assert!(mock.exec_calls().is_empty());
}

/// Run `name` (a script made in a temp dir) through `exec` on `hosts`.
async fn exec(
    ctx: &Context,
    hosts: &[Arc<HostEntry>],
    pool: SshPool,
    name: &str,
    keep: bool,
) -> super::report::ExecReport {
    let dir = tempfile::tempdir().unwrap();
    let script_path = dir.path().join(name);
    std::fs::write(&script_path, "echo hi\n").unwrap();
    let request = super::exec::ExecRequest {
        script: name,
        script_path: &script_path,
        sudo: false,
        keep,
    };
    super::exec::exec_on(ctx, hosts, pool, request, "now".into(), None)
        .await
        .unwrap()
}

fn commands_for(mock: &MockSessionPool, host: &str) -> Vec<String> {
    mock.exec_calls()
        .into_iter()
        .filter(|(h, _)| h == host)
        .map(|(_, c)| c)
        .collect()
}

#[tokio::test]
async fn exec_uploads_runs_and_removes_the_script() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_exec("h-ok", "rm -f", output(0, "", ""))
        .with_exec("h-ok", "s.sh", output(0, "hi\n", ""))
        .with_exec("h-bad", "rm -f", output(0, "", ""))
        .with_exec("h-bad", "s.sh", output(3, "partly\n", "boom\n"));
    let (pool, mock) = pool(mock, &hosts);
    let report = exec(&ctx, &hosts, pool, "s.sh", false).await;

    let find = |n: &str| report.hosts.iter().find(|h| h.host == n).unwrap();
    assert_eq!(find("ok").status, HostStatus::Online);
    assert_eq!(find("bad").status, HostStatus::Error);
    assert_eq!(find("bad").stdout, "partly\n");
    assert!(
        find("bad").detail.contains("exit 3"),
        "{}",
        find("bad").detail
    );
    for (host, _, remote) in mock.uploads() {
        assert!(remote.starts_with("/tmp/sshi_"), "{remote}");
        let cmds = commands_for(&mock, &host);
        assert_eq!(cmds.len(), 2, "{cmds:?}");
        assert!(cmds[0].contains(&remote) && !cmds[0].starts_with("rm"));
        assert!(cmds[1].starts_with("rm -f") && cmds[1].contains(&remote));
    }
    assert_eq!(mock.uploads().len(), 2);
    assert!(mock.upload_attrs().iter().all(|a| a.mode == Some(0o700)));
}

/// B96: a stopped script is removed all the same.
#[tokio::test]
async fn exec_removes_a_stopped_script() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_interrupted("h-ok", "/tmp/sshi_", "half\n")
        .with_interrupted("h-bad", "/tmp/sshi_", "");
    // Only `exec_cancellable` is stopped; `rm` goes through `exec`.
    let mock = Arc::new(
        mock.with_exec("h-ok", "rm -f", output(0, "", ""))
            .with_exec("h-bad", "rm -f", output(0, "", "")),
    );
    let pool = SshPool::from_sessions(mock.clone(), &hosts);
    let report = exec(&ctx, &hosts, pool, "s.sh", false).await;
    let ok = report.hosts.iter().find(|h| h.host == "ok").unwrap();
    assert_eq!(
        (ok.status, ok.stdout.as_str()),
        (HostStatus::Error, "half\n")
    );
    assert!(mock
        .exec_calls()
        .iter()
        .any(|(h, c)| h == "h-ok" && c.starts_with("rm -f")));
}

#[tokio::test]
async fn exec_keep_leaves_the_script() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_exec("h-ok", "s.sh", output(0, "", ""))
        .with_exec("h-bad", "s.sh", output(0, "", ""));
    let (pool, mock) = pool(mock, &hosts);
    exec(&ctx, &hosts, pool, "s.sh", true).await;
    assert!(mock.exec_calls().iter().all(|(_, c)| !c.starts_with("rm")));
}

#[tokio::test]
async fn exec_falls_back_to_the_home_directory_when_tmp_refuses() {
    let (ctx, hosts) = context(CONFIG);
    let mock = mock()
        .with_upload_error_under("h-ok", "/tmp/")
        .with_exec("h-ok", "s.sh", output(0, "", ""))
        .with_exec("h-bad", "s.sh", output(0, "", ""));
    let (pool, mock) = pool(mock, &hosts);
    exec(&ctx, &hosts, pool, "s.sh", true).await;
    let ran = commands_for(&mock, "h-ok");
    assert!(
        ran[0].contains("sshi_") && !ran[0].contains("/tmp/"),
        "{ran:?}"
    );
}

/// Two entries may name one machine: their uploads must not collide.
#[tokio::test]
async fn exec_gives_each_upload_its_own_name() {
    let (ctx, hosts) = context(&CONFIG.replace("\"h-bad\"", "\"h-ok\""));
    let mock =
        MockSessionPool::new(vec!["h-ok".into()]).with_exec("h-ok", "s.sh", output(0, "", ""));
    let (pool, mock) = pool(mock, &hosts);
    exec(&ctx, &hosts, pool, "s.sh", true).await;
    let uploads = mock.uploads();
    assert_eq!(uploads.len(), 2);
    assert_ne!(uploads[0].2, uploads[1].2);
}

#[tokio::test]
async fn exec_skips_a_host_with_another_shell() {
    let (ctx, hosts) = context(CONFIG);
    let (pool, mock) = pool(mock(), &hosts);
    let report = exec(&ctx, &hosts, pool, "s.ps1", false).await;
    let ok = report.hosts.iter().find(|h| h.host == "ok").unwrap();
    assert_eq!(ok.status, HostStatus::Skipped);
    assert!(mock.uploads().is_empty() && mock.exec_calls().is_empty());
}

/// B129: the outer PowerShell turns any native failure into exit 1.
#[tokio::test]
async fn exec_passes_on_a_powershell_scripts_exit_code() {
    let config = CONFIG.replace("shell = \"sh\"", "shell = \"powershell\"");
    let (ctx, hosts) = context(&config);
    let mock = mock().with_exec("h-ok", "$env:TEMP", output(0, "C:/t\n", ""));
    let (pool, mock) = pool(mock, &hosts);
    exec(&ctx, &hosts, pool, "s.ps1", true).await;
    let ran = commands_for(&mock, "h-ok");
    assert!(
        ran.iter()
            .any(|c| c.contains("powershell -File") && c.ends_with("; exit $LASTEXITCODE")),
        "{ran:?}"
    );
}

#[tokio::test]
async fn cp_reports_partial_and_unavailable_hosts_as_errors() {
    let (ctx, hosts) = context(CONFIG);
    let dir = tempfile::tempdir().unwrap();
    for name in ["one", "two"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    let local = format!("{}/*", dir.path().display());
    let transfers = super::cp::plan_transfers(&local, Some("/dest")).unwrap();
    assert_eq!(transfers.len(), 2);

    let mock = mock().with_upload_error("h-ok", "/dest/two", "disk full");
    let mock = mock.with_sftp_failed_host("h-bad", "no subsystem");
    let (pool, mock) = pool(mock, &hosts);
    let report = super::cp::cp_on(
        &ctx,
        &hosts,
        pool,
        &transfers,
        &local,
        "/dest".into(),
        "now".into(),
        None,
    )
    .await
    .unwrap();

    let find = |n: &str| report.hosts.iter().find(|h| h.host == n).unwrap();
    let ok = find("ok");
    assert_eq!(ok.status, HostStatus::Error);
    assert_eq!((ok.files_copied, ok.files_failed), (1, 1));
    assert!(ok.detail.contains("disk full"), "{}", ok.detail);
    assert_eq!(find("bad").status, HostStatus::Error);
    assert_eq!(find("gone").status, HostStatus::Unreachable);
    assert!(mock.uploads().iter().all(|u| u.0 == "h-ok"));
}

#[tokio::test]
async fn check_statuses_and_stored_rows() {
    for (b_on_bad, expected) in [("8", HostStatus::Online), ("MISSING", HostStatus::Partial)] {
        let (ctx, hosts) = context(CONFIG);
        let configs = super::check::build_host_check_configs(&ctx, &hosts, &[]);
        let mock = mock()
            .with_exec(
                "h-ok",
                "---PATH:",
                output(0, "---PATH:0\nMISSING\n---PATH:1\nMISSING\n", ""),
            )
            .with_exec(
                "h-bad",
                "---PATH:",
                output(0, &format!("---PATH:0\n4\n---PATH:1\n{b_on_bad}\n"), ""),
            );
        let (pool, _) = pool(mock, &hosts);
        let report = super::check::check_on(&ctx, &hosts, &configs, pool, chrono::Utc::now(), None)
            .await
            .unwrap();

        let status = |n: &str| report.hosts.iter().find(|h| h.host == n).unwrap().status;
        assert_eq!(status("ok"), HostStatus::Offline);
        assert_eq!(status("bad"), expected);
        assert_eq!(status("gone"), HostStatus::Unreachable);

        let stored: Vec<(String, i64)> = ctx
            .db
            .transaction(|tx| {
                let mut stmt =
                    tx.prepare("SELECT host, online FROM check_snapshots ORDER BY host")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok::<_, anyhow::Error>(rows)
            })
            .await
            .unwrap();
        assert_eq!(
            stored,
            [("bad".into(), 1), ("gone".into(), 0), ("ok".into(), 0)]
        );
        assert_eq!(log_rows(&ctx).await.len(), 3);
    }
}
