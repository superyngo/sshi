//! Starting, previewing, cancelling and showing the progress of an operation.

use super::*;

/// How long a cancelled `run` / `exec` may take to stop and clean up.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

impl App {
    /// Run the currently-selected operation. Shared by Enter-on-Execute and the
    /// `e` hotkey. Returns whether the frame should redraw.
    /// Run, but ask first when a mutating operation would hit every host for
    /// real (target All, dry-run off) — K4.
    pub(super) fn request_execute(&mut self) -> bool {
        if let Some(error) = self.entry_selection_error() {
            self.error = Some(error);
            return true;
        }
        let broad = self.target_filter.mode == TargetFilterMode::All
            && !self.operate.dry_run
            && !matches!(self.operate.operation, OperationKind::Check);
        if broad {
            self.run_confirm = Some(self.target_count());
            return true;
        }
        self.trigger_execute()
    }

    /// Why the picked check/sync entries cannot run: one may have been renamed
    /// or deleted since it was picked (B124).
    fn entry_selection_error(&self) -> Option<String> {
        let (kind, field, available): (_, _, Vec<&str>) = match self.operate.operation {
            OperationKind::Check => (
                "check",
                &self.operate.check_name,
                self.config
                    .check
                    .iter()
                    .filter_map(|e| e.name.as_deref())
                    .collect(),
            ),
            OperationKind::Sync => (
                "sync",
                &self.operate.sync_name,
                self.config
                    .sync
                    .iter()
                    .filter_map(|e| e.name.as_deref())
                    .collect(),
            ),
            _ => return None,
        };
        let names = comma_names(&field.value);
        // A sync has no default entry, so it needs a name or a path (B125).
        if kind == "sync" && names.is_empty() && self.operate.sync_adhoc_files.is_empty() {
            return Some("Nothing to sync. Pick entries or add a path.".to_string());
        }
        crate::commands::ensure_names_exist(kind, &available, &names)
            .err()
            .map(|e| format!("{e:#}. Press Enter on Entries to pick again."))
    }

    pub(super) fn trigger_execute(&mut self) -> bool {
        // Feed the shared dry-run toggle into the sync path.
        self.operate.sync_dry_run = self.operate.dry_run;
        // Ensure the per-host timeout reflects the Timeout field.
        self.last_timeout_secs = self.target_filter.timeout;
        // sync_core honours dry-run internally; check/run/exec cores do not, so
        // preview them synthetically without contacting any host.
        if self.operate.dry_run && !matches!(self.operate.operation, OperationKind::Sync) {
            return self.dry_run_preview();
        }
        match self.operate.operation {
            OperationKind::Check => self.execute_check(),
            OperationKind::Run => self.execute_run(),
            OperationKind::Exec => self.execute_exec(),
            OperationKind::Sync => self.execute_sync(),
            OperationKind::Cp => self.execute_cp(),
        }
    }

    /// Trimmed `-o/--out` report path, or None when the field is empty.
    pub(super) fn out_path(&self) -> Option<String> {
        let v = self.operate.out_input.value.trim().to_string();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    }

