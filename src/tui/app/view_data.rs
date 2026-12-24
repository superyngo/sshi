//! Data behind the View tab: loading, filtering and export.

use super::*;

impl App {
    pub(super) fn execute_view_export(&mut self, path: &str) -> Result<()> {
        let target_mode = build_target_mode(&self.target_filter, &self.config);
        // UTC, like every CLI report (`checkout_core`, `*_core`).
        let executed_at = chrono::Utc::now().to_rfc3339();

        let (op_report, command) = match self.view.op {
            ViewOperationKind::Checkout => {
                // Same builder as `checkout --out` (B54); the exported
                // targets are the rows on screen.
                let targets: Vec<String> = self
                    .checkout_snapshots
                    .iter()
                    .map(|s| s.host.clone())
                    .collect();
                let op_report = crate::commands::checkout::checkout_operation_report(
                    &executed_at,
                    &target_mode,
                    &targets,
                    &self.checkout_snapshots,
                );
                (op_report, "checkout")
            }
            ViewOperationKind::Log => {
                use crate::commands::report::{
                    CommandReport, HostStatus, LogHostResult, LogQueryParams, LogReport,
                };

                let entries: Vec<LogHostResult> = self
                    .view
                    .log
                    .iter()
                    .map(|r| {
                        let status = match r.status.as_str() {
                            "ok" => HostStatus::Online,
                            "skipped" => HostStatus::Skipped,
                            _ => HostStatus::Error,
                        };
                        let time_str = chrono::DateTime::from_timestamp(r.ts, 0)
                            .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_else(|| r.ts.to_string());
                        LogHostResult {
                            host: r.host.clone(),
                            status,
                            duration_ms: r.duration_ms,
                            timestamp: time_str,
                            command: r.command.clone(),
                            action: r.action.clone(),
                            note: r.note.clone(),
                        }
                    })
                    .collect();

                let action_filter_str = self
                    .view
                    .log_action
                    .as_ref()
                    .map(|a| a.as_str().to_string());

                let report = CommandReport::Log(LogReport {
                    executed_at: executed_at.clone(),
                    query_params: LogQueryParams {
                        last: self.view.log_last,
                        since: {
                            let val = self.view.log_since_input.value.trim().to_string();
                            if val.is_empty() {
                                None
                            } else {
                                Some(val)
                            }
                        },
                        host: {
                            let val = self.view.log_host_input.value.trim().to_string();
                            if val.is_empty() {
                                None
                            } else {
                                Some(val)
                            }
                        },
                        action: action_filter_str,
                        errors: self.view.log_errors,
                    },
                    entries,
                });

                let op_report = crate::output::report::to_operation_report(&report, &target_mode);
                (op_report, "log")
            }
            ViewOperationKind::List => {
                use crate::commands::report::{CommandReport, ListHostResult, ListReport};

                let list_data = self
                    .view
                    .list
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("No list data loaded"))?;

                let list_hosts: Vec<ListHostResult> = list_data
                    .hosts
                    .iter()
                    .map(|h| ListHostResult {
                        host: h.name.clone(),
                        ssh_host: h.ssh_host.clone(),
                        shell: h.shell.to_string(),
                        groups: h.groups.clone(),
                    })
                    .collect();

                let report = CommandReport::List(ListReport {
                    executed_at: executed_at.clone(),
                    targets: list_data.hosts.iter().map(|h| h.name.clone()).collect(),
                    hosts: list_hosts,
                    checks: list_data.checks.clone(),
                    syncs: list_data.syncs.clone(),
                });

                let op_report = crate::output::report::to_operation_report(&report, &target_mode);
                (op_report, "list")
            }
        };

