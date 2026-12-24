//! The completed-report popup.

use super::*;

/// Pre-rendered results popup (see [`App::results_view`]).
pub(super) struct ResultsView {
    pub(super) title: String,
    pub(super) lines: Vec<Line<'static>>,
}

impl App {
    /// Title and lines of the results popup for `report`, built once when the
    /// report arrives (B50) instead of on every frame.
    pub(super) fn results_view(&self, report: &CommandReport) -> ResultsView {
        // Extract common fields for any variant.
        let (host_count, executed_at, header_detail): (usize, &str, String) = match report {
            CommandReport::Check(r) => (r.hosts.len(), r.executed_at.as_str(), String::new()),
            CommandReport::Run(r) => (
                r.hosts.len(),
                r.executed_at.as_str(),
                format!("  cmd: {}", truncate(&r.command, 50)),
            ),
            CommandReport::Exec(r) => (
                r.hosts.len(),
                r.executed_at.as_str(),
                format!("  script: {}", truncate(&r.script, 50)),
            ),
            CommandReport::Sync(r) => (
                r.hosts.len(),
                r.executed_at.as_str(),
                format!(
                    "  mode:{} dry-run:{} total_synced:{}",
                    r.mode, r.dry_run, r.total_files_synced
                ),
            ),
            CommandReport::Cp(r) => (
                r.hosts.len(),
                r.executed_at.as_str(),
                format!(
                    "  {} → {}  ({} file(s)/host)",
                    truncate(&r.local, 30),
                    truncate(&r.remote, 24),
                    r.planned_files
                ),
            ),
            CommandReport::Log(r) => (
                r.entries.len(),
                r.executed_at.as_str(),
                format!(
                    "  query: last={} errors={}",
                    r.query_params.last, r.query_params.errors
                ),
            ),
            CommandReport::List(r) => (
                r.hosts.len(),
                r.executed_at.as_str(),
                format!("  checks:{} syncs:{}", r.checks.len(), r.syncs.len()),
            ),
        };

        let title =
            format!(" Results — {host_count} hosts  (↑↓/PgUp/PgDn scroll · Enter/Esc dismiss) ");

        let mut lines: Vec<Line<'static>> = Vec::new();

        // Helper closure to render a per-host row.
        let render_row = |host: &str, status: HostStatus, detail: &str, ms: Option<u64>| {
            let glyph = self.theme.glyphs.for_status(status);
            let color = match status {
                HostStatus::Online => self.theme.accent_checkout,
                HostStatus::Partial => self.theme.warning,
                HostStatus::Skipped => self.theme.inactive,
                _ => self.theme.error,
            };
            let ms_val = ms.unwrap_or(0);
            let line = format!(
                "  {} {:<16} ({:>4}ms) — {}",
                glyph,
                truncate(host, 16),
                ms_val,
                truncate(detail, 80),
            );
            Line::from(Span::styled(line, Style::default().fg(color)))
        };

        match report {
            CommandReport::Check(r) if r.hosts.is_empty() => {
                // `check_core` returns no hosts only when no entry applies.
                lines.push(Line::from("No check entries matched."));
                lines.push(Line::from(
                    "Pick one in Entries, or add a [[check]] in the Config tab.",
                ));
            }
            CommandReport::Check(r) => {
                let ok = r
                    .hosts
                    .iter()
                    .filter(|h| matches!(h.status, HostStatus::Online | HostStatus::Partial))
                    .count();
                let skipped = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Skipped)
                    .count();
                let fail = r.hosts.len() - ok - skipped;
                lines.push(Line::from(format!(
                    "Summary: {ok} ok / {fail} fail / {skipped} skipped    Executed: {executed_at}"
                )));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    lines.push(render_row(&h.host, h.status, &h.detail, h.duration_ms));
                }
            }
            CommandReport::Run(r) => {
                let ok = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Online)
                    .count();
                let skipped = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Skipped)
                    .count();
                let fail = r.hosts.len() - ok - skipped;
                lines.push(Line::from(format!(
                    "Summary: {ok} ok / {fail} fail / {skipped} skipped    Executed: {executed_at}"
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    lines.push(render_row(&h.host, h.status, &h.detail, h.duration_ms));
                    // Show first line of stdout for context.
                    if !h.stdout.is_empty() {
                        let first = h.stdout.lines().next().unwrap_or("").trim();
                        if !first.is_empty() {
                            lines.push(Line::from(format!("     ↳ {}", truncate(first, 70))));
                        }
                    }
                }
            }
            CommandReport::Exec(r) => {
                let ok = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Online)
                    .count();
                let skipped = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Skipped)
                    .count();
                let fail = r.hosts.len() - ok - skipped;
                lines.push(Line::from(format!(
                    "Summary: {ok} ok / {fail} fail / {skipped} skipped    Executed: {executed_at}"
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    lines.push(render_row(&h.host, h.status, &h.detail, h.duration_ms));
                    if !h.stdout.is_empty() {
                        let first = h.stdout.lines().next().unwrap_or("").trim();
                        if !first.is_empty() {
                            lines.push(Line::from(format!("     ↳ {}", truncate(first, 70))));
                        }
                    }
                }
            }
            CommandReport::Sync(r) => {
                let ok = r
                    .hosts
                    .iter()
                    .filter(|h| matches!(h.status, HostStatus::Online))
                    .count();
                let fail = r
                    .hosts
                    .iter()
                    .filter(|h| !matches!(h.status, HostStatus::Online))
                    .count();
                lines.push(Line::from(format!(
                    "Summary: {ok} ok / {fail} fail    synced:{} skipped:{}    Executed: {executed_at}",
                    r.total_files_synced, r.total_files_skipped
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    let detail = if h.files_synced > 0 || h.files_skipped > 0 {
                        format!("{} synced, {} skipped", h.files_synced, h.files_skipped)
                    } else {
                        h.detail.clone()
                    };
                    lines.push(render_row(&h.host, h.status, &detail, h.duration_ms));
                    for err in h.errors.iter().take(2) {
                        lines.push(Line::from(format!("     ↳ {}", truncate(err, 70))));
                    }
                }
            }
            CommandReport::Cp(r) => {
                let ok = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Online)
                    .count();
                let skipped = r
                    .hosts
                    .iter()
                    .filter(|h| h.status == HostStatus::Skipped)
                    .count();
                let fail = r.hosts.len() - ok - skipped;
                lines.push(Line::from(format!(
                    "Summary: {ok} ok / {fail} fail / {skipped} skipped    Executed: {executed_at}"
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    lines.push(render_row(&h.host, h.status, &h.detail, h.duration_ms));
                    for err in h.errors.iter().take(2) {
                        lines.push(Line::from(format!("     ↳ {}", truncate(err, 70))));
                    }
                }
            }
            CommandReport::Log(r) => {
                lines.push(Line::from(format!(
                    "Log Entries: {} queried    Executed: {executed_at}",
                    r.entries.len()
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for e in &r.entries {
                    lines.push(render_row(
                        &e.host,
                        e.status,
                        &format!(
                            "{} {} - {}",
                            e.command,
                            e.action,
                            e.note.as_deref().unwrap_or("")
                        ),
                        e.duration_ms.map(|d| d as u64),
                    ));
                }
            }
            CommandReport::List(r) => {
                lines.push(Line::from(format!(
                    "List Entries: {} hosts    Executed: {executed_at}",
                    r.hosts.len()
                )));
                lines.push(Line::from(header_detail));
                lines.push(Line::from(""));
                for h in &r.hosts {
                    lines.push(render_row(
                        &h.host,
                        HostStatus::Online,
                        &format!(
                            "ssh: {} shell: {} groups: {}",
                            h.ssh_host,
                            h.shell,
                            h.groups.join(",")
                        ),
                        None,
                    ));
                }
            }
        }

        ResultsView { title, lines }
    }

    pub(super) fn render_results_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let Some(view) = self.completed_view.as_ref() else {
            return;
        };
        let popup_area = centered_rect(75, 75, area);
        frame.render_widget(Clear, popup_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.border_active))
            .title(view.title.as_str());
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        // Clamp scroll to the rows as wrapped, not the logical lines (B109).
        let p = Paragraph::new(view.lines.clone()).wrap(Wrap { trim: false });
        let max_scroll = p
            .line_count(inner.width)
            .saturating_sub(inner.height as usize);
        let clamped_scroll = self.popup.completed_report_scroll.min(max_scroll);
        frame.render_widget(p.scroll((clamped_scroll as u16, 0)), inner);
        // Store back so End key settles at real bottom on next frame.
        self.popup.completed_report_scroll = clamped_scroll;
    }

    /// Completed-report popup: Esc/Enter dismiss, arrows/PgUp/PgDn scroll.
    pub(super) fn handle_results_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        if self.completed_report.is_none() {
            return Ok(None);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                self.completed_report = None;
                self.completed_view = None;
                self.popup.completed_report_scroll = 0;
                Ok(Some(true))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.popup.completed_report_scroll =
                    self.popup.completed_report_scroll.saturating_sub(1);
                Ok(Some(true))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.popup.completed_report_scroll =
                    self.popup.completed_report_scroll.saturating_add(1);
                Ok(Some(true))
            }
            KeyCode::PageUp => {
                self.popup.completed_report_scroll =
                    self.popup.completed_report_scroll.saturating_sub(10);
                Ok(Some(true))
            }
            KeyCode::PageDown => {
                self.popup.completed_report_scroll =
                    self.popup.completed_report_scroll.saturating_add(10);
                Ok(Some(true))
            }
            KeyCode::Home => {
                self.popup.completed_report_scroll = 0;
                Ok(Some(true))
            }
            KeyCode::End => {
                // Jump far enough down; render will clamp to actual content.
                self.popup.completed_report_scroll = usize::MAX / 2;
                Ok(Some(true))
            }
            _ => Ok(Some(false)),
        }
    }
}