    /// Build a synthetic completed report previewing which hosts a
    /// check/run/exec dry-run would touch, without contacting any host. Sync is
    /// excluded (its core honours `dry_run` itself). Returns true (redraw).
    pub(super) fn dry_run_preview(&mut self) -> bool {
        use crate::commands::report::{
            CheckHostResult, CheckReport, CpHostResult, CpReport, ExecHostResult, ExecReport,
            RunHostResult, RunReport,
        };

        if self.running_op.is_some() {
            self.error = Some("Operation already running".to_string());
            return true;
        }
        let target_mode = build_target_mode(&self.target_filter, &self.config);
        let targets: Vec<String> =
            match resolve_target_names(&target_mode, &self.config, &self.target_filter.skip) {
                Ok(t) if !t.is_empty() => t,
                Ok(_) => {
                    self.error = Some("No hosts matched the current filter.".to_string());
                    return true;
                }
                Err(e) => {
                    self.error = Some(format!("Filter error: {e:#}"));
                    return true;
                }
            };

        let executed_at = chrono::Utc::now().to_rfc3339();
        let detail = "would execute (dry-run)".to_string();
        let report = match self.operate.operation {
            OperationKind::Check => CommandReport::Check(CheckReport {
                executed_at,
                enabled_metrics: Vec::new(),
                targets: targets.clone(),
                hosts: targets
                    .iter()
                    .map(|h| CheckHostResult {
                        host: h.clone(),
                        status: HostStatus::Skipped,
                        duration_ms: None,
                        detail: "would collect metrics (dry-run)".to_string(),
                        metrics_succeeded: 0,
                        metrics_failed: 0,
                        data: serde_json::json!({}),
                        raw_stdout: String::new(),
                        raw_stderr: String::new(),
                    })
                    .collect(),
            }),
            OperationKind::Run => {
                let command = self.operate.run_command.value.trim().to_string();
                if command.is_empty() {
                    self.error = Some("Command field is empty.".to_string());
                    return true;
                }
                CommandReport::Run(RunReport {
                    executed_at,
                    command,
                    targets: targets.clone(),
                    hosts: targets
                        .iter()
                        .map(|h| RunHostResult {
                            host: h.clone(),
                            status: HostStatus::Skipped,
                            duration_ms: None,
                            detail: detail.clone(),
                            stdout: String::new(),
                            stderr: String::new(),
                        })
                        .collect(),
                })
            }
            OperationKind::Exec => {
                let script = self.operate.exec_script.value.trim().to_string();
                if script.is_empty() {
                    self.error = Some("Script path field is empty.".to_string());
                    return true;
                }
                CommandReport::Exec(ExecReport {
                    executed_at,
                    script,
                    targets: targets.clone(),
                    hosts: targets
                        .iter()
                        .map(|h| ExecHostResult {
                            host: h.clone(),
                            status: HostStatus::Skipped,
                            duration_ms: None,
                            detail: detail.clone(),
                            stdout: String::new(),
                            stderr: String::new(),
                        })
                        .collect(),
                })
            }
            OperationKind::Sync => unreachable!("sync dry-run is handled by sync_core"),
            OperationKind::Cp => {
                let local = self.operate.cp_local.value.trim().to_string();
                if local.is_empty() {
                    self.error = Some("Local path field is empty.".to_string());
                    return true;
                }
                let remote = {
                    let r = self.operate.cp_remote.value.trim();
                    if r.is_empty() {
                        "~".to_string()
                    } else {
                        r.to_string()
                    }
                };
                CommandReport::Cp(CpReport {
                    executed_at,
                    local,
                    remote,
                    planned_files: 0,
                    targets: targets.clone(),
                    hosts: targets
                        .iter()
                        .map(|h| CpHostResult {
                            host: h.clone(),
                            status: HostStatus::Skipped,
                            duration_ms: None,
                            detail: detail.clone(),
                            files_copied: 0,
                            files_failed: 0,
                            errors: Vec::new(),
                        })
                        .collect(),
                })
            }
        };

        let n = targets.len();
        self.popup.progress_scroll = None;
        self.completed_view = Some(self.results_view(&report));
        self.completed_report = Some(report);
        self.popup.completed_report_scroll = 0;
        self.error = Some(format!(
            "Dry-run preview — {n} target(s), no hosts contacted"
        ));
        true
    }