        self.spawn_report_write(op_report, path.to_string(), command);
        Ok(())
    }

    /// Write `op_report` on a blocking thread; the outcome comes back as a
    /// `TuiEvent::Notice` so no file I/O runs on the event thread (B50).
    pub(super) fn spawn_report_write(
        &self,
        op_report: crate::output::report::OperationReport,
        path: String,
        command: &'static str,
    ) {
        let default_fmt = self.config.settings.default_output_format.clone();
        let tx = self.event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let msg = match crate::output::report::write_report(
                &op_report,
                &path,
                command,
                default_fmt.as_deref(),
            ) {
                Ok(written) => format!("Report written to {written}"),
                Err(e) => format!("Report write failed: {e:#}"),
            };
            let _ = tx.send(TuiEvent::Notice(msg));
        });
    }

    pub(super) fn maybe_reload_checkout(&mut self) {
        if !self.db_stale {
            return;
        }
        match self.view_context(TargetMode::All, Vec::new()) {
            Ok(tmp_ctx) => {
                let host_names: Vec<&str> =
                    self.config.host.iter().map(|h| h.name.as_str()).collect();
                match fetch_latest_snapshots(&tmp_ctx, &host_names) {
                    Ok(snaps) => {
                        self.checkout_all_snapshots = snaps;
                        self.apply_checkout_filter();
                        self.db_stale = false;
                    }
                    Err(e) => {
                        self.error = Some(format!("View query failed: {e:#}"));
                        tracing::warn!("Checkout snapshot fetch failed: {e}");
                        // Leave db_stale true so the next reload retries.
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Checkout DB reload failed: {e}");
                // Leave db_stale true so the next OperationFinished retries.
            }
        }
    }

    /// Filter `checkout_all_snapshots` by the current `target_filter` host/group
    /// selection and write the result into `checkout_snapshots`.
    pub(super) fn apply_checkout_filter(&mut self) {
        let target_mode = build_target_mode(&self.target_filter, &self.config);
        let visible: std::collections::HashSet<String> =
            resolve_target_names(&target_mode, &self.config, &self.target_filter.skip)
                .unwrap_or_default()
                .into_iter()
                .collect();
        if visible.is_empty() {
            // No filter active (or filter matches nothing): show all.
            self.checkout_snapshots = self.checkout_all_snapshots.clone();
        } else {
            self.checkout_snapshots = self
                .checkout_all_snapshots
                .iter()
                .filter(|s| visible.contains(&s.host))
                .cloned()
                .collect();
        }
        self.checkout_viewport
            .set_dims(self.checkout_snapshots.len(), 0);
    }

    /// Refresh the View tab result data for the active `view_op`.
    pub(super) fn refresh_view(&mut self) {
        // Clear the dirty flag only on a successful read; a failed db::open
        // leaves it set so the next render retries instead of showing stale/empty.
        match self.view.op {
            super::super::state::persist::ViewOperationKind::Checkout => {
                self.maybe_reload_checkout();
                self.apply_checkout_filter();
                // If combined mode is on, re-derive snapshots using per-metric
                // best-available lookback instead of the single latest snapshot.
                if self.view.checkout_combined {
                    if let Ok(ctx) = self.view_context(TargetMode::All, Vec::new()) {
                        let columns = crate::commands::checkout::DisplayColumns::from_context(&ctx);
                        let host_names: Vec<&str> = self
                            .checkout_snapshots
                            .iter()
                            .map(|s| s.host.as_str())
                            .collect();
                        if let Ok(combined) = crate::commands::checkout::fetch_combined_snapshots(
                            &ctx,
                            &host_names,
                            &columns.metrics,
                        ) {
                            self.checkout_snapshots = combined;
                        }
                    }
                }
                self.view.dirty = false;
            }
            super::super::state::persist::ViewOperationKind::List => {
                // List honors the target filter (the `f` popup applies to it).
                if let Ok(ctx) = self.view_context(
                    build_target_mode(&self.target_filter, &self.config),
                    self.target_filter.skip.clone(),
                ) {
                    // No host matches: the checks and syncs still apply (B120).
                    self.view.list =
                        Some(crate::commands::list::list_core(&ctx).unwrap_or_else(|_| {
                            crate::commands::list::ListData {
                                hosts: Vec::new(),
                                checks: self.config.check.clone(),
                                syncs: self.config.sync.clone(),
                            }
                        }));
                    self.view.dirty = false;
                }
            }
            super::super::state::persist::ViewOperationKind::Log => {
                if let Ok(ctx) = self.view_context(TargetMode::All, Vec::new()) {
                    let since = {
                        let v = self.view.log_since_input.value.trim().to_string();
                        if v.is_empty() {
                            None
                        } else {
                            Some(v)
                        }
                    };
                    let host = {
                        let v = self.view.log_host_input.value.trim().to_string();
                        if v.is_empty() {
                            None
                        } else {
                            Some(v)
                        }
                    };
                    let result = crate::commands::log::log_core(
                        &ctx,
                        self.view.log_last,
                        since,
                        host,
                        self.view.log_action.clone(),
                        self.view.log_errors,
                    );
                    match result {
                        Ok(log) => {
                            self.view.log = log;
                            if self
                                .error
                                .as_deref()
                                .is_some_and(|e| e.starts_with("View query failed"))
                            {
                                self.error = None;
                            }
                        }
                        Err(e) => {
                            self.view.log = Default::default();
                            self.error = Some(format!("View query failed: {e:#}"));
                        }
                    }
                    self.view.dirty = false;
                }
            }
        }
    }

    /// A `Context` for the queries behind the View tab (no SSH).
    fn view_context(&self, mode: TargetMode, skip: Vec<String>) -> Result<Context> {
        let conn = crate::state::db::open(self.config.settings.state_dir.as_deref())?;
        Ok(Context {
            cancel: Default::default(),
            config: Arc::clone(&self.config),
            config_path: self.config_path.clone(),
            db: crate::state::db::DbHandle::new(conn),
            timeout: self.last_timeout_secs,
            mode,
            serial: false,
            skip,
            auth_sender: None,
        })
    }
}