    /// Start one operation against the current target filter — the shared
    /// scaffolding of every `execute_*` (B53): one operation at a time, target
    /// resolution, a fresh `Context`, the cancel token, the progress bridge
    /// and the `RunningOp` bookkeeping. `op` runs the command core with the
    /// context and progress sink and returns its report.
    pub(super) fn launch_operation<F, Fut>(&mut self, winds_down: bool, op: F) -> bool
    where
        F: FnOnce(Context, EventSender) -> Fut + Send + 'static,
        Fut: Future<Output = Result<CommandReport>> + Send + 'static,
    {
        if self.running_op.is_some() {
            self.error = Some("Operation already running".to_string());
            return true;
        }
        if let Some(out) = self.out_path() {
            let default = self.config.settings.default_output_format.as_deref();
            if let Err(e) = crate::output::report::check_report_path(&out, default) {
                self.error = Some(format!("{e:#}"));
                return true;
            }
        }
        let target_mode = build_target_mode(&self.target_filter, &self.config);
        let targets: Vec<String> =
            match resolve_target_names(&target_mode, &self.config, &self.target_filter.skip) {
                Ok(t) if !t.is_empty() => t,
                Ok(_) => {
                    self.error = Some("No hosts matched the current filter.".to_string());
                    return true;
                }
                Err(e) => {
                    self.error = Some(format!("Filter error: {e:#}"));
                    return true;
                }
            };

        let serial = self.target_filter.serial;
        let timeout = self.last_timeout_secs;
        let mode_for_op = target_mode.clone();
        let cfg = Arc::clone(&self.config);
        let cfg_path = self.config_path.clone();
        let skip = self.target_filter.skip.clone();
        let event_tx = self.event_tx.clone();
        let auth_sender = self.auth_bridge_tx.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_for_task = cancel.clone();

        // `Context`, `HostEntry` and `AppConfig` are `Send + Sync`, so the
        // operation runs directly on the multi-thread runtime.
        tokio::spawn(async move {
            let ctx = match Context::from_tui_parts(
                cfg,
                cfg_path,
                target_mode,
                serial,
                timeout,
                skip,
                auth_sender,
            ) {
                Ok(c) => c,
                Err(e) => {
                    let _ = event_tx.send(TuiEvent::OperationError(format!("{e:#}")));
                    return;
                }
            };
            let sink = EventSender::new(event_tx.clone());
            let stop = ctx.cancel.clone();
            let op = op(ctx, sink);
            tokio::pin!(op);
            let outcome = tokio::select! {
                res = &mut op => res,
                _ = cancel_for_task.cancelled() => {
                    stop.cancel();
                    let _ = event_tx.send(TuiEvent::OperationCancelled);
                    // `run` / `exec` get a moment to stop their remote
                    // commands (B96); everything else is dropped at once.
                    if winds_down {
                        let _ = tokio::time::timeout(CANCEL_GRACE, op).await;
                    }
                    return;
                }
            };
            let _ = event_tx.send(match outcome {
                Ok(report) => TuiEvent::OperationFinished(report),
                Err(e) => TuiEvent::OperationError(format!("{e:#}")),
            });
        });

        self.popup.progress_scroll = None;
        self.running_op = Some(RunningOp {
            cancel,
            started_at: std::time::Instant::now(),
            targets,
            host_outcomes: Vec::new(),
            mode: mode_for_op,
            out: self.out_path(),
        });
        true
    }

    /// Execute a `check` operation against the current target filter.
    pub(super) fn execute_check(&mut self) -> bool {
        let names = comma_names(&self.operate.check_name.value);
        self.launch_operation(false, move |ctx, sink| async move {
            crate::commands::check::check_core(&ctx, &names, Some(&sink))
                .await
                .map(CommandReport::from)
        })
    }

    /// Execute a `run` command against the current target filter.
    pub(super) fn execute_run(&mut self) -> bool {
        let command = self.operate.run_command.value.trim().to_string();
        if command.is_empty() {
            self.error = Some("Command field is empty.".to_string());
            return true;
        }
        let sudo = self.operate.run_sudo;
        self.launch_operation(true, move |ctx, sink| async move {
            crate::commands::run::run_core(&ctx, &command, sudo, Some(&sink))
                .await
                .map(CommandReport::from)
        })
    }

    /// Execute an `exec` (script upload + run) against the current target filter.
    pub(super) fn execute_exec(&mut self) -> bool {
        let script = self.operate.exec_script.value.trim().to_string();
        if script.is_empty() {
            self.error = Some("Script path field is empty.".to_string());
            return true;
        }
        let (sudo, keep) = (self.operate.exec_sudo, self.operate.exec_keep);
        self.launch_operation(true, move |ctx, sink| async move {
            crate::commands::exec::exec_core(&ctx, &script, sudo, keep, Some(&sink))
                .await
                .map(CommandReport::from)
        })
    }

    /// Execute a `cp` operation against the current target filter.
    pub(super) fn execute_cp(&mut self) -> bool {
        let local = self.operate.cp_local.value.trim().to_string();
        if local.is_empty() {
            self.error = Some("Local path field is empty.".to_string());
            return true;
        }
        let remote_raw = self.operate.cp_remote.value.trim().to_string();
        let remote = (!remote_raw.is_empty()).then_some(remote_raw);
        self.launch_operation(false, move |ctx, sink| async move {
            crate::commands::cp::cp_core(&ctx, &local, remote.as_deref(), Some(&sink))
                .await
                .map(CommandReport::from)
        })
    }

    /// Execute a `sync` operation against the current target filter. Config
    /// entry names and ad-hoc paths are passed together; the sync core merges
    /// both (plus the optional source override).
    pub(super) fn execute_sync(&mut self) -> bool {
        let dry_run = self.operate.sync_dry_run;
        let adhoc_files = self.operate.sync_adhoc_files.clone();
        let names = comma_names(&self.operate.sync_name.value);
        let source = self.operate.sync_source_input.value.trim().to_string();
        let source_override = (!source.is_empty()).then_some(source);
        self.launch_operation(false, move |ctx, sink| async move {
            crate::commands::sync::sync_core(
                &ctx,
                &adhoc_files,
                &names,
                dry_run,
                source_override.as_deref(),
                Some(&sink),
            )
            .await
        })
    }

    /// Running operation: Esc cancels (cooperatively), tab jumps and progress scrolling.
    pub(super) fn handle_running_op_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        let Some(op) = self.running_op.as_ref() else {
            return Ok(None);
        };
        if key.code == KeyCode::Esc {
            op.cancel.cancel();
            return Ok(Some(true));
        }
        // While running, ignore most keys except 1/2/3 tab switches, Ctrl+C,
        // and Up/Down which scroll the progress popup.
        match key.code {
            KeyCode::Char('1') => {
                self.goto_tab(TabId::Config);
                Ok(Some(true))
            }
            KeyCode::Char('2') => {
                self.goto_tab(TabId::Operate);
                Ok(Some(true))
            }
            KeyCode::Char('3') => {
                self.goto_tab(TabId::View);
                Ok(Some(true))
            }
            KeyCode::Tab => {
                self.goto_tab(self.active_tab.next());
                Ok(Some(true))
            }
            KeyCode::BackTab => {
                self.goto_tab(self.active_tab.prev());
                Ok(Some(true))
            }
            KeyCode::Up | KeyCode::Char('k') if self.active_tab == TabId::Operate => {
                // Enable manual scroll: lock to current position if auto-scrolling.
                let outcomes_len = self
                    .running_op
                    .as_ref()
                    .map_or(0, |o| o.host_outcomes.len());
                let current = self
                    .popup
                    .progress_scroll
                    .unwrap_or(outcomes_len.saturating_sub(12));
                self.popup.progress_scroll = Some(current.saturating_sub(1));
                Ok(Some(true))
            }
            KeyCode::Down | KeyCode::Char('j') if self.active_tab == TabId::Operate => {
                let outcomes_len = self
                    .running_op
                    .as_ref()
                    .map_or(0, |o| o.host_outcomes.len());
                let current = self
                    .popup
                    .progress_scroll
                    .unwrap_or(outcomes_len.saturating_sub(12));
                let max_start = outcomes_len.saturating_sub(12);
                let next = (current + 1).min(max_start);
                // If scrolled to the auto-scroll position, clear manual scroll.
                if next >= max_start {
                    self.popup.progress_scroll = None;
                } else {
                    self.popup.progress_scroll = Some(next);
                }
                Ok(Some(true))
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
                if self.active_tab == TabId::Operate =>
            {
                // Page size matches the 12-row progress window.
                let outcomes_len = self
                    .running_op
                    .as_ref()
                    .map_or(0, |o| o.host_outcomes.len());
                let max_start = outcomes_len.saturating_sub(12);
                let current = self.popup.progress_scroll.unwrap_or(max_start);
                match key.code {
                    KeyCode::PageUp => {
                        self.popup.progress_scroll = Some(current.saturating_sub(12));
                    }
                    KeyCode::PageDown => {
                        let next = (current + 12).min(max_start);
                        if next >= max_start {
                            self.popup.progress_scroll = None;
                        } else {
                            self.popup.progress_scroll = Some(next);
                        }
                    }
                    KeyCode::Home => self.popup.progress_scroll = Some(0),
                    // End resumes auto-scroll to the latest output.
                    KeyCode::End => self.popup.progress_scroll = None,
                    _ => {}
                }
                Ok(Some(true))
            }
            _ => Ok(Some(false)),
        }
    }

    pub(super) fn render_progress_popup(&self, area: Rect, frame: &mut ratatui::Frame) {
        let Some(op) = &self.running_op else {
            return;
        };
        let op_name = match self.operate.operation {
            OperationKind::Check => "check",
            OperationKind::Run => "run",
            OperationKind::Exec => "exec",
            OperationKind::Sync => "sync",
            OperationKind::Cp => "cp",
        };
        operate_tab::render_progress_popup(
            &self.theme,
            op_name,
            &op.host_outcomes,
            &op.targets,
            op.started_at.elapsed().as_secs(),
            op.completed_count(),
            self.popup.progress_scroll,
            area,
            frame,
        );
    }
}
