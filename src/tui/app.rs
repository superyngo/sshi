//! `App` struct + main event loop + render dispatch.
//!
//! Phase 1a scope (per docs/spec/2026-05-06-tui-reconstruct.md §19): tab bar,
//! Config/Operate placeholders, minimal Checkout host table, status bar
//! with red `app.error`, terminal-size guard, minimal `?` help popup,
//! signal handlers (SIGHUP/SIGTERM on Unix, ctrl_c on Windows).
//!
//! Phase 4 (§19): Config tab 3-level read-only browser (section → entry → field)
//! + external editor 4-stage flow (§7.4) with content change detection.

use std::future::Future;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::{
    event::{
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute, terminal,
};
use futures::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Tabs, Wrap},
    Terminal,
};

use crate::cli::ActionFilter;
use crate::commands::checkout::{fetch_latest_snapshots, DisplayColumns, HostSnapshot};
use crate::commands::report::{CommandReport, HostStatus};
use crate::commands::{Context, TargetMode};
use crate::config::schema::AppConfig;
use crate::tui::state::persist::ViewOperationKind;

use super::app_state::{ExportPopup, OperateState, PopupState, ViewFocus, ViewState};
use super::async_bridge::{EventSender, RunningOp, TuiEvent};
use super::components::hitmap::{Hit, HitMap, List};
use super::components::input_field::{InputField, InputMode};
use super::components::member_picker::{MemberPicker, PickerResult, PickerTarget};
use super::components::popup::centered_rect;
use super::components::shared::truncate;
use super::components::viewport::Viewport;
use super::log_layer::LogBufferHandle;
use super::state::persist::{
    self, ActiveTab, OperationKind, TargetFilterMode, TargetFilterState, TuiPersistedState,
};
use super::tabs::config_tab::ConfigTabState;
use super::tabs::config_tab::{read_disk_text, ConfigZone};
use super::tabs::operate_tab::{self, OpField, OperateRenderData};
use super::tabs::TabId;
use super::theme::Theme;
use crate::host::auth::{SshAuthRequest, SshAuthSender};

/// Persist `config` to `path` if `dirty` is set; clear `dirty` on success.
/// On failure emits a `tracing::error!` — the caller is presumed to be the
/// shutdown path where no UI is available to display errors.
fn flush_config_if_dirty(
    dirty: &mut bool,
    config: &AppConfig,
    path: Option<&std::path::Path>,
    disk_text: &Option<String>,
) {
    if !*dirty {
        return;
    }
    if read_disk_text(path) != *disk_text {
        tracing::error!("config changed on disk; not saving on quit");
        return;
    }
    match crate::config::app::save(config, path) {
        Ok(()) => {
            *dirty = false;
        }
        Err(e) => {
            tracing::error!(error = %e, "failed to save config on quit");
        }
    }
}

const CONFLICT_MSG: &str =
    "Config changed on disk: not saved. R on Config tab reloads (drops your change)";

/// Idle time after the last state change before the TUI state file is written.
const STATE_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);
const MIN_COLS: u16 = 60;
const MIN_ROWS: u16 = 20;

/// Active section of the Info (`i`) popup. Cycles TabInfo → About → Help →
/// TabInfo via `Tab` inside the popup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InfoSection {
    #[default]
    TabInfo,
    About,
    Help,
}

impl InfoSection {
    pub fn next(self) -> Self {
        match self {
            Self::TabInfo => Self::About,
            Self::About => Self::Help,
            Self::Help => Self::TabInfo,
        }
    }
}

/// Active section of the Help (`?`) popup. Cycles Help → About → Help via
/// `Tab` inside the popup. Two-state mirror of `InfoSection` (the Help popup
/// has no per-tab info section).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HelpSection {
    #[default]
    Help,
    About,
}

impl HelpSection {
    pub fn next(self) -> Self {
        match self {
            Self::Help => Self::About,
            Self::About => Self::Help,
        }
    }
}

/// A popup layer above the tab body; see [`App::overlays`] for the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Overlay {
    Config,
    RunningOp,
    RunConfirm,
    Results,
    Log,
    Info,
    Help,
    MemberPicker,
    Export,
    Auth,
}

/// How long a cancelled `run` / `exec` may take to stop and clean up.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

pub struct App {
    /// B83: click / wheel targets recorded by the last frame.
    hits: HitMap,
    /// K5: text copied by `y`, written as OSC 52 by the run loop.
    pending_clipboard: Option<String>,
    /// One-shot status line ("Copied …"), cleared by the next key.
    notice: Option<String>,
    /// K4: host count of a pending "run on all hosts?" confirm.
    run_confirm: Option<usize>,
    pub active_tab: TabId,
    pub theme: Theme,
    pub error: Option<String>,
    pub help_open: bool,
    pub should_quit: bool,
    pub info_open: bool,
    pub checkout_viewport: Viewport,
    pub checkout_snapshots: Vec<HostSnapshot>,
    checkout_all_snapshots: Vec<HostSnapshot>,
    pub checkout_columns: DisplayColumns,
    pub config: Arc<AppConfig>,
    pub config_path: Option<PathBuf>,
    config_tab: ConfigTabState,
    needs_editor_open: bool,
    pub state_file_path: PathBuf,
    pub target_filter: TargetFilterState,
    pub operate: OperateState,
    pub view: ViewState,
    pub popup: PopupState,
    running_op: Option<RunningOp>,
    event_tx: tokio::sync::mpsc::UnboundedSender<TuiEvent>,
    event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<TuiEvent>>,
    completed_report: Option<CommandReport>,
    /// Results-popup title and lines for `completed_report`, built once on
    /// arrival (B50).
    completed_view: Option<ResultsView>,
    /// When the pending debounced state save is due (`None`: nothing pending).
    state_save_due: Option<tokio::time::Instant>,
    /// Last `(config, filter) → matched host count`, so frames don't
    /// re-resolve targets while neither changed (B50).
    target_count_memo: std::cell::RefCell<Option<(Arc<AppConfig>, TargetFilterState, usize)>>,
    db_stale: bool,
    last_timeout_secs: u64,
    log_overlay_open: bool,
    log_overlay_vp: Viewport,
    log_buffer: Option<LogBufferHandle>,
    auth_bridge_tx: Option<SshAuthSender>,
    help_vp: Viewport,
    info_vp: Viewport,
    info_section: InfoSection,
    help_section: HelpSection,
}

/// Pre-rendered results popup (see [`App::results_view`]).
struct ResultsView {
    title: String,
    lines: Vec<Line<'static>>,
}

impl App {
    pub fn from_context(ctx: &Context, log_buffer: Option<LogBufferHandle>) -> Self {
        // Resolve TUI state file path; on failure fall back to a path in the
        // OS temp dir so save/load remain functional even with unusual configs.
        let state_file_path = persist::state_file_path(&ctx.config, ctx.config_path.as_deref())
            .unwrap_or_else(|e| {
                tracing::warn!("Failed to resolve TUI state path; using temp dir: {e}");
                std::env::temp_dir().join("sshi_tui_state.toml")
            });
        Self::from_context_with_state_path(ctx, log_buffer, state_file_path)
    }
    /// Construct an `App` with an explicit TUI state file path.
    ///
    /// Tests must pass an explicit path (e.g. in a temp directory) to avoid
    /// resolving the real user state directory and triggering legacy migrations.
    pub fn from_context_with_state_path(
        ctx: &Context,
        log_buffer: Option<LogBufferHandle>,
        state_file_path: PathBuf,
    ) -> Self {
        let columns = DisplayColumns::from_context(ctx);
        let host_names: Vec<&str> = ctx.config.host.iter().map(|h| h.name.as_str()).collect();
        let snapshots = if host_names.is_empty() {
            Vec::new()
        } else {
            fetch_latest_snapshots(ctx, &host_names).unwrap_or_default()
        };
        let mut viewport = Viewport::new();
        viewport.set_dims(snapshots.len(), 0);

        // Load persisted state and validate against current config (§16.2).
        let mut persisted = persist::load(&state_file_path);
        persist::validate_filter(&mut persisted.target_filter, &ctx.config);

        let active_tab = persisted.tui_state.active_tab.to_tab_id();
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let config_tab = ConfigTabState::new(&ctx.config, ctx.config_path.as_deref());
        // Older state files stored the effective value; their 30 was the
        // built-in default, not a choice (B109).
        let filter = &mut persisted.target_filter;
        if filter.timeout_override == 0 && filter.timeout != 30 {
            filter.timeout_override = filter.timeout;
        }
        let timeout = if filter.timeout_override > 0 {
            filter.timeout_override
        } else {
            ctx.config.settings.default_timeout
        };
        // Normalize the persisted field to the resolved value so the Timeout
        // row displays the real default (not "0s") and last_timeout_secs stays
        // in sync when execute reads target_filter.timeout.
        persisted.target_filter.timeout = timeout;

        Self {
            run_confirm: None,
            hits: HitMap::default(),
            pending_clipboard: None,
            notice: None,
            active_tab,
            theme: Theme::from_env(),
            error: None,
            help_open: false,
            should_quit: false,
            info_open: false,
            checkout_viewport: viewport,
            checkout_snapshots: snapshots.clone(),
            checkout_all_snapshots: snapshots,
            checkout_columns: columns,
            config: ctx.config.clone(),
            config_path: ctx.config_path.clone(),
            config_tab,
            needs_editor_open: false,
            state_file_path,
            target_filter: persisted.target_filter,
            operate: OperateState::new(&persisted.operate),
            view: ViewState::new(&persisted.operate),
            popup: PopupState::new(),
            running_op: None,
            event_tx,
            event_rx: Some(event_rx),
            completed_report: None,
            completed_view: None,
            state_save_due: None,
            target_count_memo: std::cell::RefCell::new(None),
            db_stale: false,
            last_timeout_secs: timeout,
            log_overlay_open: false,
            log_overlay_vp: Viewport::new(),
            log_buffer,
            auth_bridge_tx: None,
            help_vp: Viewport::new(),
            info_vp: Viewport::new(),
            info_section: InfoSection::default(),
            help_section: HelpSection::default(),
        }
    }

    /// Ordered list of focusable Operate fields for the current op/mode.
    fn operate_field_list(&self) -> Vec<OpField> {
        operate_tab::operate_fields(self.operate.operation, self.target_filter.mode)
    }

    /// Move Operate focus by `delta` steps through the field list; stops at
    /// both ends.
    fn operate_move_focus(&mut self, delta: i32) {
        let list = self.operate_field_list();
        let pos = list
            .iter()
            .position(|f| *f == self.operate.focus)
            .unwrap_or(0) as i32;
        let next = pos + delta;
        if next >= 0 && (next as usize) < list.len() {
            self.operate.focus = list[next as usize];
        }
    }

    /// Cycle the Operate operation radio (run/exec/sync/cp/check). Shared by ←→
    /// and Tab/BackTab while the operation radio holds focus.
    fn operate_cycle_operation(&mut self, forward: bool) {
        self.operate.operation = cycle_operation(self.operate.operation, forward);
        self.save_state();
    }

    /// Cycle the Operate target mode (All → Groups → Hosts → Shell). Shared by
    /// ←→ and Tab/BackTab while the target row holds focus. Doesn't validate the
    /// mode here — that would force an empty Groups/Hosts selection back to All
    /// before the user can pick members.
    fn operate_cycle_target_mode(&mut self, forward: bool) {
        self.target_filter.mode = cycle_target_mode(self.target_filter.mode, forward);
        // The Members row only exists for non-All modes; if we just switched to
        // All while focused there, keep focus on the Target row.
        if self.target_filter.mode == TargetFilterMode::All {
            self.operate.focus = OpField::TargetMode;
        }
        self.save_state();
        self.apply_checkout_filter();
        self.view.dirty = true;
    }

    /// Run the currently-selected operation. Shared by Enter-on-Execute and the
    /// `e` hotkey. Returns whether the frame should redraw.
    /// Run, but ask first when a mutating operation would hit every host for
    /// real (target All, dry-run off) — K4.
    fn request_execute(&mut self) -> bool {
        let broad = self.target_filter.mode == TargetFilterMode::All
            && !self.operate.dry_run
            && !matches!(self.operate.operation, OperationKind::Check);
        if broad {
            self.run_confirm = Some(self.target_count());
            return true;
        }
        self.trigger_execute()
    }

    fn trigger_execute(&mut self) -> bool {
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

    /// All group names referenced anywhere in the config (hosts, check and
    /// sync entries), plus any currently-selected groups, sorted + de-duped.
    /// Mirrors `config_tab::collect_known_groups` so the Operate picker offers
    /// the same set the Config tab does.
    fn available_groups(&self) -> Vec<String> {
        crate::tui::components::shared::collect_groups(&self.config, &self.target_filter.groups)
    }

    /// All configured host names.
    fn available_hosts(&self) -> Vec<String> {
        self.config.host.iter().map(|h| h.name.clone()).collect()
    }

    /// Cycle the View op (Checkout → List → Log) and refresh. Shared by ←→ and
    /// Tab/BackTab while the Op selector holds focus.
    fn cycle_view_op(&mut self, forward: bool) {
        self.view.op = if forward {
            match self.view.op {
                ViewOperationKind::Checkout => ViewOperationKind::List,
                ViewOperationKind::List => ViewOperationKind::Log,
                ViewOperationKind::Log => ViewOperationKind::Checkout,
            }
        } else {
            match self.view.op {
                ViewOperationKind::Checkout => ViewOperationKind::Log,
                ViewOperationKind::List => ViewOperationKind::Checkout,
                ViewOperationKind::Log => ViewOperationKind::List,
            }
        };
        self.view.focus = ViewFocus::OpSelector;
        self.view.dirty = true;
    }

    /// Cycle the View target mode through All → Groups → Hosts → Shell
    /// (Shell filters hosts by detected shell type), keeping focus sane.
    fn view_cycle_target_mode(&mut self, forward: bool) {
        let order = [
            TargetFilterMode::All,
            TargetFilterMode::Groups,
            TargetFilterMode::Hosts,
            TargetFilterMode::Shell,
        ];
        let pos = order
            .iter()
            .position(|m| *m == self.target_filter.mode)
            .unwrap_or(0);
        let next = if forward {
            (pos + 1) % order.len()
        } else {
            (pos + order.len() - 1) % order.len()
        };
        self.target_filter.mode = order[next];
        if self.target_filter.mode == TargetFilterMode::All
            && self.view.focus == ViewFocus::TargetMembers
        {
            self.view.focus = ViewFocus::TargetMode;
        }
        self.save_state();
        self.apply_checkout_filter();
        self.view.dirty = true;
    }

    /// Accent colour of the currently-active tab (drives borders, focus, and
    /// any popup the tab opens, for a consistent per-tab visual identity).
    fn tab_accent(&self) -> ratatui::style::Color {
        match self.active_tab {
            TabId::Config => self.theme.accent_config,
            TabId::Operate => self.theme.accent_operate,
            TabId::View => self.theme.accent_checkout,
        }
    }

    /// Open the member picker appropriate to the current target mode.
    fn open_member_picker(&mut self) {
        let accent = self.tab_accent();
        let picker = match self.target_filter.mode {
            TargetFilterMode::Groups => MemberPicker::new(
                PickerTarget::Groups,
                self.available_groups(),
                &self.target_filter.groups,
                accent,
            ),
            TargetFilterMode::Hosts => MemberPicker::new(
                PickerTarget::Hosts,
                self.available_hosts(),
                &self.target_filter.hosts,
                accent,
            ),
            TargetFilterMode::Shell => {
                let current = match self.target_filter.shell {
                    super::state::persist::ShellMode::Sh => "sh",
                    super::state::persist::ShellMode::PowerShell => "powershell",
                    super::state::persist::ShellMode::Cmd => "cmd",
                };
                MemberPicker::new(
                    PickerTarget::Shell,
                    vec!["sh".into(), "powershell".into(), "cmd".into()],
                    &[current.to_string()],
                    accent,
                )
            }
            // All mode has no TargetMembers field; nothing to open.
            TargetFilterMode::All => return,
        };
        self.popup.member_picker = Some(picker);
    }

    /// Names of all `[[check]]` / `[[sync]]` entries, in config order.
    fn config_entry_names(&self, target: PickerTarget) -> Vec<String> {
        match target {
            PickerTarget::CheckNames => self
                .config
                .check
                .iter()
                .filter_map(|c| c.name.clone())
                .filter(|n| !n.is_empty())
                .collect(),
            PickerTarget::SyncNames => self
                .config
                .sync
                .iter()
                .filter_map(|s| s.name.clone())
                .filter(|n| !n.is_empty())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Per-entry detail hints shown after each name in the picker (metrics for
    /// check entries; paths + source for sync entries).
    fn config_entry_descriptions(&self, target: PickerTarget) -> Vec<String> {
        match target {
            PickerTarget::CheckNames => self
                .config
                .check
                .iter()
                .filter(|c| c.name.as_deref().is_some_and(|n| !n.is_empty()))
                .map(|c| {
                    if c.enabled.is_empty() {
                        "(no metrics)".to_string()
                    } else {
                        format!("— {}", c.enabled.join(","))
                    }
                })
                .collect(),
            PickerTarget::SyncNames => self
                .config
                .sync
                .iter()
                .filter(|s| s.name.as_deref().is_some_and(|n| !n.is_empty()))
                .map(|s| {
                    let paths = s
                        .paths
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    let src = s
                        .source
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .map(|v| format!("  src:{v}"))
                        .unwrap_or_default();
                    format!("— {paths}{src}")
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Open the multi-select name picker for the check/sync entry field,
    /// pre-checking whatever the field's comma value already holds.
    fn open_name_picker(&mut self, target: PickerTarget) {
        let current = match target {
            PickerTarget::CheckNames => comma_names(&self.operate.check_name.value),
            PickerTarget::SyncNames => comma_names(&self.operate.sync_name.value),
            _ => return,
        };
        let accent = self.tab_accent();
        self.popup.member_picker = Some(
            MemberPicker::new(target, self.config_entry_names(target), &current, accent)
                .with_descriptions(self.config_entry_descriptions(target)),
        );
    }

    /// Cycle the sync source override in place: none → host1 → … → none.
    /// Mirrors the Space-to-cycle behaviour of the Target Shell value.
    fn cycle_sync_source(&mut self) {
        let hosts = self.available_hosts();
        let cur = self.operate.sync_source_input.value.trim().to_string();
        // Slot 0 = "(none)"; slots 1.. map to hosts.
        let pos = if cur.is_empty() {
            0
        } else {
            hosts.iter().position(|h| h == &cur).map_or(0, |i| i + 1)
        };
        let next = (pos + 1) % (hosts.len() + 1);
        self.operate.sync_source_input.value = if next == 0 {
            String::new()
        } else {
            hosts[next - 1].clone()
        };
    }

    /// Open the single-select source-host picker for sync. A leading "(none)"
    /// option clears the override; the current value is pre-selected.
    fn open_source_picker(&mut self) {
        let mut options = vec!["(none)".to_string()];
        options.extend(self.available_hosts());
        let cur = self.operate.sync_source_input.value.trim();
        let current = if cur.is_empty() {
            vec!["(none)".to_string()]
        } else {
            vec![cur.to_string()]
        };
        let accent = self.tab_accent();
        self.popup.member_picker = Some(MemberPicker::new(
            PickerTarget::SyncSource,
            options,
            &current,
            accent,
        ));
    }

    /// Jump from a name picker to the Config add-entry form. The picker is
    /// reopened on the Operate tab once the form closes (commit or cancel),
    /// via the `reopen_name_picker` flag drained after Config key handling.
    fn open_add_entry_from_picker(&mut self, target: PickerTarget) {
        use super::tabs::config_tab::EntryFormKind;
        let kind = match target {
            PickerTarget::CheckNames => EntryFormKind::Check,
            PickerTarget::SyncNames => EntryFormKind::Sync,
            _ => return,
        };
        self.popup.reopen_name_picker = Some(target);
        self.active_tab = TabId::Config;
        self.config_tab.start_add_entry(kind);
    }

    /// Open the Config edit form for a specific host/check/sync entry from the
    /// View tab's List result. Stores the cursor position so it can be restored
    /// when the form closes.
    fn open_edit_from_view_list(&mut self) {
        use super::tabs::config_tab::EntryFormKind;
        use super::tabs::view_tab::ListEditTarget;

        let list_data = match self.view.list.as_ref() {
            Some(d) => d,
            None => return,
        };
        let selected = self.checkout_viewport.selected;
        let target = match super::tabs::view_tab::list_entry_at_line(list_data, selected) {
            Some(t) => t,
            None => return,
        };

        let (kind, index) = match target {
            // The list holds only the hosts the filter matches, so find this
            // one in the full config by name (B108).
            ListEditTarget::Host(i) => {
                let name = &list_data.hosts[i].name;
                match self.config.host.iter().position(|h| h.name == *name) {
                    Some(i) => (EntryFormKind::Host, i),
                    None => return,
                }
            }
            ListEditTarget::Check(i) => (EntryFormKind::Check, i),
            ListEditTarget::Sync(i) => (EntryFormKind::Sync, i),
        };

        // Navigate the config sidebar to the right entry so start_edit_entry
        // picks it up.
        self.config_tab.navigate_to_entry(kind, index, &self.config);

        self.popup.reopen_view_edit = Some(selected);
        self.active_tab = TabId::Config;
        self.config_tab.start_edit_entry(&self.config);
    }

    /// Number of hosts the current target filter matches, re-resolved only
    /// when the config or the filter changed since the last frame (B50).
    fn target_count(&self) -> usize {
        if let Some((config, filter, count)) = &*self.target_count_memo.borrow() {
            if Arc::ptr_eq(config, &self.config) && *filter == self.target_filter {
                return *count;
            }
        }
        let count = resolve_target_names(
            &build_target_mode(&self.target_filter, &self.config),
            &self.config,
            &self.target_filter.skip,
        )
        .map(|t| t.len())
        .unwrap_or(0);
        *self.target_count_memo.borrow_mut() =
            Some((Arc::clone(&self.config), self.target_filter.clone(), count));
        count
    }

    /// Schedule a state save: the file is written once input has been idle
    /// for [`STATE_SAVE_DEBOUNCE`] (and on quit), not on every keypress (B50).
    fn save_state(&mut self) {
        self.state_save_due = Some(tokio::time::Instant::now() + STATE_SAVE_DEBOUNCE);
    }

    /// Write the TUI state file now.
    fn write_state(&self) {
        let state = TuiPersistedState {
            tui_state: super::state::persist::TuiSection {
                active_tab: ActiveTab::from_tab_id(self.active_tab),
            },
            target_filter: self.target_filter.clone(),
            operate: super::state::persist::OperateState {
                operation: self.operate.operation,
                run_sudo: self.operate.run_sudo,
                exec_sudo: self.operate.exec_sudo,
                exec_keep: self.operate.exec_keep,
                dry_run: self.operate.dry_run,
                sync_dry_run: self.operate.sync_dry_run,
                view_operation: self.view.op,
                checkout_combined: self.view.checkout_combined,
                log_last: self.view.log_last,
                log_errors: self.view.log_errors,
                run_command: self.operate.run_command.value.clone(),
                exec_script: self.operate.exec_script.value.clone(),
                cp_local: self.operate.cp_local.value.clone(),
                cp_remote: self.operate.cp_remote.value.clone(),
                ..Default::default()
            },
        };
        if let Err(e) = persist::save(&self.state_file_path, &state) {
            tracing::warn!(
                "Failed to save TUI state to {}: {e}",
                self.state_file_path.display()
            );
        }
    }

    /// Run the main event loop. Returns when the user quits cleanly.
    pub async fn run(&mut self) -> Result<()> {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        terminal.clear()?;

        // Set up an async signal listener that flips should_quit.
        // This lives for the duration of the loop.
        let (sig_tx, mut sig_rx) = tokio::sync::mpsc::channel::<()>(4);
        spawn_signal_listener(sig_tx);

        // Move the event_rx out of self for the loop's lifetime. Rebuild before any
        // future call would need it (we never re-enter this method).
        let mut event_rx = self
            .event_rx
            .take()
            .expect("event_rx is Some after construction");

        // Bridge: convert SshAuthRequest events to TuiEvent::SshAuthRequired.
        let (auth_tx, mut auth_rx) = tokio::sync::mpsc::unbounded_channel::<SshAuthRequest>();
        self.auth_bridge_tx = Some(auth_tx);
        let event_tx_for_bridge = self.event_tx.clone();
        tokio::spawn(async move {
            while let Some(req) = auth_rx.recv().await {
                let _ = event_tx_for_bridge.send(TuiEvent::SshAuthRequired(req));
            }
        });

        let mut dirty = true;
        let mut event_stream = EventStream::new();
        let mut sig_rx_fut = Box::pin(sig_rx.recv());
        let mut event_rx_fut = Box::pin(event_rx.recv());
        loop {
            if self.should_quit {
                self.write_state();
                self.flush_dirty_config_to_disk();
                break;
            }

            if self.popup.prune_stale_auth() {
                dirty = true;
            }
            // Data loads (SQLite) happen here, never inside `render` (B50).
            if self.active_tab == TabId::View && self.view.dirty {
                self.refresh_view();
                dirty = true;
            }
            if dirty {
                terminal.draw(|f| self.render(f.area(), f))?;
                dirty = false;
            }

            // Build the banner-expiry future: if the reload banner is active,
            // sleep until it expires; otherwise park forever on pending().
            let banner_deadline = self.config_tab.reload_banner_until;
            let banner_fut: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> =
                match banner_deadline {
                    Some(until) => Box::pin(async move {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await;
                    }),
                    None => Box::pin(std::future::pending()),
                };

            // Debounced state save (see `save_state`).
            let state_save_fut: std::pin::Pin<Box<dyn Future<Output = ()> + Send>> =
                match self.state_save_due {
                    Some(due) => Box::pin(tokio::time::sleep_until(due)),
                    None => Box::pin(std::future::pending()),
                };

            // Block until the first of: terminal input, signal, bridge event,
            // banner expiry or a due state save fires. Re-arms each future
            // after firing.
            tokio::select! {
                biased;
                ev = event_stream.next() => {
                    match ev {
                        Some(Ok(ev)) => {
                            if self.handle_event(ev)? {
                                dirty = true;
                            }
                        }
                        Some(Err(e)) => {
                            return Err(anyhow::Error::from(e).context("terminal event read"));
                        }
                        None => {
                            // EventStream closed: treat as quit so the loop
                            // exits instead of busy-spinning on a dead stream.
                            self.should_quit = true;
                            dirty = true;
                        }
                    }
                }
                Some(()) = &mut sig_rx_fut => {
                    self.should_quit = true;
                    dirty = true;
                    drop(sig_rx_fut);
                    sig_rx_fut = Box::pin(sig_rx.recv());
                }
                Some(ev) = &mut event_rx_fut => {
                    if self.handle_tui_event(ev) {
                        dirty = true;
                    }
                    drop(event_rx_fut);
                    event_rx_fut = Box::pin(event_rx.recv());
                }
                _ = banner_fut => {
                    self.config_tab.reload_banner_until = None;
                    dirty = true;
                }
                _ = state_save_fut => {
                    self.state_save_due = None;
                    self.write_state();
                }
            }

            if self.config_tab.pending_open_editor {
                self.config_tab.pending_open_editor = false;
                self.needs_editor_open = true;
                dirty = true;
            }

            if let Some(text) = self.pending_clipboard.take() {
                use std::io::Write;
                let mut out = std::io::stdout();
                let _ = out.write_all(osc52(&text).as_bytes());
                let _ = out.flush();
            }

            // Open external editor if requested (§7.4 4-stage flow).
            if self.needs_editor_open {
                self.needs_editor_open = false;
                self.do_open_editor(&mut terminal)?;
                dirty = true;
            }
        }

        Ok(())
    }

    /// Handle an inbound TuiEvent from a running operation. Returns true if
    /// state changed and a redraw is needed.
    fn handle_tui_event(&mut self, ev: TuiEvent) -> bool {
        match ev {
            TuiEvent::HostStarted(_host) => {
                // Phase 3: rendering reads from running_op.host_outcomes; the
                // started signal is informational. Future phases may track
                // in-flight hosts explicitly.
                true
            }
            TuiEvent::HostCompleted {
                host,
                status,
                detail,
                duration_ms,
            } => {
                if let Some(op) = self.running_op.as_mut() {
                    op.record_completed(&host, status, &detail, duration_ms);
                }
                true
            }
            TuiEvent::Notice(msg) => {
                self.error = Some(msg);
                true
            }
            TuiEvent::OperationFinished(report) => {
                // Write a `-o/--out` report file if one was requested for this run.
                if let Some(op) = self.running_op.as_ref() {
                    if let Some(out) = op.out.clone() {
                        let command = match &report {
                            CommandReport::Check(_) => "check",
                            CommandReport::Run(_) => "run",
                            CommandReport::Exec(_) => "exec",
                            CommandReport::Sync(_) => "sync",
                            CommandReport::Cp(_) => "cp",
                            CommandReport::Log(_) => "log",
                            CommandReport::List(_) => "list",
                        };
                        let op_report =
                            crate::output::report::to_operation_report(&report, &op.mode);
                        self.spawn_report_write(op_report, out, command);
                    }
                }
                self.running_op = None;
                self.db_stale = true;
                // View tab data is now stale — force a refresh on next render.
                self.view.dirty = true;
                self.completed_view = Some(self.results_view(&report));
                self.completed_report = Some(report);
                self.popup.completed_report_scroll = 0;
                true
            }
            TuiEvent::OperationCancelled => {
                self.running_op = None;
                self.db_stale = true;
                self.error = Some("Operation cancelled".to_string());
                true
            }
            TuiEvent::OperationError(msg) => {
                self.running_op = None;
                self.error = Some(format!("Operation failed: {msg}"));
                true
            }
            TuiEvent::SshAuthRequired(req) => {
                self.popup.push_auth(req);
                true
            }
        }
    }

    /// Trimmed `-o/--out` report path, or None when the field is empty.
    fn out_path(&self) -> Option<String> {
        let v = self.operate.out_input.value.trim().to_string();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    }

    fn execute_view_export(&mut self, path: &str) -> Result<()> {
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
    fn spawn_report_write(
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
                Err(e) => format!("Report write failed: {e}"),
            };
            let _ = tx.send(TuiEvent::Notice(msg));
        });
    }

    /// Build a synthetic completed report previewing which hosts a
    /// check/run/exec dry-run would touch, without contacting any host. Sync is
    /// excluded (its core honours `dry_run` itself). Returns true (redraw).
    fn dry_run_preview(&mut self) -> bool {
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
                    self.error = Some(format!("Filter error: {e}"));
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
    fn launch_operation<F, Fut>(&mut self, winds_down: bool, op: F) -> bool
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
                self.error = Some(e.to_string());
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
                    self.error = Some(format!("Filter error: {e}"));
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
                    let _ = event_tx.send(TuiEvent::OperationError(e.to_string()));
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
                Err(e) => TuiEvent::OperationError(e.to_string()),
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
    fn execute_check(&mut self) -> bool {
        let names = comma_names(&self.operate.check_name.value);
        self.launch_operation(false, move |ctx, sink| async move {
            crate::commands::check::check_core(&ctx, &names, Some(&sink))
                .await
                .map(CommandReport::from)
        })
    }

    /// Execute a `run` command against the current target filter.
    fn execute_run(&mut self) -> bool {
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
    fn execute_exec(&mut self) -> bool {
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
    fn execute_cp(&mut self) -> bool {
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
    fn execute_sync(&mut self) -> bool {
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

    fn maybe_reload_checkout(&mut self) {
        if !self.db_stale {
            return;
        }
        match crate::state::db::open(self.config.settings.state_dir.as_deref()) {
            Ok(conn) => {
                let host_names: Vec<&str> =
                    self.config.host.iter().map(|h| h.name.as_str()).collect();
                // Build a temporary minimal Context for fetch_latest_snapshots.
                let tmp_ctx = Context {
                    cancel: Default::default(),
                    config: Arc::clone(&self.config),
                    config_path: self.config_path.clone(),
                    db: crate::state::db::DbHandle::new(conn),
                    timeout: self.last_timeout_secs,
                    mode: TargetMode::All,
                    serial: false,
                    skip: Vec::new(),
                    auth_sender: None,
                };
                match fetch_latest_snapshots(&tmp_ctx, &host_names) {
                    Ok(snaps) => {
                        self.checkout_all_snapshots = snaps;
                        self.apply_checkout_filter();
                        self.db_stale = false;
                    }
                    Err(e) => {
                        self.error = Some(format!("View query failed: {e}"));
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
    fn apply_checkout_filter(&mut self) {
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

    /// Per-line selectable flags for the List result, or None when every row is
    /// selectable (Checkout/Log). Lets the result cursor skip decorative lines.
    fn list_selectable(&self) -> Option<Vec<bool>> {
        if self.view.op == ViewOperationKind::List {
            self.view
                .list
                .as_ref()
                .map(super::tabs::view_tab::list_selectable_lines)
        } else {
            None
        }
    }

    /// Move the result-row cursor one step (`down`/up), skipping decorative
    /// List rows. Stops at the first/last selectable row (no wrap). The next
    /// render's `set_dims` scrolls to keep `selected` visible.
    fn result_move(&mut self, down: bool) {
        match self.list_selectable() {
            Some(sel) if sel.iter().any(|&b| b) => {
                let n = sel.len();
                let cur = self.checkout_viewport.selected.min(n - 1);
                let next = if down {
                    (cur + 1..n).find(|&i| sel[i])
                } else {
                    (0..cur).rev().find(|&i| sel[i])
                };
                if let Some(i) = next {
                    self.checkout_viewport.selected = i;
                }
            }
            _ => {
                if down {
                    self.checkout_viewport.move_down();
                } else {
                    self.checkout_viewport.move_up();
                }
            }
        }
    }

    /// Ensure the result cursor sits on a selectable List row (searching `down`
    /// first), used when focus first enters the Result zone. No-op otherwise.
    fn snap_result_selection(&mut self, down: bool) {
        let Some(sel) = self.list_selectable() else {
            return;
        };
        if !sel.iter().any(|&b| b) {
            return;
        }
        let n = sel.len();
        let cur = self.checkout_viewport.selected.min(n - 1);
        if sel[cur] {
            return;
        }
        let fwd = (cur..n).find(|&i| sel[i]);
        let bwd = || (0..cur).rev().find(|&i| sel[i]);
        let next = if down {
            fwd.or_else(bwd)
        } else {
            bwd().or(fwd)
        };
        if let Some(i) = next {
            self.checkout_viewport.selected = i;
        }
    }

    /// True when no selectable row lies above the current List cursor (or, for
    /// Checkout/Log, when the cursor is at row 0).
    fn result_at_top(&self) -> bool {
        match self.list_selectable() {
            Some(sel) => {
                let cur = self
                    .checkout_viewport
                    .selected
                    .min(sel.len().saturating_sub(1));
                !(0..cur).any(|i| sel[i])
            }
            None => self.checkout_viewport.selected == 0,
        }
    }

    fn view_focus_up(&mut self) {
        if self.view.focus == ViewFocus::Result {
            if self.result_at_top() {
                // At top of result — move focus to previous stop.
                let stops = ViewFocus::stops(self.view.op, self.target_filter.mode);
                let idx = stops
                    .iter()
                    .position(|s| *s == self.view.focus)
                    .unwrap_or(0);
                if idx > 0 {
                    self.view.focus = stops[idx - 1];
                }
            } else {
                self.result_move(false);
            }
        } else {
            let stops = ViewFocus::stops(self.view.op, self.target_filter.mode);
            let idx = stops
                .iter()
                .position(|s| *s == self.view.focus)
                .unwrap_or(0);
            if idx > 0 {
                self.view.focus = stops[idx - 1];
            }
        }
    }

    fn view_focus_down(&mut self) {
        if self.view.focus == ViewFocus::Result {
            self.result_move(true);
        } else {
            let stops = ViewFocus::stops(self.view.op, self.target_filter.mode);
            let idx = stops
                .iter()
                .position(|s| *s == self.view.focus)
                .unwrap_or(0);
            if idx + 1 < stops.len() {
                self.view.focus = stops[idx + 1];
                // Entering the Result zone: land the cursor on a real data row.
                if self.view.focus == ViewFocus::Result {
                    self.snap_result_selection(true);
                }
            }
        }
    }

    /// Refresh the View tab result data for the active `view_op`.
    fn refresh_view(&mut self) {
        // Clear the dirty flag only on a successful read; a failed db::open
        // leaves it set so the next render retries instead of showing stale/empty.
        match self.view.op {
            super::state::persist::ViewOperationKind::Checkout => {
                self.maybe_reload_checkout();
                self.apply_checkout_filter();
                // If combined mode is on, re-derive snapshots using per-metric
                // best-available lookback instead of the single latest snapshot.
                if self.view.checkout_combined {
                    if let Ok(conn) =
                        crate::state::db::open(self.config.settings.state_dir.as_deref())
                    {
                        let ctx = Context {
                            cancel: Default::default(),
                            config: Arc::clone(&self.config),
                            config_path: self.config_path.clone(),
                            db: crate::state::db::DbHandle::new(conn),
                            timeout: self.last_timeout_secs,
                            mode: TargetMode::All,
                            serial: false,
                            skip: Vec::new(),
                            auth_sender: None,
                        };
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
            super::state::persist::ViewOperationKind::List => {
                if let Ok(conn) = crate::state::db::open(self.config.settings.state_dir.as_deref())
                {
                    // List honors the target filter (the `f` popup applies to it).
                    let ctx = Context {
                        cancel: Default::default(),
                        config: Arc::clone(&self.config),
                        config_path: self.config_path.clone(),
                        db: crate::state::db::DbHandle::new(conn),
                        timeout: self.last_timeout_secs,
                        mode: build_target_mode(&self.target_filter, &self.config),
                        serial: false,
                        skip: self.target_filter.skip.clone(),
                        auth_sender: None,
                    };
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
            super::state::persist::ViewOperationKind::Log => {
                if let Ok(conn) = crate::state::db::open(self.config.settings.state_dir.as_deref())
                {
                    let ctx = Context {
                        cancel: Default::default(),
                        config: Arc::clone(&self.config),
                        config_path: self.config_path.clone(),
                        db: crate::state::db::DbHandle::new(conn),
                        timeout: self.last_timeout_secs,
                        mode: TargetMode::All,
                        serial: false,
                        skip: Vec::new(),
                        auth_sender: None,
                    };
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
                            self.error = Some(format!("View query failed: {e}"));
                        }
                    }
                    self.view.dirty = false;
                }
            }
        }
    }

    /// Returns true if the event mutated state (frame should redraw).
    fn handle_event(&mut self, ev: Event) -> Result<bool> {
        match ev {
            Event::Resize(_, _) => Ok(true),
            Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key(key),
            Event::Mouse(m) => self.handle_mouse(m),
            Event::Paste(text) => self.handle_paste(&text),
            _ => Ok(false),
        }
    }

    /// B109: pasted text only ever reaches a text input, and never as Enter.
    fn handle_paste(&mut self, text: &str) -> Result<bool> {
        let overlays = self.overlays();
        let typing = self.popup.auth.is_some()
            || self.popup.export.is_some()
            || (overlays == [Overlay::Config] && self.config_tab.text_input_active())
            || (overlays.is_empty() && self.text_input_active());
        if !typing {
            return Ok(false);
        }
        let line = text.trim_end_matches(['\r', '\n']);
        if line.contains(['\r', '\n']) {
            self.notice = Some("Multi-line paste ignored".to_string());
            return Ok(true);
        }
        for c in line.chars() {
            let c = if c == '\t' { ' ' } else { c };
            if !c.is_control() {
                self.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))?;
            }
        }
        Ok(true)
    }

    /// B83: route a mouse event through the last frame's hit map. Clicks and
    /// wheel steps become the same state changes / key presses the keyboard
    /// makes, so both paths share every guard (dirty config, run confirm…).
    fn handle_mouse(&mut self, m: MouseEvent) -> Result<bool> {
        let k = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let hit = self.hits.at(m.column, m.row);
        let overlay = !self.overlays().is_empty();
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let code = if m.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                if overlay {
                    // Wheel scrolls / moves the cursor of the top overlay.
                    return self.handle_key(k(code));
                }
                if self.text_input_active() {
                    return Ok(false);
                }
                match hit {
                    Some(Hit::Row(list, _) | Hit::Area(list)) => {
                        self.focus_list(list);
                        if list == List::ViewResult {
                            self.result_move(code == KeyCode::Down);
                            Ok(true)
                        } else {
                            self.handle_key(k(code))
                        }
                    }
                    Some(_) => self.handle_key(k(code)),
                    None => Ok(false),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(hit) = hit else {
                    return Ok(false);
                };
                // A click elsewhere commits the field being edited first.
                if !overlay && self.text_input_active() {
                    self.handle_key(k(KeyCode::Enter))?;
                }
                // Config text inputs count as an overlay (B89).
                if self.overlays() == [Overlay::Config] && self.config_tab.text_input_active() {
                    let adding_group = self.config_tab.group_input_active();
                    self.handle_key(k(KeyCode::Enter))?;
                    // Drop the click if the value was rejected, or if a new group
                    // re-sorted the rows it was aimed at.
                    if adding_group || self.config_tab.text_input_active() {
                        return Ok(true);
                    }
                }
                self.click(hit)
            }
            _ => Ok(false),
        }
    }

    /// Give keyboard focus to the zone holding `list` (no row change).
    fn focus_list(&mut self, list: List) {
        match list {
            List::ViewResult if self.view.focus != ViewFocus::Result => {
                self.view.focus = ViewFocus::Result;
                self.snap_result_selection(true);
            }
            List::ConfigSidebar => self.config_tab.zone = ConfigZone::Sidebar,
            List::ConfigFields => self.config_tab.zone = ConfigZone::FieldTable,
            _ => {}
        }
    }

    fn click(&mut self, hit: Hit) -> Result<bool> {
        let k = |code| KeyEvent::new(code, KeyModifiers::NONE);
        match hit {
            Hit::Inert | Hit::Area(_) => Ok(false),
            Hit::Key(code) => self.handle_key(k(code)),
            Hit::Tab(tab) => {
                let n = TabId::ALL.iter().position(|t| *t == tab).unwrap_or(0);
                self.handle_key(k(KeyCode::Char((b'1' + n as u8) as char)))
            }
            Hit::Op(f) => {
                self.operate.focus = f;
                let key = match f {
                    OpField::OpRadio | OpField::TargetMode | OpField::Timeout => return Ok(true),
                    OpField::Serial | OpField::DryRun | OpField::Sudo | OpField::Keep => {
                        KeyCode::Char(' ')
                    }
                    _ => KeyCode::Enter,
                };
                self.handle_key(k(key))
            }
            Hit::OpCycle(f, steps) => {
                self.operate.focus = f;
                for _ in 0..steps {
                    self.handle_key(k(KeyCode::Right))?;
                }
                Ok(true)
            }
            Hit::View(f) => {
                self.view.focus = f;
                let key = match f {
                    ViewFocus::TargetMembers | ViewFocus::Skip => KeyCode::Enter,
                    ViewFocus::Specific(0 | 3 | 4) => KeyCode::Enter,
                    ViewFocus::Specific(_) | ViewFocus::CombinedToggle => KeyCode::Char(' '),
                    _ => return Ok(true),
                };
                self.handle_key(k(key))
            }
            Hit::ViewCycle(f, steps) => {
                self.view.focus = f;
                for _ in 0..steps {
                    self.handle_key(k(KeyCode::Right))?;
                }
                Ok(true)
            }
            Hit::Row(List::ViewResult, i) => {
                let again =
                    self.view.focus == ViewFocus::Result && self.checkout_viewport.selected == i;
                if self
                    .list_selectable()
                    .is_some_and(|sel| !sel.get(i).copied().unwrap_or(false))
                {
                    return Ok(false);
                }
                self.view.focus = ViewFocus::Result;
                self.checkout_viewport.selected = i;
                if again {
                    return self.handle_key(k(KeyCode::Enter));
                }
                Ok(true)
            }
            Hit::Row(List::MemberPicker, i) => {
                if let Some(p) = &mut self.popup.member_picker {
                    p.viewport.selected = i;
                }
                self.handle_key(k(KeyCode::Char(' ')))
            }
            Hit::Row(list, i) => match self.config_tab.click(list, i, &self.config) {
                Some(code) => self.handle_key(k(code)),
                None => Ok(true),
            },
        }
    }

    /// Open the Help popup with scroll/section state reset.
    fn open_help_popup(&mut self) {
        self.help_open = true;
        self.help_vp = Viewport::new();
        self.help_section = HelpSection::default();
    }

    /// Toggle or cycle the Info popup. If the popup is closed, open it on the TabInfo
    /// section; if open, advance to the next section (`TabInfo` → `About`
    /// → `Help` → `TabInfo`).
    fn cycle_info_popup(&mut self) {
        if self.info_open {
            self.info_section = self.info_section.next();
        } else {
            self.info_open = true;
            self.info_section = InfoSection::TabInfo;
        }
        self.info_vp = Viewport::new();
    }

    /// Toggle the Log overlay open/closed. On open, the viewport is reset and seeded with
    /// the current log-buffer length so scroll dims are correct.
    fn toggle_log_overlay(&mut self) {
        self.log_overlay_open = !self.log_overlay_open;
        if self.log_overlay_open {
            self.log_overlay_vp = Viewport::new();
            let len = self
                .log_buffer
                .as_ref()
                .map_or(0, |b: &LogBufferHandle| b.len());
            self.log_overlay_vp.set_dims(len, 0);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        // Ctrl+C always quits.
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return Ok(true);
        }

        self.notice = None;
        if let Some(handled) = self.handle_popup_key(key)? {
            return Ok(handled);
        }
        if let Some(handled) = self.handle_global_key(key)? {
            return Ok(handled);
        }
        match self.active_tab {
            TabId::Config => self.handle_config_key(key),
            TabId::Operate => self.handle_operate_key(key),
            TabId::View => self.handle_view_key(key),
        }
    }

    /// Modal layers in priority order (auth, export, active text inputs,
    /// member picker, help, info, log overlay, results, running operation,
    /// config popups). `None`: no modal layer is open, keep routing.
    fn handle_popup_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        // Auth popup takes highest priority after Ctrl+C.
        if let Some(popup) = self.popup.auth.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    popup.submit();
                    self.popup.next_auth();
                }
                KeyCode::Esc => {
                    popup.cancel();
                    self.popup.next_auth();
                }
                _ => {
                    popup.input.handle_key(key);
                }
            }
            return Ok(Some(true));
        }

        // Export popup routing.
        if let Some(popup) = self.popup.export.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    popup.input.confirm();
                    let path = popup.input.value.clone();
                    self.popup.export = None;
                    if let Err(e) = self.execute_view_export(&path) {
                        self.error = Some(format!("Export failed: {}", e));
                    }
                }
                KeyCode::Esc => {
                    popup.input.cancel();
                    self.popup.export = None;
                }
                _ => {
                    popup.input.handle_key(key);
                }
            }
            return Ok(Some(true));
        }

        // §14.3: while an input field is active, suspend ALL other routing.
        if let Some(handled) = self.handle_operate_input_key(key)? {
            return Ok(Some(handled));
        }

        // §14.3: while a View text input is active, suspend ALL other routing.
        if let Some(handled) = self.handle_view_input_key(key)? {
            return Ok(Some(handled));
        }

        // Member picker (Operate target groups/hosts/skip/shell) is a focus
        // root: while open it consumes all keys until applied or cancelled.
        if let Some(handled) = self.handle_member_picker_key(key)? {
            return Ok(Some(handled));
        }

        // Help popup intercepts: Esc/? close it; Tab toggles Help/About;
        // arrow/pgup/pgdn scroll.
        if let Some(handled) = self.handle_help_key(key)? {
            return Ok(Some(handled));
        }

        // Info popup intercepts: Esc/i close it; Tab/i cycle sections; arrows scroll.
        if let Some(handled) = self.handle_info_key(key)? {
            return Ok(Some(handled));
        }

        // Log overlay intercepts: Esc/L close it, scroll inside.
        if self.log_overlay_open {
            return self.handle_log_overlay_key(key).map(Some);
        }

        // Completed report popup: Esc / Enter dismisses; ↑↓/PgUp/PgDn scroll.
        if let Some(handled) = self.handle_results_key(key)? {
            return Ok(Some(handled));
        }

        // Broad-run confirm: only `y` runs; everything else is swallowed.
        if self.run_confirm.is_some() {
            match key.code {
                KeyCode::Char('y') => {
                    self.run_confirm = None;
                    return Ok(Some(self.trigger_execute()));
                }
                KeyCode::Char('n') | KeyCode::Esc => self.run_confirm = None,
                _ => {}
            }
            return Ok(Some(true));
        }

        // Running operation: Esc cancels (cooperatively).
        if let Some(handled) = self.handle_running_op_key(key)? {
            return Ok(Some(handled));
        }

        // §popup-guard: while any config popup is open, suspend all global shortcuts.
        if self.active_tab == TabId::Config && self.config_tab.is_any_popup_open() {
            let handled = self
                .config_tab
                .handle_key(key, Arc::make_mut(&mut self.config));
            self.after_config_key();
            return Ok(Some(handled));
        }
        Ok(None)
    }

    /// Operate text inputs: while one is active it gets every key (§14.3).
    fn handle_operate_input_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        if !(self.active_tab == TabId::Operate) {
            return Ok(None);
        }
        let active_field: Option<&mut InputField> = match self.operate.focus {
            OpField::Command if self.operate.run_command.mode == InputMode::Active => {
                Some(&mut self.operate.run_command)
            }
            OpField::Script if self.operate.exec_script.mode == InputMode::Active => {
                Some(&mut self.operate.exec_script)
            }
            OpField::SyncAdhocInput if self.operate.sync_adhoc_input.mode == InputMode::Active => {
                Some(&mut self.operate.sync_adhoc_input)
            }
            OpField::SyncSource if self.operate.sync_source_input.mode == InputMode::Active => {
                Some(&mut self.operate.sync_source_input)
            }
            OpField::CpLocal if self.operate.cp_local.mode == InputMode::Active => {
                Some(&mut self.operate.cp_local)
            }
            OpField::CpRemote if self.operate.cp_remote.mode == InputMode::Active => {
                Some(&mut self.operate.cp_remote)
            }
            OpField::CheckName if self.operate.check_name.mode == InputMode::Active => {
                Some(&mut self.operate.check_name)
            }
            OpField::SyncName if self.operate.sync_name.mode == InputMode::Active => {
                Some(&mut self.operate.sync_name)
            }
            OpField::Out if self.operate.out_input.mode == InputMode::Active => {
                Some(&mut self.operate.out_input)
            }
            _ => None,
        };
        if let Some(field) = active_field {
            let changed = field.handle_key(key);
            // If sync adhoc input just committed (Enter → mode Normal), add path to list.
            if self.operate.operation == OperationKind::Sync
                && self.operate.sync_adhoc_input.mode == InputMode::Normal
                && !self.operate.sync_adhoc_input.value.is_empty()
            {
                let path = std::mem::take(&mut self.operate.sync_adhoc_input.value);
                self.operate.sync_adhoc_files.push(path);
            }
            // Persist text fields when Enter commits them (mode just flipped to Normal).
            if key.code == KeyCode::Enter {
                self.save_state();
            }
            return Ok(Some(changed));
        }
        Ok(None)
    }

    /// View → Log text inputs: while one is active it gets every key (§14.3).
    fn handle_view_input_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        if !(self.active_tab == TabId::View && self.view.op == ViewOperationKind::Log) {
            return Ok(None);
        }
        let active_view_field: Option<&mut InputField> = match self.view.focus {
            ViewFocus::Specific(0) if self.view.log_last_input.mode == InputMode::Active => {
                Some(&mut self.view.log_last_input)
            }
            ViewFocus::Specific(3) if self.view.log_since_input.mode == InputMode::Active => {
                Some(&mut self.view.log_since_input)
            }
            ViewFocus::Specific(4) if self.view.log_host_input.mode == InputMode::Active => {
                Some(&mut self.view.log_host_input)
            }
            _ => None,
        };
        // Route the key to the active field, then end its borrow before
        // touching other `self` fields (commit handling needs `self`).
        let committed = if let Some(field) = active_view_field {
            field.handle_key(key);
            Some(field.mode == InputMode::Normal)
        } else {
            None
        };
        if let Some(committed) = committed {
            // Only Enter commits; Esc cancels (value already restored) and
            // must not trigger a redundant refresh.
            if committed && key.code == KeyCode::Enter {
                if matches!(self.view.focus, ViewFocus::Specific(0)) {
                    let trimmed = self.view.log_last_input.value.trim();
                    if trimmed.is_empty() {
                        // Empty input means "no limit" → 0 (all entries).
                        self.view.log_last = 0;
                        self.view.log_last_input.value = "0".to_string();
                    } else {
                        match trimmed.parse::<usize>() {
                            Ok(v) => self.view.log_last = v,
                            // Non-numeric input — revert to the active value.
                            Err(_) => {
                                self.view.log_last_input.value = self.view.log_last.to_string()
                            }
                        }
                    }
                }
                self.view.dirty = true;
            }
            return Ok(Some(true));
        }
        Ok(None)
    }

    /// Member picker (target groups/hosts/skip/shell): a focus root that consumes every key until applied or cancelled.
    fn handle_member_picker_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        let Some(picker) = self.popup.member_picker.as_mut() else {
            return Ok(None);
        };
        match picker.handle_key(key) {
            PickerResult::Continue => Ok(Some(true)),
            PickerResult::Cancelled => {
                self.popup.member_picker = None;
                Ok(Some(true))
            }
            PickerResult::Add => {
                // Name picker → jump to the Config add-entry form; remember
                // to reopen this picker once the entry is committed.
                let target = self.popup.member_picker.take().unwrap().target;
                self.open_add_entry_from_picker(target);
                Ok(Some(true))
            }
            PickerResult::Applied => {
                let picker = self.popup.member_picker.take().unwrap();
                let chosen = picker.chosen();
                match picker.target {
                    PickerTarget::Groups => self.target_filter.groups = chosen,
                    PickerTarget::Hosts => self.target_filter.hosts = chosen,
                    PickerTarget::Skip => self.target_filter.skip = chosen,
                    PickerTarget::Shell => {
                        if let Some(name) = chosen.first() {
                            self.target_filter.shell = match name.as_str() {
                                "powershell" => super::state::persist::ShellMode::PowerShell,
                                "cmd" => super::state::persist::ShellMode::Cmd,
                                _ => super::state::persist::ShellMode::Sh,
                            };
                        }
                    }
                    // Name pickers write the comma-separated value back into
                    // the field the executor already reads; no target-filter
                    // post-processing applies.
                    PickerTarget::CheckNames => {
                        self.operate.check_name.value = chosen.join(", ");
                        return Ok(Some(true));
                    }
                    PickerTarget::SyncNames => {
                        self.operate.sync_name.value = chosen.join(", ");
                        return Ok(Some(true));
                    }
                    // Single source host; "(none)" or nothing clears it.
                    PickerTarget::SyncSource => {
                        self.operate.sync_source_input.value = match chosen.first() {
                            Some(h) if h != "(none)" => h.clone(),
                            _ => String::new(),
                        };
                        return Ok(Some(true));
                    }
                }
                // Deliberately no validate_filter() here: it would force an
                // emptied Groups/Hosts selection back to All. The picker only
                // offers valid options, so there is nothing to sanitise.
                self.save_state();
                self.apply_checkout_filter();
                self.view.dirty = true;
                Ok(Some(true))
            }
        }
    }

    /// Help popup: Esc/? close, Tab toggles Help/About, arrows/PgUp/PgDn scroll.
    fn handle_help_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        if !(self.help_open) {
            return Ok(None);
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') => {
                self.help_open = false;
                Ok(Some(true))
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.help_section = self.help_section.next();
                self.help_vp = Viewport::new();
                Ok(Some(true))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.help_vp.move_up();
                Ok(Some(true))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.help_vp.move_down();
                Ok(Some(true))
            }
            KeyCode::PageUp => {
                self.help_vp.page_up();
                Ok(Some(true))
            }
            KeyCode::PageDown => {
                self.help_vp.page_down();
                Ok(Some(true))
            }
            KeyCode::Home => {
                self.help_vp.home();
                Ok(Some(true))
            }
            KeyCode::End => {
                self.help_vp.end();
                Ok(Some(true))
            }
            _ => Ok(Some(false)),
        }
    }

    /// Info popup: Esc/i close, Tab/i cycle sections, arrows scroll.
    fn handle_info_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        if !(self.info_open) {
            return Ok(None);
        }
        match key.code {
            KeyCode::Esc => {
                self.info_open = false;
                Ok(Some(true))
            }
            KeyCode::Char('i') => {
                self.info_section = self.info_section.next();
                self.info_vp = Viewport::new();
                Ok(Some(true))
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.info_section = self.info_section.next();
                self.info_vp = Viewport::new();
                Ok(Some(true))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.info_vp.move_up();
                Ok(Some(true))
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.info_vp.move_down();
                Ok(Some(true))
            }
            KeyCode::PageUp => {
                self.info_vp.page_up();
                Ok(Some(true))
            }
            KeyCode::PageDown => {
                self.info_vp.page_down();
                Ok(Some(true))
            }
            KeyCode::Home => {
                self.info_vp.home();
                Ok(Some(true))
            }
            KeyCode::End => {
                self.info_vp.end();
                Ok(Some(true))
            }
            _ => Ok(Some(false)),
        }
    }

    /// Completed-report popup: Esc/Enter dismiss, arrows/PgUp/PgDn scroll.
    fn handle_results_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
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

    /// Running operation: Esc cancels (cooperatively), tab jumps and progress scrolling.
    fn handle_running_op_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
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

    /// Keys that work from every tab (`q`, `?`, `i`, `L`, Esc, `1`–`3`, Tab);
    /// `None` for anything else.
    fn handle_global_key(&mut self, key: KeyEvent) -> Result<Option<bool>> {
        let handled = match key.code {
            // ── Global keys (always first; work from any tab) ──────────────
            KeyCode::Char('q') => {
                self.should_quit = true;
                Ok(true)
            }
            KeyCode::Char('?') => {
                self.open_help_popup();
                Ok(true)
            }
            KeyCode::Char('i') => {
                self.cycle_info_popup();
                Ok(true)
            }
            KeyCode::Char('L') => {
                self.toggle_log_overlay();
                Ok(true)
            }
            // K5: copy the focused value / selected row to the clipboard.
            KeyCode::Char('y') => {
                self.notice = Some(match self.yank_text() {
                    Some(t) if !t.is_empty() => {
                        let shown: String = t.chars().take(40).collect();
                        self.pending_clipboard = Some(t);
                        format!("Copied: {shown}")
                    }
                    _ => "Nothing to copy here".to_string(),
                });
                Ok(true)
            }
            KeyCode::Esc => {
                if self.error.is_some() {
                    self.error = None;
                    return Ok(Some(true));
                }
                // Otherwise move focus out to the tab's first field (no wrap).
                match self.active_tab {
                    TabId::Config => self.config_tab.zone = ConfigZone::Sidebar,
                    TabId::Operate => self.operate.focus = OpField::OpRadio,
                    TabId::View => self.view.focus = ViewFocus::OpSelector,
                }
                Ok(true)
            }
            KeyCode::Char('1') => {
                if self.active_tab == TabId::Config && self.config_tab.config_dirty {
                    self.error = Some(
                        "Config not saved: press R to reload it, or fix the error, before switching tabs.".to_string(),
                    );
                    return Ok(Some(true));
                }
                self.goto_tab(TabId::Config);
                Ok(true)
            }
            KeyCode::Char('2') => {
                if self.active_tab == TabId::Config && self.config_tab.config_dirty {
                    self.error = Some(
                        "Config not saved: press R to reload it, or fix the error, before switching tabs.".to_string(),
                    );
                    return Ok(Some(true));
                }
                self.goto_tab(TabId::Operate);
                Ok(true)
            }
            KeyCode::Char('3') => {
                if self.active_tab == TabId::Config && self.config_tab.config_dirty {
                    self.error = Some(
                        "Config not saved: press R to reload it, or fix the error, before switching tabs.".to_string(),
                    );
                    return Ok(Some(true));
                }
                self.goto_tab(TabId::View);
                Ok(true)
            }
            // Tab / Shift+Tab: next / previous tab.
            KeyCode::Tab | KeyCode::BackTab => {
                if self.active_tab == TabId::Config && self.config_tab.config_dirty {
                    self.error = Some(
                        "Config not saved: press R to reload it, or fix the error, before switching tabs.".to_string(),
                    );
                    return Ok(Some(true));
                }
                self.goto_tab(if key.code == KeyCode::Tab {
                    self.active_tab.next()
                } else {
                    self.active_tab.prev()
                });
                Ok(true)
            }

            _ => return Ok(None),
        };
        handled.map(Some)
    }

    /// Config tab keys (after popups, the tab bar and global keys).
    fn handle_config_key(&mut self, key: KeyEvent) -> Result<bool> {
        match key.code {
            // ── Config tab (§8.6, §12.2, Phase 4+7) ───────────────────────────
            // E opens external editor (§7.4 4-stage flow).
            KeyCode::Char('E') if self.active_tab == TabId::Config => {
                if self.running_op.is_some() {
                    self.error =
                        Some("Cannot edit config while an operation is running.".to_string());
                } else {
                    if self.config_tab.config_dirty {
                        self.save_config();
                    }
                    // Skip editor open if save failed: config_dirty stays true
                    // and self.error is set by save_config(); the user sees
                    // the error and can react. A file changed on disk still
                    // opens, so it can be fixed (B90).
                    if !self.config_tab.config_dirty
                        || read_disk_text(self.config_path.as_deref()) != self.config_tab.disk_text
                    {
                        self.needs_editor_open = true;
                    }
                }
                Ok(true)
            }
            KeyCode::Char('R')
                if self.active_tab == TabId::Config
                    && self.config_tab.entry_form.is_none()
                    && self.config_tab.editing_field.is_none() =>
            {
                if self.running_op.is_some() {
                    self.error =
                        Some("Cannot reload config while an operation is running.".to_string());
                } else if let Ok(path) =
                    crate::config::app::resolve_path(self.config_path.as_deref())
                {
                    self.reload_config_from_disk(&path);
                }
                Ok(true)
            }
            // 'a' adds a new entry (Phase 7 Case B).
            KeyCode::Char('a')
                if self.active_tab == TabId::Config
                    && self.config_tab.entry_form.is_none()
                    && self.config_tab.confirm.is_none() =>
            {
                let kind = self.config_add_kind();
                if let Some(kind) = kind {
                    self.config_tab.start_add_entry(kind);
                }
                Ok(true)
            }
            // 'd' deletes focused entry (Phase 7).
            KeyCode::Char('d')
                if self.active_tab == TabId::Config
                    && self.config_tab.entry_form.is_none()
                    && self.config_tab.confirm.is_none() =>
            {
                self.config_tab.request_delete(&self.config);
                Ok(true)
            }
            // All other Config tab keys routed to ConfigTabState (including 'e'/Enter for inline edit).
            _ if self.active_tab == TabId::Config => {
                let handled = self
                    .config_tab
                    .handle_key(key, Arc::make_mut(&mut self.config));
                self.after_config_key();
                Ok(handled)
            }

            _ => Ok(false),
        }
    }

    /// Operate tab keys (after popups, the tab bar and global keys).
    fn handle_operate_key(&mut self, key: KeyEvent) -> Result<bool> {
        match key.code {
            // ── Operate tab (unified linear field walk) ─────────────────────
            KeyCode::Up | KeyCode::Char('k') if self.active_tab == TabId::Operate => {
                self.operate_move_focus(-1);
                Ok(true)
            }
            KeyCode::Down | KeyCode::Char('j') if self.active_tab == TabId::Operate => {
                self.operate_move_focus(1);
                Ok(true)
            }
            // ←→ change the value of the focused field.
            KeyCode::Left | KeyCode::Right if self.active_tab == TabId::Operate => {
                let right = key.code == KeyCode::Right;
                match self.operate.focus {
                    OpField::OpRadio => self.operate_cycle_operation(right),
                    // The mode row and its value row are linked: ←→ cycles the
                    // target mode from either.
                    OpField::TargetMode | OpField::TargetMembers => {
                        self.operate_cycle_target_mode(right)
                    }
                    OpField::Timeout => {
                        let cur = self.target_filter.timeout;
                        self.target_filter.timeout = if right {
                            cur.saturating_add(5)
                        } else {
                            cur.saturating_sub(5).max(1)
                        };
                        // Keep the value used at execution time in sync with the
                        // edited field (last_timeout_secs feeds execute_*).
                        self.target_filter.timeout_override = self.target_filter.timeout;
                        self.last_timeout_secs = self.target_filter.timeout;
                        self.save_state();
                    }
                    _ => {}
                }
                Ok(true)
            }
            // Enter (or 'e', edit) activates / opens the focused field; only
            // Enter runs from the Execute button.
            KeyCode::Enter | KeyCode::Char('e') if self.active_tab == TabId::Operate => {
                match self.operate.focus {
                    // Enter on the mode row or the value row opens the picker.
                    OpField::TargetMode | OpField::TargetMembers => self.open_member_picker(),
                    OpField::Skip => {
                        let hosts = self.available_hosts();
                        let accent = self.tab_accent();
                        self.popup.member_picker = Some(MemberPicker::new(
                            PickerTarget::Skip,
                            hosts,
                            &self.target_filter.skip,
                            accent,
                        ));
                    }
                    OpField::Command => self.operate.run_command.activate(),
                    OpField::Script => self.operate.exec_script.activate(),
                    OpField::SyncAdhocInput => self.operate.sync_adhoc_input.activate(),
                    OpField::SyncSource => self.open_source_picker(),
                    OpField::CpLocal => self.operate.cp_local.activate(),
                    OpField::CpRemote => self.operate.cp_remote.activate(),
                    OpField::CheckName => self.open_name_picker(PickerTarget::CheckNames),
                    OpField::SyncName => self.open_name_picker(PickerTarget::SyncNames),
                    OpField::Out => self.operate.out_input.activate(),
                    OpField::Execute if key.code == KeyCode::Enter => {
                        return Ok(self.request_execute())
                    }
                    _ => {}
                }
                Ok(true)
            }
            // Space toggles the focused boolean.
            KeyCode::Char(' ') if self.active_tab == TabId::Operate => {
                match self.operate.focus {
                    OpField::Serial => {
                        self.target_filter.serial = !self.target_filter.serial;
                        self.save_state();
                    }
                    OpField::Sudo => {
                        match self.operate.operation {
                            OperationKind::Run => self.operate.run_sudo = !self.operate.run_sudo,
                            OperationKind::Exec => self.operate.exec_sudo = !self.operate.exec_sudo,
                            _ => {}
                        }
                        self.save_state();
                    }
                    OpField::Keep => {
                        self.operate.exec_keep = !self.operate.exec_keep;
                        self.save_state();
                    }
                    OpField::DryRun => {
                        self.operate.dry_run = !self.operate.dry_run;
                    }
                    // In Shell mode the members field is a single fixed choice,
                    // so Space cycles it inline (from either the mode or value row).
                    OpField::TargetMode | OpField::TargetMembers
                        if self.target_filter.mode == TargetFilterMode::Shell =>
                    {
                        use super::state::persist::ShellMode;
                        self.target_filter.shell = match self.target_filter.shell {
                            ShellMode::Sh => ShellMode::PowerShell,
                            ShellMode::PowerShell => ShellMode::Cmd,
                            ShellMode::Cmd => ShellMode::Sh,
                        };
                        self.save_state();
                    }
                    // Sync source cycles in place (mirrors Shell); Enter still
                    // opens the full picker.
                    OpField::SyncSource => self.cycle_sync_source(),
                    _ => {}
                }
                Ok(true)
            }
            // Ctrl+R runs the current operation from any Operate field.
            KeyCode::Char('r')
                if self.active_tab == TabId::Operate
                    && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                Ok(self.request_execute())
            }
            // 'D' toggles the shared dry-run flag (shown by the Execute button).
            KeyCode::Char('D') if self.active_tab == TabId::Operate => {
                self.operate.dry_run = !self.operate.dry_run;
                Ok(true)
            }
            // 'S' toggles serial execution from anywhere in the Operate tab.
            KeyCode::Char('S') if self.active_tab == TabId::Operate => {
                self.target_filter.serial = !self.target_filter.serial;
                self.save_state();
                Ok(true)
            }
            // Del quick-clears the focused optional field (chip lists, optional
            // text inputs, single-select source). Required fields (Command,
            // Script, CpLocal) are intentionally absent so Del can't blank them.
            // For the ad-hoc list Del removes the last path (incremental).
            KeyCode::Delete if self.active_tab == TabId::Operate => {
                match self.operate.focus {
                    OpField::TargetMembers | OpField::TargetMode => {
                        match self.target_filter.mode {
                            TargetFilterMode::Groups => self.target_filter.groups.clear(),
                            TargetFilterMode::Hosts => self.target_filter.hosts.clear(),
                            // Shell is a fixed single value; All has no members.
                            _ => {}
                        }
                        self.save_state();
                        self.apply_checkout_filter();
                        self.view.dirty = true;
                    }
                    OpField::Skip => {
                        self.target_filter.skip.clear();
                        self.save_state();
                        self.apply_checkout_filter();
                        self.view.dirty = true;
                    }
                    OpField::CheckName => self.operate.check_name.value.clear(),
                    OpField::SyncName => self.operate.sync_name.value.clear(),
                    OpField::SyncSource => self.operate.sync_source_input.value.clear(),
                    OpField::Command => {
                        self.operate.run_command.value.clear();
                        self.save_state();
                    }
                    OpField::Script => {
                        self.operate.exec_script.value.clear();
                        self.save_state();
                    }
                    OpField::CpLocal => {
                        self.operate.cp_local.value.clear();
                        self.save_state();
                    }
                    OpField::CpRemote => {
                        self.operate.cp_remote.value.clear();
                        self.save_state();
                    }
                    OpField::Out => self.operate.out_input.value.clear(),
                    OpField::SyncAdhocInput => {
                        self.operate.sync_adhoc_files.pop();
                    }
                    _ => {}
                }
                Ok(true)
            }

            _ => Ok(false),
        }
    }

    /// View tab keys (after popups, the tab bar and global keys).
    fn handle_view_key(&mut self, key: KeyEvent) -> Result<bool> {
        match key.code {
            // ── View tab ───────────────────────────────────────────────
            KeyCode::Left if self.active_tab == TabId::View => {
                if self.view.focus == ViewFocus::OpSelector {
                    self.cycle_view_op(false);
                } else if matches!(
                    self.view.focus,
                    ViewFocus::TargetMode | ViewFocus::TargetMembers
                ) {
                    self.view_cycle_target_mode(false);
                }
                Ok(true)
            }
            KeyCode::Right if self.active_tab == TabId::View => {
                if self.view.focus == ViewFocus::OpSelector {
                    self.cycle_view_op(true);
                } else if matches!(
                    self.view.focus,
                    ViewFocus::TargetMode | ViewFocus::TargetMembers
                ) {
                    self.view_cycle_target_mode(true);
                }
                Ok(true)
            }
            // Enter activates inputs / opens the inline target pickers.
            KeyCode::Enter if self.active_tab == TabId::View => {
                match self.view.focus {
                    // Enter on the mode row or the value row opens the picker.
                    ViewFocus::TargetMode | ViewFocus::TargetMembers => self.open_member_picker(),
                    ViewFocus::Skip => {
                        let hosts = self.available_hosts();
                        let accent = self.tab_accent();
                        self.popup.member_picker = Some(MemberPicker::new(
                            PickerTarget::Skip,
                            hosts,
                            &self.target_filter.skip,
                            accent,
                        ));
                    }
                    ViewFocus::Specific(0) => {
                        self.view.log_last_input.activate();
                    }
                    ViewFocus::Specific(3) => {
                        self.view.log_since_input.activate();
                    }
                    ViewFocus::Specific(4) => {
                        self.view.log_host_input.activate();
                    }
                    _ => {}
                }
                Ok(true)
            }
            // Space toggles the Log errors checkbox, cycles the action filter,
            // or cycles the shell value.
            KeyCode::Char(' ') if self.active_tab == TabId::View => {
                if self.view.focus == ViewFocus::Specific(1) {
                    self.view.log_errors = !self.view.log_errors;
                    self.view.dirty = true;
                } else if self.view.focus == ViewFocus::Specific(2) {
                    // action enum: cycle forward (None → check → run → exec → cp → sync → None)
                    self.view.log_action = match self.view.log_action {
                        None => Some(ActionFilter::Check),
                        Some(ActionFilter::Check) => Some(ActionFilter::Run),
                        Some(ActionFilter::Run) => Some(ActionFilter::Exec),
                        Some(ActionFilter::Exec) => Some(ActionFilter::Cp),
                        Some(ActionFilter::Cp) => Some(ActionFilter::Sync),
                        Some(ActionFilter::Sync) => None,
                    };
                    self.view.dirty = true;
                } else if self.view.focus == ViewFocus::CombinedToggle
                    && self.view.op == ViewOperationKind::Checkout
                {
                    self.view.checkout_combined = !self.view.checkout_combined;
                    self.save_state();
                    self.view.dirty = true;
                } else if matches!(
                    self.view.focus,
                    ViewFocus::TargetMode | ViewFocus::TargetMembers
                ) && self.target_filter.mode == TargetFilterMode::Shell
                {
                    use super::state::persist::ShellMode;
                    self.target_filter.shell = match self.target_filter.shell {
                        ShellMode::Sh => ShellMode::PowerShell,
                        ShellMode::PowerShell => ShellMode::Cmd,
                        ShellMode::Cmd => ShellMode::Sh,
                    };
                    self.save_state();
                    self.apply_checkout_filter();
                    self.view.dirty = true;
                }
                Ok(true)
            }
            // `c` as a shortcut for toggling combined view from anywhere in Checkout.
            KeyCode::Char('c')
                if self.active_tab == TabId::View
                    && self.view.op == ViewOperationKind::Checkout =>
            {
                self.view.checkout_combined = !self.view.checkout_combined;
                self.save_state();
                self.view.dirty = true;
                Ok(true)
            }
            KeyCode::Up | KeyCode::Char('k') if self.active_tab == TabId::View => {
                self.view_focus_up();
                Ok(true)
            }
            KeyCode::Down | KeyCode::Char('j') if self.active_tab == TabId::View => {
                self.view_focus_down();
                Ok(true)
            }
            KeyCode::PageUp if self.active_tab == TabId::View => {
                self.checkout_viewport.page_up();
                Ok(true)
            }
            KeyCode::PageDown if self.active_tab == TabId::View => {
                self.checkout_viewport.page_down();
                Ok(true)
            }
            KeyCode::Home if self.active_tab == TabId::View => {
                self.checkout_viewport.home();
                Ok(true)
            }
            KeyCode::End if self.active_tab == TabId::View => {
                self.checkout_viewport.end();
                Ok(true)
            }

            KeyCode::Char('o') if self.active_tab == TabId::View => {
                let has_data = match self.view.op {
                    ViewOperationKind::Checkout => !self.checkout_snapshots.is_empty(),
                    ViewOperationKind::Log => !self.view.log.is_empty(),
                    ViewOperationKind::List => self.view.list.is_some(),
                };
                if has_data {
                    self.popup.export = Some(ExportPopup::new(self.view.op));
                } else {
                    self.error = Some("No data to export".to_string());
                }
                Ok(true)
            }

            // 'e' on a List result row opens the Config edit form for that entry.
            KeyCode::Char('e')
                if self.active_tab == TabId::View
                    && self.view.op == ViewOperationKind::List
                    && self.view.focus == ViewFocus::Result =>
            {
                self.open_edit_from_view_list();
                Ok(true)
            }

            _ => Ok(false),
        }
    }

    fn render(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        self.hits.clear();
        // Terminal-size guard (§7.8): below threshold, render only the warning.
        if area.width < MIN_COLS || area.height < MIN_ROWS {
            let msg = format!(
                "Terminal too small (need {}×{}+; have {}×{})\n\nResize the terminal to continue.",
                MIN_COLS, MIN_ROWS, area.width, area.height
            );
            let p = Paragraph::new(msg)
                .style(Style::default().fg(self.theme.error))
                .wrap(Wrap { trim: false });
            frame.render_widget(p, area);
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(area);

        self.render_tab_bar(chunks[0], frame);
        match self.active_tab {
            TabId::Config => self.render_config(chunks[1], frame),
            TabId::Operate => self.render_operate(chunks[1], frame),
            TabId::View => {
                // Chrome rows: " View " block border (2) + op selector (2) +
                // Results block border (2) = 6 base.
                // Checkout/List add the inline Common zone (2 rows, +1 when a
                // Members row is shown for Groups/Hosts); Checkout adds 1 more
                // for the table header. Log adds the 1-row summary + 5 specific.
                let common_zone = if self.target_filter.mode != TargetFilterMode::All {
                    3
                } else {
                    2
                };
                // Chrome height: 6 base (View block border + op selector + Result block border)
                // + common_zone (target/skip) + per-op extras.
                // Checkout adds 1 for the combined toggle row + 1 for table header.
                // List adds nothing extra. Log uses a fixed 12.
                let chrome = match self.view.op {
                    ViewOperationKind::Checkout => 6 + common_zone + 1 + 1, // +toggle +header
                    ViewOperationKind::List => 6 + common_zone,
                    ViewOperationKind::Log => 12, // 6 base + 1 summary + 5 specific
                };
                let view_h = chunks[1].height.saturating_sub(chrome as u16) as usize;
                let row_count = match self.view.op {
                    ViewOperationKind::Checkout => self.checkout_snapshots.len(),
                    ViewOperationKind::List => self
                        .view
                        .list
                        .as_ref()
                        .map(super::tabs::view_tab::list_line_count)
                        .unwrap_or(0),
                    ViewOperationKind::Log => self.view.log.len(),
                };
                self.checkout_viewport.set_dims(row_count, view_h);
                let checkout = if matches!(self.view.op, ViewOperationKind::Checkout) {
                    Some((&*self.checkout_snapshots, &self.checkout_columns))
                } else {
                    None
                };
                let list = if matches!(self.view.op, ViewOperationKind::List) {
                    self.view.list.as_ref()
                } else {
                    None
                };
                let log = if matches!(self.view.op, ViewOperationKind::Log) {
                    Some(&*self.view.log)
                } else {
                    None
                };
                let specific_focused = match self.view.focus {
                    ViewFocus::Specific(i) if self.view.op == ViewOperationKind::Log => Some(i),
                    _ => None,
                };
                let op_selector_focused = self.view.focus == ViewFocus::OpSelector;
                let result_focused = self.view.focus == ViewFocus::Result;
                let target_mode_focused = self.view.focus == ViewFocus::TargetMode;
                let target_members_focused = self.view.focus == ViewFocus::TargetMembers;
                let skip_focused = self.view.focus == ViewFocus::Skip;
                let combined_toggle_focused = self.view.focus == ViewFocus::CombinedToggle;
                let view_target_count = self.target_count();
                let data = super::tabs::view_tab::ViewRenderData {
                    view_op: self.view.op,
                    theme: &self.theme,
                    overlay_open: !self.overlays().is_empty(),
                    op_selector_focused,
                    result_focused,
                    target_filter: &self.target_filter,
                    target_count: view_target_count,
                    target_mode_focused,
                    target_members_focused,
                    skip_focused,
                    combined_toggle_focused,
                    checkout_combined: self.view.checkout_combined,
                    loading: self.view.loading,
                    checkout,
                    list,
                    log,
                    result_scroll: self.checkout_viewport.scroll_y,
                    checkout_selected: self.checkout_viewport.selected,
                    log_last_input: &self.view.log_last_input,
                    log_since_input: &self.view.log_since_input,
                    log_host_input: &self.view.log_host_input,
                    log_errors: self.view.log_errors,
                    log_action: self.view.log_action.as_ref().map_or("all", |a| a.as_str()),
                    specific_focused,
                    hits: &self.hits,
                };
                super::tabs::view_tab::render_view(&data, chunks[1], frame);
            }
        }
        self.render_status_bar(chunks[2], frame);

        for overlay in self.overlays() {
            if overlay != Overlay::Config {
                self.hits.barrier();
            }
            match overlay {
                Overlay::Config => {} // drawn by the Config tab over its body
                Overlay::RunConfirm => self.render_run_confirm(area, frame),
                Overlay::RunningOp => self.render_progress_popup(area, frame),
                Overlay::Results => self.render_results_popup(area, frame),
                Overlay::Log => self.render_log_overlay(area, frame),
                Overlay::Info => self.render_info_popup(area, frame),
                Overlay::Help => self.render_help_popup(area, frame),
                Overlay::MemberPicker => {
                    let theme = self.theme;
                    if let Some(picker) = &mut self.popup.member_picker {
                        picker.render(area, &theme, frame, &self.hits);
                    }
                }
                Overlay::Export => self.render_export_popup(area, frame),
                Overlay::Auth => self.render_auth_popup(area, frame),
            }
        }
    }

    /// Open overlays, bottom → top. The topmost one receives every key
    /// (`handle_popup_key` checks them in reverse of this order) and is drawn last.
    pub(crate) fn overlays(&self) -> Vec<Overlay> {
        let mut v = Vec::new();
        if self.active_tab == TabId::Config && self.config_tab.is_any_popup_open() {
            v.push(Overlay::Config);
        }
        if self.running_op.is_some() {
            v.push(Overlay::RunningOp);
        }
        if self.run_confirm.is_some() {
            v.push(Overlay::RunConfirm);
        }
        if self.completed_view.is_some() {
            v.push(Overlay::Results);
        }
        if self.log_overlay_open {
            v.push(Overlay::Log);
        }
        if self.info_open {
            v.push(Overlay::Info);
        }
        if self.help_open {
            v.push(Overlay::Help);
        }
        if self.popup.member_picker.is_some() {
            v.push(Overlay::MemberPicker);
        }
        if self.popup.export.is_some() {
            v.push(Overlay::Export);
        }
        if self.popup.auth.is_some() {
            v.push(Overlay::Auth);
        }
        v
    }

    /// K4 confirm: "Run <op> on all N hosts?" — only `y` runs.
    fn render_run_confirm(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let n = self.run_confirm.unwrap_or(0);
        let op = operate_tab::op_name(self.operate.operation);
        let text = format!("Run {op} on all {n} hosts (not a dry run)?");
        let keys = "[y] Run   [n/Esc] Cancel";
        let popup = super::components::popup::content_rect(text.chars().count() + 4, 3, area);
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.warning))
            .title(" Confirm ");
        let body = vec![
            Line::from(format!("  {text}")),
            Line::from(""),
            Line::from(Span::styled(
                format!("  {keys}"),
                Style::default().fg(self.theme.inactive),
            )),
        ];
        frame.render_widget(Paragraph::new(body).block(block), popup);
        self.hits.push(popup, Hit::Inert);
        let row = Rect::new(popup.x + 1, popup.y + 3, popup.width.saturating_sub(2), 1);
        self.hits.yes_no(row, &format!("  {keys}"));
    }

    fn render_tab_bar(&self, area: Rect, frame: &mut ratatui::Frame) {
        let titles: Vec<&str> = TabId::ALL.iter().map(|t| t.label()).collect();
        let selected = TabId::ALL
            .iter()
            .position(|t| *t == self.active_tab)
            .unwrap_or(0);
        let accent = match self.active_tab {
            TabId::Config => self.theme.accent_config,
            TabId::Operate => self.theme.accent_operate,
            TabId::View => self.theme.accent_checkout,
        };
        let highlight = Style::default().fg(accent).add_modifier(Modifier::BOLD);
        // One row: " sshi " · tabs · version right-aligned.
        let version = format!("v{} ", env!("CARGO_PKG_VERSION"));
        frame.render_widget(
            Paragraph::new(version.as_str())
                .style(Style::default().fg(self.theme.inactive))
                .right_aligned(),
            area,
        );
        let name = Span::styled(
            " sshi ",
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        );
        let name_w = name.width() as u16;
        frame.render_widget(Paragraph::new(name), area);
        let tabs_area = Rect {
            x: area.x + name_w.min(area.width),
            width: area.width.saturating_sub(name_w + version.len() as u16),
            ..area
        };
        let mut x = tabs_area.x;
        for (tab, title) in TabId::ALL.iter().zip(&titles) {
            let w = unicode_width::UnicodeWidthStr::width(*title) as u16 + 2; // " title "
            let w = w.min(tabs_area.right().saturating_sub(x));
            self.hits.push(Rect::new(x, area.y, w, 1), Hit::Tab(*tab));
            x = x.saturating_add(w + 1); // divider
        }
        let tabs = Tabs::new(titles)
            .select(selected)
            .style(Style::default().fg(self.theme.inactive))
            .highlight_style(highlight);
        frame.render_widget(tabs, tabs_area);
    }

    fn render_config(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let overlay_open = !self.overlays().is_empty();
        self.config_tab.render(
            area,
            frame,
            &self.theme,
            &self.config,
            self.config_path.as_deref(),
            overlay_open,
            &self.hits,
        );
    }

    /// Post-process state after a key was delegated to the Config tab. Shared by
    /// the popup-guard and general Config key paths so both flush pending
    /// deletes, autosave, validation errors, and the name-picker reopen
    /// consistently (entry-form keys go through the popup-guard path).
    fn after_config_key(&mut self) {
        if let Some((kind, index)) = self.config_tab.pending_delete.take() {
            self.config_tab
                .execute_delete(Arc::make_mut(&mut self.config), kind, index);
        }
        // Autosave: every committed mutation marks the config dirty + pending,
        // which we flush to disk here (no explicit save key).
        if self.config_tab.pending_save {
            self.config_tab.pending_save = false;
            self.save_config();
        }
        if let Some(err) = self.config_tab.pending_error.take() {
            self.error = Some(err);
        }
        // The add-entry form was opened from an Operate name picker: once it
        // closes (commit or cancel), return to Operate and reopen the picker
        // with the (possibly new) entry available.
        if self.popup.reopen_name_picker.is_some() && self.config_tab.entry_form.is_none() {
            let target = self.popup.reopen_name_picker.take().unwrap();
            self.active_tab = TabId::Operate;
            self.open_name_picker(target);
        }
        // The edit form was opened from the View tab's List result: once it
        // closes (commit or cancel), return to View and restore the cursor.
        if self.popup.reopen_view_edit.is_some() && self.config_tab.entry_form.is_none() {
            let saved_cursor = self.popup.reopen_view_edit.take().unwrap();
            self.active_tab = TabId::View;
            self.view.focus = ViewFocus::Result;
            self.checkout_viewport.selected = saved_cursor;
            // Refresh list data since the config may have changed.
            self.view.dirty = true;
        }
    }

    /// Switch the active tab, clearing any transient error banner so it does
    /// not stay stuck on screen after the user navigates away.
    fn goto_tab(&mut self, tab: TabId) {
        if self.active_tab != tab {
            self.error = None;
        }
        self.active_tab = tab;
    }

    /// Call after every change to `config`: View reloads its data and shows the
    /// probes that are enabled now (B108).
    fn on_config_changed(&mut self) {
        self.checkout_columns = DisplayColumns::from_config(&self.config);
        self.db_stale = true;
        self.view.dirty = true;
        if self.target_filter.timeout_override == 0 {
            self.target_filter.timeout = self.config.settings.default_timeout;
            self.last_timeout_secs = self.target_filter.timeout;
        }
    }

    fn save_config(&mut self) {
        self.on_config_changed();
        // Consume the snapshot captured at the commit site. Re-capturing here
        // would be too late — `commit_entry_form` etc. already wiped viewports.
        let snap = self.config_tab.consume_pending_snapshot();
        let explicit_path = self.config_path.clone();
        let path_arg = explicit_path.as_deref();
        if read_disk_text(path_arg) != self.config_tab.disk_text {
            self.error = Some(CONFLICT_MSG.to_string());
            return;
        }
        match crate::config::app::save(&self.config, path_arg) {
            Ok(()) => {
                self.config_tab.config_dirty = false;
                self.config_tab.reload_banner_until = Some(Instant::now() + Duration::from_secs(2));
                // Resolve the actual saved path so reload sees the correct mtime.
                let resolved_path = crate::config::app::resolve_path(path_arg).ok();
                if let Some(resolved) = resolved_path.as_ref() {
                    if self.config_path.is_none() {
                        self.config_path = Some(resolved.clone());
                    }
                    self.config_tab.reload(&self.config, Some(resolved));
                } else {
                    self.config_tab.reload(&self.config, path_arg);
                }
                if let Some(snap) = snap {
                    self.config_tab.restore_selection(snap, &self.config);
                }
            }
            Err(e) => {
                self.error = Some(format!("Config save failed: {e}"));
            }
        }
    }

    /// Best-effort flush of dirty config to disk during shutdown.
    ///
    /// Unlike `save_config()`, this does NOT trigger reload, banner state, or
    /// selection-snapshot bookkeeping — the UI is tearing down. Delegates to
    /// the free function `flush_config_if_dirty` so the persistence logic
    /// is unit-testable without constructing a full `App`.
    fn flush_dirty_config_to_disk(&mut self) {
        flush_config_if_dirty(
            &mut self.config_tab.config_dirty,
            &self.config,
            self.config_path.as_deref(),
            &self.config_tab.disk_text,
        );
    }

    /// Replace the in-memory config with the file's content, dropping any
    /// unsaved change. On failure the old config stays and saves stay refused.
    fn reload_config_from_disk(&mut self, path: &std::path::Path) {
        let snap = self.config_tab.capture_selection(&self.config);
        match crate::config::app::load(Some(path)) {
            Ok(Some(new_config)) => {
                self.config = Arc::new(new_config);
                self.on_config_changed();
                self.config_tab.reload(&self.config, Some(path));
                self.config_tab.reload_banner_until = Some(Instant::now() + Duration::from_secs(2));
                self.config_tab.restore_selection(snap, &self.config);
                self.error = None;
            }
            Ok(None) => self.error = Some("Config file not found.".to_string()),
            Err(e) => self.error = Some(format!("Config reload failed: {e:#}")),
        }
    }

    fn config_add_kind(&self) -> Option<super::tabs::config_tab::EntryFormKind> {
        use super::tabs::config_tab::EntryFormKind;
        let item = self
            .config_tab
            .items
            .get(self.config_tab.sidebar_vp.selected);
        match item {
            Some(super::tabs::config_tab::SidebarItem::SectionHosts)
            | Some(super::tabs::config_tab::SidebarItem::Host(_)) => Some(EntryFormKind::Host),
            Some(super::tabs::config_tab::SidebarItem::SectionChecks)
            | Some(super::tabs::config_tab::SidebarItem::Check(_)) => Some(EntryFormKind::Check),
            Some(super::tabs::config_tab::SidebarItem::SectionSyncs)
            | Some(super::tabs::config_tab::SidebarItem::Sync(_)) => Some(EntryFormKind::Sync),
            _ => None,
        }
    }

    fn handle_log_overlay_key(&mut self, key: KeyEvent) -> Result<bool> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('L') => {
                self.log_overlay_open = false;
                Ok(true)
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.log_overlay_vp.move_up();
                Ok(true)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.log_overlay_vp.move_down();
                Ok(true)
            }
            KeyCode::PageUp => {
                self.log_overlay_vp.page_up();
                Ok(true)
            }
            KeyCode::PageDown => {
                self.log_overlay_vp.page_down();
                Ok(true)
            }
            KeyCode::Home => {
                self.log_overlay_vp.home();
                Ok(true)
            }
            KeyCode::End => {
                self.log_overlay_vp.end();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn render_log_overlay(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let popup_area = centered_rect(80, 60, area);
        frame.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.warning))
            .title(" Log (L to close) ");
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let buf: &LogBufferHandle = match &self.log_buffer {
            Some(b) => b,
            None => {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "(log capture not available)",
                        Style::default().fg(self.theme.inactive),
                    )),
                    inner,
                );
                return;
            }
        };

        let entries = buf.snapshot();
        let visible_h = inner.height as usize;
        self.log_overlay_vp.set_dims(entries.len(), visible_h);

        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    "(no log entries yet)",
                    Style::default().fg(self.theme.inactive),
                )),
                inner,
            );
            return;
        }

        let (start, end) = self.log_overlay_vp.visible_range();
        let lines: Vec<Line> = entries[start..end.min(entries.len())]
            .iter()
            .enumerate()
            .map(|(rel, entry)| {
                let abs = start + rel;
                let is_sel = abs == self.log_overlay_vp.selected;
                let level_color = match entry.level.as_str() {
                    "ERROR" => self.theme.error,
                    "WARN" => self.theme.warning,
                    "INFO" => self.theme.accent_checkout,
                    _ => self.theme.inactive,
                };
                let style = if is_sel {
                    Style::default()
                        .fg(level_color)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    Style::default().fg(level_color)
                };
                let prefix = if is_sel { "▶ " } else { "  " };
                let text = truncate(
                    &format!(
                        "{}{:5} {} {}",
                        prefix, entry.level, entry.target, entry.text
                    ),
                    inner.width as usize,
                );
                Line::from(Span::styled(text, style))
            })
            .collect();

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_auth_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        use ratatui::style::Color;
        let popup_area = super::components::popup::content_rect(58, 6, area);
        frame.render_widget(Clear, popup_area);

        let popup = match &self.popup.auth {
            Some(p) => p,
            None => return,
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(" SSH Authentication ");
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let chunks = ratatui::layout::Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2),
                Constraint::Length(3),
                Constraint::Min(0),
            ])
            .split(inner);

        let prompt_text = Paragraph::new(popup.prompt.as_str())
            .style(Style::default().fg(self.theme.inactive))
            .wrap(Wrap { trim: true });
        frame.render_widget(prompt_text, chunks[0]);

        // Render masked input (show '*' for each character).
        let masked: String = "*".repeat(popup.input.value.chars().count());
        let masked_field = InputField::new(&masked);
        masked_field.render(frame, chunks[1], "Credential", true);

        let hint = Paragraph::new(Span::styled(
            "Enter to confirm · Esc to cancel",
            Style::default().fg(self.theme.inactive),
        ));
        frame.render_widget(hint, chunks[2]);
    }

    fn render_export_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        use ratatui::style::Color;
        let popup_area = content_aware_popup_rect(area, 60, 50, 200, 9);
        frame.render_widget(Clear, popup_area);

        let popup = match &self.popup.export {
            Some(p) => p,
            None => return,
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(" Export Report to File ");
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let command_name = match popup.source {
            ViewOperationKind::Checkout => "checkout",
            ViewOperationKind::Log => "log",
            ViewOperationKind::List => "list",
        };

        let prompt = format!(
            "Enter path to save {} report (.json or .html).\nLeave empty for auto-generated name.",
            command_name
        );
        let wrap_width = inner.width.max(1) as usize;
        let prompt_lines = wrap_text_to_lines(&prompt, wrap_width);
        let prompt_height = prompt_lines.len() as u16;

        let chunks = ratatui::layout::Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(prompt_height),
                Constraint::Length(3),
                Constraint::Min(0),
            ])
            .split(inner);

        let prompt_text = Paragraph::new(prompt_lines)
            .style(Style::default().fg(self.theme.inactive))
            .wrap(Wrap { trim: true });
        frame.render_widget(prompt_text, chunks[0]);

        popup
            .input
            .render(frame, chunks[1], "Output File Path", true);

        let hint = Paragraph::new(Span::styled(
            "Enter to confirm · Esc to cancel",
            Style::default().fg(self.theme.inactive),
        ));
        frame.render_widget(hint, chunks[2]);
    }

    /// §7.4 external editor 4-stage flow.
    ///
    /// Called from `run()` when `needs_editor_open` is set — giving access to
    /// the `Terminal` object needed for `terminal.clear()` after restore.
    fn do_open_editor(
        &mut self,
        terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
    ) -> Result<()> {
        let path = match &self.config_path {
            Some(p) => p.clone(),
            None => match crate::config::app::resolve_path(None) {
                Ok(p) => p,
                Err(e) => {
                    self.error = Some(format!("Cannot resolve config path: {e}"));
                    return Ok(());
                }
            },
        };

        // Same order as `sshi config`: $VISUAL → $EDITOR → platform default.
        let editor = crate::commands::config::resolve_editor();

        // Stage 1 — PAUSE: leave alternate screen + disable raw mode.
        let _ = execute!(io::stdout(), crossterm::event::DisableBracketedPaste);
        let _ = execute!(
            io::stdout(),
            crossterm::event::DisableMouseCapture,
            terminal::LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
        let _ = io::stdout().flush();

        // Stage 2 — EXECUTE.
        let status = crate::commands::config::editor_command(&editor, &path).status();

        // Stage 3 — RESTORE: re-enter alternate screen.
        let _ = terminal::enable_raw_mode();
        let _ = execute!(
            io::stdout(),
            terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture
        );
        let _ = execute!(io::stdout(), crossterm::event::EnableBracketedPaste);
        terminal.clear()?;

        if let Err(e) = &status {
            self.error = Some(format!("Failed to launch '{editor}': {e}"));
            return Ok(());
        }

        // Reload if the file no longer matches what is loaded.
        if read_disk_text(Some(&path)) != self.config_tab.disk_text {
            self.reload_config_from_disk(&path);
        }

        Ok(())
    }

    fn render_operate(&self, area: Rect, frame: &mut ratatui::Frame) {
        let target_count = self.target_count();
        let data = OperateRenderData {
            focus: self.operate.focus,
            operation: self.operate.operation,
            dry_run: self.operate.dry_run,
            sync_adhoc_files: &self.operate.sync_adhoc_files,
            sync_adhoc_input: &self.operate.sync_adhoc_input,
            sync_source_input: &self.operate.sync_source_input,
            run_command: &self.operate.run_command,
            exec_script: &self.operate.exec_script,
            cp_local_input: &self.operate.cp_local,
            cp_remote_input: &self.operate.cp_remote,
            check_name_input: &self.operate.check_name,
            sync_name_input: &self.operate.sync_name,
            out_input: &self.operate.out_input,
            run_sudo: self.operate.run_sudo,
            exec_sudo: self.operate.exec_sudo,
            exec_keep: self.operate.exec_keep,
            theme: &self.theme,
            is_running: self.running_op.is_some(),
            target_filter: &self.target_filter,
            target_count,
            overlay_open: !self.overlays().is_empty(),
            hits: &self.hits,
        };
        operate_tab::render_operate(&data, area, frame);
    }

    fn render_progress_popup(&self, area: Rect, frame: &mut ratatui::Frame) {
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

    /// Title and lines of the results popup for `report`, built once when the
    /// report arrives (B50) instead of on every frame.
    fn results_view(&self, report: &CommandReport) -> ResultsView {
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

    fn render_results_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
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

    fn render_info_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let (title, body) = match self.info_section {
            InfoSection::TabInfo => (
                " Info (i) — Tab cycle: Tab-info / About / Help ",
                self.render_tab_info_body(),
            ),
            InfoSection::About => (
                " About (i) — Tab cycle: Tab-info / About / Help ",
                self.render_about_body("Press Tab to cycle: Tab-info → About → Keybindings."),
            ),
            InfoSection::Help => (
                " Keybindings (i) — Tab cycle: Tab-info / About / Help ",
                self.render_help_body(),
            ),
        };
        let popup_area = content_aware_popup_rect(area, 60, 80, body.len(), 24);
        frame.render_widget(Clear, popup_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.border_active))
            .title(title);
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let wrap_width = inner.width.max(1) as usize;
        let lines = wrap_text_to_lines(&body, wrap_width);
        let visible_h = inner.height as usize;
        self.info_vp.set_dims(lines.len(), visible_h);
        let scroll = self.info_vp.scroll_y;
        let p = Paragraph::new(lines)
            .scroll((scroll as u16, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
    }

    fn render_tab_info_body(&self) -> String {
        match self.active_tab {
            TabId::Operate => format!(
                "Operate tab\n\nSelect an operation with ← → on the Operation row.\n\ncheck — collect host metrics and write to DB.\nrun   — execute a shell command on all targets.\nexec  — upload and run a local script on targets.\nsync  — sync files between hosts.\ncp    — copy a local file/dir to targets (defaults to ~).\n\nUse ← → on Target mode to change filter; Enter on Members/Skip to select targets; press Enter on [Execute] to run.\nSet the Out field to write a .json/.html report (auto-named if left bare).\n`d` toggles dry-run: a preview that contacts no hosts and writes no report.\nEsc cancels a running operation (may take up to {}s per host).\n\nTab cycles fields within a section; ↑↓ move across sections.\nPgUp/PgDn/Home/End scroll the applicable-entries list and the progress popup.\n\nResults popup opens automatically upon completion; press Esc to close.",
                self.last_timeout_secs
            ),
            TabId::View => "View tab\n\nView checkout snapshots, host/config list, or operation log.\nUse ↑↓ to move between fields; ←→ switches op (on Op row) or target mode.\nEnter on Members/Skip opens the picker; PgUp/PgDn/Home/End scroll results.\no     — export the currently viewed data to a report file.\nData refreshes automatically on op switch and after operations.".to_string(),
            TabId::Config => format!(
                "Config tab (read-only browser)\n\n\
                 Sidebar: ↑↓ / jk to move between sections and entries.\n\
                 Space / Enter on a ▼/▶ section header collapses or expands it.\n\
                 Field table: → or Tab to enter, ← to return to sidebar.\n\
                 Within each pane: ↑↓ / jk / PgUp / PgDn / Home / End.\n\n\
                 E  — open config in $VISUAL / $EDITOR / vi (TUI suspends,\n\
                      resumes after exit; config reloads if file was changed).\n\n\
                 Config path: {}",
                self.config_path
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .or_else(|| crate::config::app::config_path().ok().map(|p| p.display().to_string()))
                    .unwrap_or_else(|| "(default config.toml)".to_string())
            ),
        }
    }

    /// About-section body sourced from compile-time Cargo env! macros so the
    /// `[package]` table in Cargo.toml remains the single source of truth
    /// (audit §1 P18 HIGH). `cycle_hint` is appended (preceded by a blank
    /// line) when non-empty — each popup passes its own toggle hint.
    fn render_about_body(&self, cycle_hint: &str) -> String {
        let name = env!("CARGO_PKG_NAME");
        let version = env!("CARGO_PKG_VERSION");
        let description = env!("CARGO_PKG_DESCRIPTION");
        let authors = env!("CARGO_PKG_AUTHORS");
        let license = env!("CARGO_PKG_LICENSE");
        let homepage = env!("CARGO_PKG_HOMEPAGE");
        let repository = env!("CARGO_PKG_REPOSITORY");
        let mut body = format!(
            "{name} v{version}\n\n\
             {description}\n\n\
             Author:     {authors}\n\
             License:    {license}\n\
             Homepage:   {homepage}\n\
             Repository: {repository}\n\n\
             Privacy: sshi is a local CLI/TUI tool. It connects only to the\n\
             SSH hosts you configure in sshi's config.toml or ~/.ssh/config.\n\
             No telemetry, analytics, or automatic update checks are performed.\n\
             Operation logs and per-host checkout snapshots are stored locally in\n\
             the sshi state database (see `state_dir` in config.toml)."
        );
        if !cycle_hint.is_empty() {
            body.push_str("\n\n");
            body.push_str(cycle_hint);
        }
        body
    }

    fn render_help_body(&self) -> String {
        "\
Global keys
  1 / 2 / 3   Switch to Config / Operate / View
  Tab         Next tab; Shift+Tab previous tab
  y           Copy the focused value / selected row (OSC 52)
  Mouse       Click tabs, options, fields, rows, popup buttons;
              click a selected row again to open it; wheel
              scrolls the list or popup under the pointer.
              Shift/Option-drag selects text in most terminals
  q           Quit (state saved)
  Ctrl+C      Quit immediately (state saved)
  Esc         Close popup / clear error; otherwise go to the
              tab's first field
  ?           Toggle this help (Tab: Help / About)
  L           Toggle log overlay
  i           Toggle contextual info popup

Operate tab
  ↑↓ / j k    Move field: Operation → Target → Members → Skip →
              Timeout → Serial → dry-run → Output → params → Execute
  ← →         (Operation / Target) cycle option; (Timeout) ±5s
  Enter / e   (text field) edit; (Members / Skip / Entries) open
              picker; Enter on Execute runs the operation
  Ctrl+R      Run the current operation (from any field); asks
              first when it would hit all hosts without dry-run
  D           Toggle dry-run
  S           Toggle serial execution
  Space       (checkbox) toggle; (Shell members / Source) cycle
  Del         Clear the focused optional field; on Add path,
              remove the last path
  Esc         Dismiss results popup / cancel running operation
  (while typing) Enter to confirm, Esc to revert

Sync parameters
  Enter on Entries / Source  Open the multi/single-select popup
  Space on Source            Cycle source host (none → host → … → none)
  Enter on Add path          Add typed path to the list
  Del on Add path            Remove last path from the list

View tab
  ← →         (Show row) cycle checkout / list / log; (Target row)
              cycle mode
  ↑↓ / j k    Move row selection / fields
  Enter       (Members/Skip) open picker
  Space       (Log row) toggle error filter / cycle shell
  c           Toggle combined checkout view
  e           Edit focused entry in Config (List view)
  o           Export currently viewed data to report
  PgUp/PgDn   Page navigation
  Home/End    Jump to top / bottom

Member picker popup (Members / Skip)
  ↑↓ / j k    Move selection
  Space / x   Toggle item selection
  Enter       Apply selection
  Esc         Cancel

Config tab
  ↑↓ / j k    Move sidebar / field rows
  ← / →       Switch zone (sidebar ↔ fields)
  PgUp/PgDn   Page navigation
  Home/End    Jump to top / bottom
  e / Enter   Edit text field inline; cycle option fields (bool/shell/enum)
  Space       Cycle the focused option field (bool/shell/tri-bool/enum)
  Del         Clear the focused optional field (required names are kept)
  a           Add new entry (host / check / sync)
  d           Delete focused entry (y confirms)
              Changes autosave to disk, keeping file formatting
  E           Open config in $VISUAL/$EDITOR (TUI suspends, reloads on change)
  R           Reload config from disk (drops an unsaved change)

Log overlay
  L           Open / close
  ↑↓ / j k    Scroll
  PgUp/PgDn   Page navigation
  Home/End    Jump to top / bottom
"
        .to_string()
    }

    fn render_status_bar(&self, area: Rect, frame: &mut ratatui::Frame) {
        // One row: a banner or error replaces the hints until dismissed.
        if self.active_tab == TabId::Config && self.config_tab.banner_active() {
            let p = Paragraph::new(format!("  {} Config saved", self.theme.glyphs.ok)).style(
                Style::default()
                    .fg(self.theme.warning)
                    .add_modifier(Modifier::BOLD),
            );
            frame.render_widget(p, area);
            return;
        }
        if let Some(n) = &self.notice {
            let p = Paragraph::new(format!("  {n}")).style(Style::default().fg(self.theme.warning));
            frame.render_widget(p, area);
            return;
        }
        if let Some(err) = &self.error {
            let p = Paragraph::new(format!("{err}  (Esc: dismiss)"))
                .style(Style::default().fg(self.theme.error));
            frame.render_widget(p, area);
            return;
        }
        let (items, tail) = self.status_hints();
        let hints = fit_hints(items, tail, area.width as usize);
        let p = Paragraph::new(Line::from(vec![Span::styled(
            hints.as_str(),
            Style::default().fg(self.theme.inactive),
        )]));
        frame.render_widget(p, area);
    }

    /// Status-bar hints for what currently has the keys: the top overlay, an
    /// active text input, else the tab. Returns (droppable items, kept tail).
    fn status_hints(&self) -> (&'static [&'static str], &'static [&'static str]) {
        const MAIN_TAIL: &[&str] = &["?:Help", "q:Quit"];
        if let Some(top) = self.overlays().last() {
            let items: &[&str] = match top {
                Overlay::Auth => &["Enter:Submit", "Esc:Cancel"],
                Overlay::Export => &["Enter:Save", "Esc:Cancel"],
                Overlay::MemberPicker => &["↑↓:Move", "Space:Toggle", "Enter:Apply", "Esc:Cancel"],
                Overlay::Help => &["↑↓/PgUp/PgDn:Scroll", "Tab:Help/About", "Esc/?:Close"],
                Overlay::Info => &["↑↓/PgUp/PgDn:Scroll", "Tab:Section", "Esc/i:Close"],
                Overlay::Log => &["↑↓/PgUp/PgDn:Scroll", "Esc/L:Close"],
                Overlay::Results => &["↑↓/PgUp/PgDn:Scroll", "Enter/Esc:Close"],
                Overlay::RunConfirm => &["y:Run", "n/Esc:Cancel"],
                Overlay::RunningOp => &["Esc:Cancel run", "Tab:Switch tab"],
                Overlay::Config => {
                    let ct = &self.config_tab;
                    match &ct.confirm {
                        Some(c)
                            if matches!(
                                c.action,
                                super::tabs::config_tab::ConfirmAction::DeleteEntry { .. }
                            ) =>
                        {
                            &["y:Delete", "n/Esc:Cancel"]
                        }
                        Some(_) => &["y/Enter:Yes", "n/Esc:Cancel"],
                        None if ct.direct_vec_editor.is_some() => {
                            &["↑↓:Move", "a:Add", "d:Del", "s:Save", "Esc:Cancel"]
                        }
                        None if ct.direct_group_picker.is_some() => {
                            &["↑↓:Move", "Space:Toggle", "Enter/s:Apply", "Esc:Cancel"]
                        }
                        None if ct.entry_form.is_some() => &[
                            "↑↓:Fields",
                            "Enter/e:Edit",
                            "Space:Cycle",
                            "s:Save",
                            "Esc:Cancel",
                        ],
                        None => &["Enter:Apply", "Esc:Revert"],
                    }
                }
            };
            return (items, &[]);
        }
        if self.text_input_active() {
            return (&["Enter:Apply", "Esc:Revert"], &[]);
        }
        let items: &[&str] = match self.active_tab {
            TabId::Operate if self.operate.focus == OpField::Execute => &[
                "Enter:Run",
                "↑↓:Fields",
                "S:Serial",
                "D:Dry",
                "L:Log",
                "i:Info",
            ],
            TabId::Config => &[
                "↑↓:Rows",
                "←→:Zones",
                "e:Edit",
                "a:Add",
                "d:DelEntry",
                "Del:Clear",
                "y:Copy",
                "E:Editor",
                "L:Log",
                "i:Info",
            ],
            TabId::Operate => &[
                "↑↓:Fields",
                "←→:Value",
                "Enter:Pick",
                "^R:Run",
                "Space:Toggle",
                "Del:Clear",
                "S:Serial",
                "D:Dry",
            ],
            TabId::View => &[
                "↑↓:Fields",
                "←→:Show/Mode",
                "Enter:Pick",
                "PgUp/PgDn",
                "o:Export",
                "y:Copy",
                "L:Log",
                "i:Info",
            ],
        };
        (items, MAIN_TAIL)
    }

    /// K5: the text `y` copies — the focused value or selected result row.
    fn yank_text(&self) -> Option<String> {
        use super::tabs::config_tab::SidebarItem;
        use super::tabs::view_tab::ListEditTarget;
        match self.active_tab {
            TabId::Config => match self.config_tab.zone {
                ConfigZone::FieldTable => self
                    .config_tab
                    .current_descriptors(&self.config)
                    .get(self.config_tab.field_vp.selected)
                    .map(|f| f.display_value.clone()),
                ConfigZone::Sidebar => {
                    match self
                        .config_tab
                        .items
                        .get(self.config_tab.sidebar_vp.selected)?
                    {
                        SidebarItem::Host(i) => self.config.host.get(*i).map(|h| h.name.clone()),
                        SidebarItem::Check(i) => {
                            self.config.check.get(*i).and_then(|c| c.name.clone())
                        }
                        SidebarItem::Sync(i) => self
                            .config
                            .sync
                            .get(*i)
                            .map(|s| s.name.clone().unwrap_or_else(|| s.id.clone())),
                        _ => None,
                    }
                }
            },
            TabId::Operate => {
                let o = &self.operate;
                let f = match o.focus {
                    OpField::Command => &o.run_command,
                    OpField::Script => &o.exec_script,
                    OpField::SyncAdhocInput => &o.sync_adhoc_input,
                    OpField::SyncSource => &o.sync_source_input,
                    OpField::CpLocal => &o.cp_local,
                    OpField::CpRemote => &o.cp_remote,
                    OpField::CheckName => &o.check_name,
                    OpField::SyncName => &o.sync_name,
                    OpField::Out => &o.out_input,
                    _ => return None,
                };
                Some(f.value.clone())
            }
            TabId::View if self.view.focus == ViewFocus::Result => {
                let i = self.checkout_viewport.selected;
                match self.view.op {
                    ViewOperationKind::Checkout => {
                        self.checkout_snapshots.get(i).map(|s| s.host.clone())
                    }
                    ViewOperationKind::Log => self.view.log.get(i).map(|r| r.command.clone()),
                    ViewOperationKind::List => {
                        let list = self.view.list.as_ref()?;
                        match super::tabs::view_tab::list_entry_at_line(list, i)? {
                            ListEditTarget::Host(h) => list.hosts.get(h).map(|h| h.name.clone()),
                            ListEditTarget::Check(c) => {
                                list.checks.get(c).and_then(|c| c.name.clone())
                            }
                            ListEditTarget::Sync(s) => list
                                .syncs
                                .get(s)
                                .map(|s| s.name.clone().unwrap_or_else(|| s.id.clone())),
                        }
                    }
                }
            }
            TabId::View => None,
        }
    }

    /// True while an Operate / View text field is being typed into.
    fn text_input_active(&self) -> bool {
        let o = &self.operate;
        let v = &self.view;
        let fields: &[&InputField] = match self.active_tab {
            TabId::Operate => &[
                &o.run_command,
                &o.exec_script,
                &o.sync_adhoc_input,
                &o.sync_source_input,
                &o.cp_local,
                &o.cp_remote,
                &o.check_name,
                &o.sync_name,
                &o.out_input,
            ],
            TabId::View => &[&v.log_last_input, &v.log_since_input, &v.log_host_input],
            TabId::Config => &[],
        };
        fields.iter().any(|f| f.mode == InputMode::Active)
    }

    fn render_help_popup(&mut self, area: Rect, frame: &mut ratatui::Frame) {
        let body = match self.help_section {
            HelpSection::About => self.render_about_body(""),
            HelpSection::Help => self.render_help_body(),
        };
        let active_style = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        let inactive_style = Style::default();
        let (help_style, about_style) = match self.help_section {
            HelpSection::Help => (active_style, inactive_style),
            HelpSection::About => (inactive_style, active_style),
        };
        let title = Line::from(vec![
            Span::raw(" "),
            Span::styled("Help", help_style),
            Span::raw(" / "),
            Span::styled("About", about_style),
            Span::raw(" "),
        ]);
        let popup_area = content_aware_popup_rect(area, 60, 90, body.len(), 24);
        frame.render_widget(Clear, popup_area);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(self.theme.border_active))
            .title(title);
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let wrap_width = inner.width.max(1) as usize;
        let lines = wrap_text_to_lines(&body, wrap_width);
        let visible_h = inner.height as usize;
        self.help_vp.set_dims(lines.len(), visible_h);
        let scroll = self.help_vp.scroll_y;
        let p = Paragraph::new(lines)
            .scroll((scroll as u16, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
    }
}

/// Cycle the operation radio (→ forward, ← backward).
/// Split a comma-separated name input into trimmed, non-empty names.
fn comma_names(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// OSC 52 "set clipboard" sequence: the terminal copies `text` (base64).
fn osc52(text: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for c in text.as_bytes().chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                b64.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                b64.push('=');
            }
        }
    }
    format!("\x1b]52;c;{b64}\x07")
}

/// Join `items` then `tail` with spaces, dropping trailing `items` until the line fits
/// `width` display columns. `tail` (help/quit) is always kept (B80).
fn fit_hints(items: &[&str], tail: &[&str], width: usize) -> String {
    let tail = tail.join(" ");
    let mut n = items.len();
    loop {
        let mut parts = items[..n].to_vec();
        parts.push(&tail);
        let line = parts.join(" ");
        if n == 0 || unicode_width::UnicodeWidthStr::width(line.as_str()) <= width {
            return line;
        }
        n -= 1;
    }
}

/// Compute a popup rectangle that is content-aware: small enough to fit the
/// content, large enough to read, never exceeds `max_percent_y` of the screen.
///
/// `content_bytes` is the raw body length in bytes (a heuristic for line count
/// when exact wrap-width isn't known yet); `lower_bound_rows` is the minimum
/// popup inner height we want even for tiny content.
fn content_aware_popup_rect(
    area: Rect,
    percent_x: u16,
    max_percent_y: u16,
    content_bytes: usize,
    lower_bound_rows: u16,
) -> Rect {
    let max_rows = (area.height as u32 * max_percent_y as u32 / 100).max(1) as u16;
    let lower = lower_bound_rows.max(8);
    let upper = max_rows.max(lower);
    let percent_y = u16::try_from(upper as u32 * 100 / area.height.max(1) as u32)
        .unwrap_or(max_percent_y)
        .min(max_percent_y)
        .max(((lower as u32 * 100) / area.height.max(1) as u32) as u16);
    let _ = content_bytes;
    centered_rect(percent_x.min(100), percent_y.min(100), area)
}

/// Pre-wrap a body string into ratatui `Line`s for the given visible width.
/// Honours explicit `\n` line breaks; long lines wrap on word boundaries when
/// possible, else hard-wrap on character. Used by scrollable popups that need
/// to know the exact post-wrap line count up front (so the `Viewport` scroll
/// state clamps correctly).
fn wrap_text_to_lines(body: &str, width: usize) -> Vec<Line<'_>> {
    if width == 0 {
        return body.split('\n').map(Line::from).collect();
    }
    let mut out: Vec<Line> = Vec::new();
    for raw in body.split('\n') {
        if raw.is_empty() {
            out.push(Line::from(""));
            continue;
        }
        let chars: Vec<char> = raw.chars().collect();
        let hang = hanging_indent(&chars, width);
        let mut start = 0usize;
        let mut first = true;
        while start < chars.len() {
            // Continuation rows start at the description column (B81).
            let indent = if first { 0 } else { hang };
            let avail = width - indent;
            let end = (start + avail).min(chars.len());
            // Try to break on the last whitespace within [start, end).
            let mut break_at = end;
            if end < chars.len() {
                if let Some(ws) = chars[start..end].iter().rposition(|c| c.is_whitespace()) {
                    if ws > 0 {
                        break_at = start + ws;
                    }
                }
            }
            let chunk: String = std::iter::repeat_n(' ', indent)
                .chain(chars[start..break_at].iter().copied())
                .collect();
            out.push(Line::from(chunk));
            first = false;
            // Skip the whitespace we broke on, if any.
            start = break_at;
            while start < chars.len() && chars[start].is_whitespace() {
                start += 1;
            }
        }
    }
    out
}

/// Column where wrapped continuation rows of `chars` start: the description
/// column of a `  key   description` row (text after the first run of 2+
/// spaces), else the row's own indent. Capped at half the width.
fn hanging_indent(chars: &[char], width: usize) -> usize {
    let lead = chars.iter().take_while(|c| **c == ' ').count();
    let mut col = lead;
    let mut i = lead;
    while i + 1 < chars.len() {
        if chars[i] == ' ' && chars[i + 1] == ' ' {
            let mut j = i;
            while j < chars.len() && chars[j] == ' ' {
                j += 1;
            }
            if j < chars.len() {
                col = j;
            }
            break;
        }
        i += 1;
    }
    if col > width / 2 {
        col = lead.min(width / 2);
    }
    col
}

fn cycle_operation(op: OperationKind, forward: bool) -> OperationKind {
    let order = [
        OperationKind::Run,
        OperationKind::Exec,
        OperationKind::Sync,
        OperationKind::Cp,
        OperationKind::Check,
    ];
    let pos = order.iter().position(|o| *o == op).unwrap_or(0);
    let next = if forward {
        (pos + 1) % order.len()
    } else {
        (pos + order.len() - 1) % order.len()
    };
    order[next]
}

/// Cycle the target-mode radio (→ forward, ← backward).
fn cycle_target_mode(mode: TargetFilterMode, forward: bool) -> TargetFilterMode {
    let order = [
        TargetFilterMode::All,
        TargetFilterMode::Groups,
        TargetFilterMode::Hosts,
        TargetFilterMode::Shell,
    ];
    let pos = order.iter().position(|m| *m == mode).unwrap_or(0);
    let next = if forward {
        (pos + 1) % order.len()
    } else {
        (pos + order.len() - 1) % order.len()
    };
    order[next]
}

/// Build a `TargetMode` from the persisted filter state and current config.
/// Empty Groups/Hosts → falls back to All.
fn build_target_mode(filter: &TargetFilterState, _config: &AppConfig) -> TargetMode {
    match filter.mode {
        TargetFilterMode::All => TargetMode::All,
        // Empty Groups/Hosts resolve to *zero* targets, not All — silently
        // widening an empty group selection to every host is dangerous and
        // confusing. The mode also stays as the user set it.
        TargetFilterMode::Groups => TargetMode::Groups(filter.groups.clone()),
        TargetFilterMode::Hosts => TargetMode::Hosts(filter.hosts.clone()),
        TargetFilterMode::Shell => TargetMode::Shell(vec![filter.shell.to_shell_type()]),
    }
}

/// Resolve the matching host names for a TargetMode against a config.
fn resolve_target_names(
    mode: &TargetMode,
    config: &AppConfig,
    skip: &[String],
) -> anyhow::Result<Vec<String>> {
    // Same selection as the CLI (`commands::select_hosts`, B54); the TUI
    // shows an empty match as a status message instead of an error.
    Ok(crate::commands::select_hosts(config, mode, skip)
        .iter()
        .map(|h| h.name.clone())
        .collect())
}

/// Spawn a background task that listens for OS signals and pushes a unit into
/// the channel for each. The main loop drains this channel each iteration.
///
/// Unix: SIGHUP, SIGTERM, SIGINT.
/// Windows: Ctrl+C, Ctrl+Break and console close (`CTRL_CLOSE_EVENT`, B12).
fn spawn_signal_listener(tx: tokio::sync::mpsc::Sender<()>) {
    #[cfg(unix)]
    {
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sighup = match signal(SignalKind::hangup()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Failed to install SIGHUP handler: {e}");
                    return;
                }
            };
            let mut sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Failed to install SIGTERM handler: {e}");
                    return;
                }
            };
            let mut sigint = match signal(SignalKind::interrupt()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("Failed to install SIGINT handler: {e}");
                    return;
                }
            };
            loop {
                tokio::select! {
                    _ = sighup.recv() => { let _ = tx.send(()).await; }
                    _ = sigterm.recv() => { let _ = tx.send(()).await; }
                    _ = sigint.recv() => { let _ = tx.send(()).await; }
                }
            }
        });
    }
    #[cfg(windows)]
    {
        tokio::spawn(async move {
            use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
            // Closing the console window (CTRL_CLOSE_EVENT) gives the process
            // about 5 s before Windows kills it; tokio parks its handler thread
            // meanwhile, so quitting through the normal path restores the
            // terminal first (B12). Ctrl+Break behaves like Ctrl+C.
            let (mut c, mut brk, mut close) = match (ctrl_c(), ctrl_break(), ctrl_close()) {
                (Ok(c), Ok(brk), Ok(close)) => (c, brk, close),
                _ => {
                    tracing::warn!("Failed to install console control handlers");
                    return;
                }
            };
            loop {
                tokio::select! {
                    _ = c.recv() => { let _ = tx.send(()).await; }
                    _ = brk.recv() => { let _ = tx.send(()).await; }
                    _ = close.recv() => { let _ = tx.send(()).await; }
                }
            }
        });
    }
}

#[cfg(test)]
mod flush_tests {
    use super::flush_config_if_dirty;
    use crate::config::app as cfg_app;
    use crate::config::schema::AppConfig;
    use tempfile::NamedTempFile;

    #[test]
    fn flush_writes_when_dirty_and_clears_flag() {
        let mut config = AppConfig::default();
        config.settings.skipped_hosts = vec!["host-a".to_string(), "host-b".to_string()];
        // Use into_temp_path() to close the file handle: on Windows, save() uses
        // an atomic rename which fails with "Access denied" if the destination
        // file is still open.
        let tmp = NamedTempFile::new().expect("temp file").into_temp_path();
        let path = tmp.to_path_buf();

        let mut dirty = true;
        let disk = std::fs::read_to_string(&path).ok();
        flush_config_if_dirty(&mut dirty, &config, Some(&path), &disk);

        assert!(!dirty, "dirty flag must be cleared on successful save");
        let loaded = cfg_app::load(Some(&path))
            .expect("load")
            .expect("config should exist");
        assert_eq!(loaded.settings.skipped_hosts, vec!["host-a", "host-b"]);
    }

    #[test]
    fn flush_is_noop_when_not_dirty() {
        let config = AppConfig::default();
        let tmp = NamedTempFile::new().expect("temp file");
        let path = tmp.path().to_path_buf();
        std::fs::write(&path, b"# pre-existing\n").unwrap();
        let mtime_before = std::fs::metadata(&path).unwrap().modified().unwrap();

        let mut dirty = false;
        let disk = std::fs::read_to_string(&path).ok();
        flush_config_if_dirty(&mut dirty, &config, Some(&path), &disk);

        assert!(!dirty);
        let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            mtime_before, mtime_after,
            "file must not be touched when not dirty"
        );
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::{build_target_mode, resolve_target_names};
    use crate::config::schema::{AppConfig, HostEntry, ShellType};
    use crate::tui::state::persist::{TargetFilterMode, TargetFilterState};

    fn cfg_with_group(hosts: &[(&str, &[&str])]) -> AppConfig {
        let mut cfg = AppConfig::default();
        for (name, groups) in hosts {
            cfg.host.push(std::sync::Arc::new(HostEntry {
                name: name.to_string(),
                ssh_host: name.to_string(),
                shell: ShellType::Sh,
                groups: groups.iter().map(|s| s.to_string()).collect(),
                proxy_jump: None,
            }));
        }
        cfg
    }

    #[test]
    fn skip_subtracts_from_resolved_targets() {
        let cfg = cfg_with_group(&[("h1", &["g"]), ("h2", &["g"]), ("h3", &["g"])]);
        let filter = TargetFilterState {
            mode: TargetFilterMode::All,
            skip: vec!["h2".to_string()],
            ..Default::default()
        };
        let mode = build_target_mode(&filter, &cfg);
        let names = resolve_target_names(&mode, &cfg, &filter.skip).unwrap();
        assert_eq!(names, vec!["h1".to_string(), "h3".to_string()]);
    }
}

#[cfg(test)]
mod view_focus_tests {
    use super::{TargetFilterMode, ViewFocus, ViewOperationKind};

    #[test]
    fn checkout_list_have_common_zone_stops() {
        // Checkout All mode: OpSelector → TargetMode → Skip → CombinedToggle → Result.
        let stops = ViewFocus::stops(ViewOperationKind::Checkout, TargetFilterMode::All);
        assert_eq!(
            stops,
            vec![
                ViewFocus::OpSelector,
                ViewFocus::TargetMode,
                ViewFocus::Skip,
                ViewFocus::CombinedToggle,
                ViewFocus::Result,
            ]
        );

        // List Groups mode adds Members but no CombinedToggle.
        let stops = ViewFocus::stops(ViewOperationKind::List, TargetFilterMode::Groups);
        assert_eq!(
            stops,
            vec![
                ViewFocus::OpSelector,
                ViewFocus::TargetMode,
                ViewFocus::TargetMembers,
                ViewFocus::Skip,
                ViewFocus::Result,
            ]
        );
    }

    #[test]
    fn log_has_seven_stops_with_five_specifics() {
        let stops = ViewFocus::stops(ViewOperationKind::Log, TargetFilterMode::All);
        assert_eq!(stops.len(), 7);
        assert_eq!(stops[0], ViewFocus::OpSelector);
        for i in 0..5 {
            assert_eq!(stops[i + 1], ViewFocus::Specific(i));
        }
        assert_eq!(stops[6], ViewFocus::Result);
    }
}

#[cfg(test)]
mod help_scroll_tests {
    use super::{content_aware_popup_rect, wrap_text_to_lines, Viewport};
    use ratatui::layout::Rect;

    /// B81: wrapped help rows continue under the description column.
    #[test]
    fn wrap_text_hangs_continuation_under_description() {
        let lines = wrap_text_to_lines("  Del         Clear the focused optional field now", 30);
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(
            text,
            [
                "  Del         Clear the",
                "              focused",
                "              optional field",
                "              now"
            ]
        );
    }

    #[test]
    fn wrap_text_breaks_long_lines_at_word_boundaries() {
        let body = "Hello world this is a long line that should wrap";
        let lines = wrap_text_to_lines(body, 12);
        assert!(lines.len() > 1, "long line must wrap");
        for line in &lines {
            assert!(line.width() <= 12, "each wrapped line must fit width");
        }
    }

    #[test]
    fn wrap_text_preserves_explicit_newlines() {
        let body = "first line\nsecond line\nthird";
        let lines = wrap_text_to_lines(body, 80);
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn wrap_text_empty_input_yields_single_empty_line() {
        let lines = wrap_text_to_lines("", 80);
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn content_aware_popup_caps_at_max_percent_y() {
        let area = Rect::new(0, 0, 80, 24);
        let r = content_aware_popup_rect(area, 60, 80, 1000, 24);
        // 80% of 24 = 19.2 → 19; never larger than area
        assert!(r.height <= area.height);
        assert!(r.height >= 8, "popup should keep at least its lower bound");
    }

    #[test]
    fn content_aware_popup_lower_bound_enforced_on_tall_screen() {
        let area = Rect::new(0, 0, 200, 100);
        let r = content_aware_popup_rect(area, 60, 90, 50, 24);
        // For small content the popup should still be at least lower_bound_rows tall.
        assert!(r.height >= 8);
    }

    /// E1 spec verify: "construct a Help popup with content longer than the
    /// viewport and assert the scroll state advances on `Down` key and clamps
    /// at the bottom."
    #[test]
    fn help_popup_scroll_advances_and_clamps() {
        let mut vp = Viewport::new();
        // 62 lines of help body, 16 visible rows (24-row terminal after
        // borders + status bar) — matches audit §1 P11 HIGH reproduction.
        vp.set_dims(62, 16);
        assert_eq!(vp.scroll_y, 0);

        // Press Down: selected advances, scroll follows per Viewport invariant.
        for _ in 0..30 {
            vp.move_down();
        }
        assert!(
            vp.scroll_y > 0,
            "scroll must advance after repeated Down presses"
        );

        // Press End: jump to bottom.
        vp.end();
        let max_scroll = vp.item_count.saturating_sub(vp.visible_height);
        assert_eq!(
            vp.scroll_y, max_scroll,
            "End must clamp scroll at the bottom"
        );

        // Further Down at the bottom is a no-op (cursor cannot advance).
        let scroll_before = vp.scroll_y;
        vp.move_down();
        assert_eq!(
            vp.scroll_y, scroll_before,
            "scroll must not exceed the bottom"
        );

        // Press Home: scroll returns to top.
        vp.home();
        assert_eq!(vp.scroll_y, 0, "Home must reset scroll to top");
    }

    #[test]
    fn help_popup_page_keys_advance_by_visible_height() {
        let mut vp = Viewport::new();
        vp.set_dims(100, 10);
        vp.page_down();
        assert_eq!(vp.scroll_y, 10, "PageDown should advance by visible_height");
        vp.page_up();
        assert_eq!(vp.scroll_y, 0, "PageUp should retreat by visible_height");
    }
}

#[cfg(test)]
mod info_section_tests {
    use super::InfoSection;

    #[test]
    fn info_section_cycle_is_three_way() {
        // E2 spec verify: "section-switching state machine".
        // Tab cycles TabInfo → About → Help → TabInfo.
        let s = InfoSection::TabInfo;
        assert_eq!(s.next(), InfoSection::About);
        assert_eq!(s.next().next(), InfoSection::Help);
        assert_eq!(s.next().next().next(), InfoSection::TabInfo);
    }

    #[test]
    fn info_section_default_is_tab_info() {
        // `i` opens on TabInfo (the legacy per-tab help) so the original
        // user flow is preserved.
        assert_eq!(InfoSection::default(), InfoSection::TabInfo);
    }
    #[test]
    fn help_and_tab_info_do_not_document_unhandled_f_filter_key() {
        let app = super::navbar_focus_tests::minimal_app();
        let help = app.render_help_body();
        assert!(!help.contains("  f           Open Target Filter popup"));
        assert!(!help.contains("  f           Open Filter popup"));

        let mut app_operate = app;
        app_operate.active_tab = crate::tui::tabs::TabId::Operate;
        let tab_info = app_operate.render_tab_info_body();
        assert!(!tab_info.contains("Use `f` to change the target filter"));
    }
}

#[cfg(test)]
mod checkout_reload_tests {
    use super::*;
    use crate::config::schema::{AppConfig, HostEntry};
    use std::sync::Arc;

    #[test]
    fn checkout_reload_keeps_db_stale_on_fetch_error() {
        let dir = tempfile::tempdir().unwrap();
        // Open and migrate DB first, then corrupt the table so open() succeeds
        // but fetch_latest_snapshots fails.
        {
            let conn = crate::state::db::open(Some(dir.path())).unwrap();
            conn.execute_batch("DROP TABLE check_snapshots;").unwrap();
        }

        let mut config = AppConfig::default();
        config.settings.state_dir = Some(dir.path().to_path_buf());
        config
            .host
            .push(Arc::new(HostEntry::placeholder("h1", "h1")));
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::state::db::migrate_for_test(&conn);
        let ctx = crate::commands::Context {
            cancel: Default::default(),
            config: Arc::new(config),
            config_path: None,
            db: crate::state::db::DbHandle::new(conn),
            timeout: 30,
            mode: crate::commands::TargetMode::All,
            serial: false,
            skip: vec![],
            auth_sender: None,
        };

        let mut app =
            App::from_context_with_state_path(&ctx, None, dir.path().join("tui_state.toml"));
        app.db_stale = true;
        app.maybe_reload_checkout();
        assert!(
            app.db_stale,
            "db_stale must stay set when snapshot fetch fails"
        );

        // Now restore table schema and re-run: db_stale should clear
        {
            let conn = rusqlite::Connection::open(dir.path().join("sshi.db")).unwrap();
            conn.execute_batch(include_str!("../state/migrations/001_init.sql"))
                .unwrap();
        }
        app.maybe_reload_checkout();
        assert!(
            !app.db_stale,
            "db_stale should clear when snapshot fetch succeeds"
        );
    }
}

#[cfg(test)]
mod navbar_focus_tests {
    use super::*;
    use crate::commands::{Context, TargetMode};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::Arc;

    static TEST_DIR: std::sync::LazyLock<tempfile::TempDir> =
        std::sync::LazyLock::new(|| tempfile::tempdir().expect("test tempdir"));
    static TEST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub(super) fn minimal_app() -> App {
        let id = TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A folder per app: tests that share one race to create its database (B121).
        let state_dir = TEST_DIR.path().join(id.to_string());
        std::fs::create_dir(&state_dir).unwrap();
        minimal_app_with_state_path(state_dir.join("tui_state.toml"))
    }

    fn minimal_app_with_state_path(state_file_path: std::path::PathBuf) -> App {
        let mut config = crate::config::schema::AppConfig::default();
        if let Some(parent) = state_file_path.parent() {
            config.settings.state_dir = Some(parent.to_path_buf());
        }
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::state::db::migrate_for_test(&conn); // never the real per-user state DB
        let ctx = Context {
            cancel: Default::default(),
            config: Arc::new(config),
            config_path: None,
            db: crate::state::db::DbHandle::new(conn),
            timeout: 30,
            mode: TargetMode::All,
            serial: false,
            skip: vec![],
            auth_sender: None,
        };
        App::from_context_with_state_path(&ctx, None, state_file_path)
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
            .unwrap();
    }

    /// B90: a file changed outside the TUI is not overwritten; `R` takes it,
    /// and a typo found on reload keeps saves refused.
    #[test]
    fn save_refuses_a_changed_file_until_reload() {
        let mut app = minimal_app();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[settings]\ndefault_timeout = 7\n").unwrap();
        app.config_path = Some(path.clone());
        app.reload_config_from_disk(&path);
        app.active_tab = TabId::Config;

        let external =
            "[settings]\ndefault_timeout = 8\n\n[[host]]\nname = \"b\"\nssh_host = \"b\"\nshell = \"sh\"\n";
        std::fs::write(&path, external).unwrap();
        app.config_tab.config_dirty = true;
        app.save_config();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
        assert_eq!(app.error.as_deref(), Some(CONFLICT_MSG));

        press(&mut app, KeyCode::Char('R'));
        assert_eq!(app.config.host.len(), 1);
        assert_eq!(app.target_filter.timeout, 8);
        assert!(app.error.is_none() && !app.config_tab.config_dirty);

        std::fs::write(&path, "[[host]\n").unwrap();
        press(&mut app, KeyCode::Char('R'));
        app.save_config();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[[host]\n");
    }

    /// B109: pasted newlines never act as keys, outside a text input nothing does.
    #[test]
    fn paste_only_reaches_a_text_input() {
        let mut app = minimal_app();
        app.active_tab = TabId::Operate;
        assert!(!app.handle_event(Event::Paste("q".into())).unwrap());
        app.operate.focus = OpField::Command;
        app.operate.run_command.activate();
        app.handle_event(Event::Paste("a\nq".into())).unwrap();
        assert_eq!(app.operate.run_command.value, "");
        app.handle_event(Event::Paste("echo q\n".into())).unwrap();
        assert_eq!(app.operate.run_command.value, "echo q");
        assert_eq!(app.operate.run_command.mode, InputMode::Active);
    }

    /// B109: a failing Log query says so instead of showing no entries.
    #[test]
    fn log_query_error_is_shown() {
        let mut app = minimal_app();
        app.view.op = super::super::state::persist::ViewOperationKind::Log;
        app.view.log_since_input = crate::tui::components::input_field::InputField::new("zzz");
        app.refresh_view();
        assert!(app
            .error
            .as_deref()
            .unwrap()
            .starts_with("View query failed"));
        app.view.log_since_input = crate::tui::components::input_field::InputField::new("");
        app.refresh_view();
        assert!(app.error.is_none());
    }

    /// B109: an unchosen timeout follows `default_timeout`.
    #[test]
    fn legacy_saved_30_follows_default_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("tui_state.toml");
        std::fs::write(&state, "[target_filter]\ntimeout = 30\n").unwrap();
        let app = minimal_app_with_state_path(state.clone());
        assert_eq!(app.target_filter.timeout_override, 0);
        std::fs::write(&state, "[target_filter]\ntimeout = 45\n").unwrap();
        let app = minimal_app_with_state_path(state);
        assert_eq!(app.target_filter.timeout_override, 45);
    }

    fn test_host(name: &str, group: &str) -> Arc<crate::config::schema::HostEntry> {
        let mut h = crate::config::schema::HostEntry::placeholder(name, name);
        h.groups = vec![group.to_string()];
        Arc::new(h)
    }

    /// B108: `e` on a filtered List row opens that row's host, not the host at
    /// the same position in the full config; a host that is gone opens nothing.
    #[test]
    fn e_on_filtered_list_opens_the_rows_host() {
        use crate::tui::tabs::config_tab::SidebarItem;
        let mut app = minimal_app();
        let mut cfg = (*app.config).clone();
        cfg.host = vec![test_host("web1", "g1"), test_host("web2", "g2")];
        app.config = Arc::new(cfg);
        app.target_filter.mode = TargetFilterMode::Groups;
        app.target_filter.groups = vec!["g2".to_string()];
        app.view.op = ViewOperationKind::List;
        app.refresh_view();
        app.active_tab = TabId::View;
        app.view.focus = ViewFocus::Result;
        app.checkout_viewport.selected = 3; // title, header, separator, web2
        let e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        app.handle_key(e).unwrap();
        assert_eq!(app.active_tab, TabId::Config);
        assert_eq!(
            app.config_tab.items[app.config_tab.sidebar_vp.selected],
            SidebarItem::Host(1)
        );

        app.config_tab.entry_form = None;
        app.active_tab = TabId::View;
        app.checkout_viewport.selected = 3;
        Arc::make_mut(&mut app.config).host.pop();
        app.handle_key(e).unwrap();
        assert_eq!(
            app.active_tab,
            TabId::View,
            "web2 is no longer in the config"
        );
    }

    /// B120: checks and syncs do not depend on the target filter, so List keeps
    /// them when no host matches, and `e` still opens them.
    #[test]
    fn list_keeps_checks_when_no_host_matches() {
        use crate::tui::tabs::config_tab::SidebarItem;
        let mut app = minimal_app();
        Arc::make_mut(&mut app.config)
            .host
            .push(test_host("web1", "g1"));
        app.target_filter.mode = TargetFilterMode::Groups;
        app.view.op = ViewOperationKind::List;
        app.refresh_view();
        let list = app.view.list.as_ref().unwrap();
        assert!(list.hosts.is_empty());
        assert_eq!(list.checks.len(), 1);

        app.active_tab = TabId::View;
        app.view.focus = ViewFocus::Result;
        app.checkout_viewport.selected = 5; // three host lines, blank, title, check
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.config_tab.items[app.config_tab.sidebar_vp.selected],
            SidebarItem::Check(0)
        );
    }

    /// B108: View shows a host and a probe added to the config without a restart.
    #[test]
    fn saving_the_config_refreshes_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = minimal_app();
        app.config_path = Some(dir.path().join("config.toml"));
        app.active_tab = TabId::View;
        app.refresh_view();
        assert!(!app.view.dirty && app.checkout_snapshots.is_empty());

        let cfg = Arc::make_mut(&mut app.config);
        cfg.host.push(test_host("web3", "g"));
        cfg.check[0].enabled = vec!["online".into(), "cpu_load".into()];
        app.save_config();
        assert!(app.view.dirty);
        app.refresh_view();
        assert_eq!(app.checkout_snapshots.len(), 1);
        assert_eq!(app.checkout_columns.metrics, ["cpu_load"]);
    }

    /// B99: a report path that cannot be written stops the operation from starting.
    #[tokio::test]
    async fn bad_report_path_does_not_start_the_operation() {
        let mut app = minimal_app();
        let mut cfg = (*app.config).clone();
        cfg.host
            .push(Arc::new(crate::config::schema::HostEntry::placeholder(
                "dead",
                "127.0.0.1:1",
            )));
        app.config = Arc::new(cfg);
        app.operate.run_command.value = "true".to_string();
        app.operate.out_input.value = "r.csv".to_string();
        assert!(app.execute_run());
        assert!(app.running_op.is_none());
        assert!(app.error.as_deref().unwrap_or_default().contains("'.csv'"));

        app.operate.out_input.value.clear();
        app.execute_run();
        assert!(app.running_op.is_some(), "an empty field still runs");
    }

    /// B82: the overlay stack drives both drawing and keys — the topmost
    /// overlay takes the key and the ones below stay open.
    #[test]
    fn top_overlay_takes_keys() {
        let mut app = minimal_app();
        app.log_overlay_open = true;
        app.help_open = true;
        assert_eq!(app.overlays(), [Overlay::Log, Overlay::Help]);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.overlays(), [Overlay::Log]);
    }

    /// B82: hints follow whatever has the keys — top overlay, else the tab.
    #[test]
    fn status_hints_follow_top_overlay() {
        let mut app = minimal_app();
        app.active_tab = TabId::Operate;
        assert_eq!(app.status_hints().1, ["?:Help", "q:Quit"]);
        app.help_open = true;
        assert!(app.status_hints().0.contains(&"Esc/?:Close"));
        app.log_overlay_open = true; // below Help: Help still on top
        assert!(app.status_hints().0.contains(&"Esc/?:Close"));
        app.help_open = false;
        assert!(app.status_hints().0.contains(&"Esc/L:Close"));
    }

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// B82 K1: Tab switches tabs; Esc and ↑ stop at the tab's first field
    /// (no tab-bar focus layer, no wrap).
    #[test]
    fn tab_switches_tabs_esc_goes_to_first_field() {
        let mut app = minimal_app();
        app.active_tab = TabId::Operate;
        app.operate.focus = OpField::Timeout;
        app.handle_key(k(KeyCode::Esc)).unwrap();
        assert_eq!(app.operate.focus, OpField::OpRadio);
        app.handle_key(k(KeyCode::Esc)).unwrap();
        app.handle_key(k(KeyCode::Up)).unwrap();
        assert_eq!(app.operate.focus, OpField::OpRadio);
        assert_eq!(app.active_tab, TabId::Operate);
        app.handle_key(k(KeyCode::Tab)).unwrap();
        assert_eq!(app.active_tab, TabId::View);
        app.handle_key(k(KeyCode::BackTab)).unwrap();
        assert_eq!(app.active_tab, TabId::Operate);
    }

    /// B82 K2–K4: `e` never runs; Ctrl+R on all hosts without dry-run asks
    /// first and only `y` would run; `D` / `S` toggle dry-run / serial.
    #[test]
    fn operate_run_keys_and_broad_confirm() {
        let mut app = minimal_app();
        app.active_tab = TabId::Operate;
        app.operate.operation = OperationKind::Exec;
        app.target_filter.mode = TargetFilterMode::All;
        app.operate.dry_run = false;
        app.operate.focus = OpField::Execute;
        app.handle_key(k(KeyCode::Char('e'))).unwrap();
        assert!(app.run_confirm.is_none() && app.running_op.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .unwrap();
        assert_eq!(app.overlays().last(), Some(&Overlay::RunConfirm));
        app.handle_key(k(KeyCode::Enter)).unwrap(); // Enter does not confirm
        assert!(app.run_confirm.is_some());
        app.handle_key(k(KeyCode::Char('n'))).unwrap();
        assert!(app.run_confirm.is_none() && app.running_op.is_none());
        let serial = app.target_filter.serial;
        app.handle_key(k(KeyCode::Char('D'))).unwrap();
        app.handle_key(k(KeyCode::Char('S'))).unwrap();
        assert!(app.operate.dry_run);
        assert_eq!(app.target_filter.serial, !serial);
    }

    /// B82 K5: `y` queues the focused value as an OSC 52 clipboard write.
    #[test]
    fn y_copies_focused_value() {
        assert_eq!(super::osc52("hi"), "\x1b]52;c;aGk=\x07");
        assert_eq!(super::osc52("abc"), "\x1b]52;c;YWJj\x07");
        let mut app = minimal_app();
        app.active_tab = TabId::Operate;
        app.operate.focus = OpField::Command;
        app.operate.run_command.value = "uptime".into();
        app.handle_key(k(KeyCode::Char('y'))).unwrap();
        assert_eq!(app.pending_clipboard.as_deref(), Some("uptime"));
        assert_eq!(app.notice.as_deref(), Some("Copied: uptime"));
        app.operate.focus = OpField::Timeout;
        app.handle_key(k(KeyCode::Char('y'))).unwrap();
        assert_eq!(app.notice.as_deref(), Some("Nothing to copy here"));
    }

    fn draw(app: &mut App) {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        t.draw(|f| app.render(f.area(), f)).unwrap();
    }

    /// Redraw, then send `kind` at the first cell of the rect recorded for `hit`.
    fn mouse(app: &mut App, hit: Hit, kind: MouseEventKind) {
        draw(app);
        let r = app
            .hits
            .rect_of(hit)
            .unwrap_or_else(|| panic!("{hit:?} not on screen"));
        app.handle_event(Event::Mouse(MouseEvent {
            kind,
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }))
        .unwrap();
    }

    fn click(app: &mut App, hit: Hit) {
        mouse(app, hit, MouseEventKind::Down(MouseButton::Left));
    }

    /// B83: tabs, radios, checkboxes and Execute are clickable; a broad run
    /// still asks first, and its buttons click; clicks under a popup are dead.
    #[test]
    fn mouse_clicks_operate_controls_and_confirm() {
        let mut app = minimal_app();
        click(&mut app, Hit::Tab(TabId::Operate));
        assert_eq!(app.active_tab, TabId::Operate);
        app.operate.operation = OperationKind::Run;
        app.target_filter.mode = TargetFilterMode::All;
        app.operate.dry_run = false;
        click(&mut app, Hit::OpCycle(OpField::OpRadio, 1)); // run → exec
        assert_eq!(app.operate.operation, OperationKind::Exec);
        assert_eq!(app.operate.focus, OpField::OpRadio);
        click(&mut app, Hit::Op(OpField::DryRun));
        assert!(app.operate.dry_run);
        click(&mut app, Hit::Op(OpField::DryRun));
        assert!(!app.operate.dry_run);
        click(&mut app, Hit::Op(OpField::Execute));
        assert_eq!(app.overlays().last(), Some(&Overlay::RunConfirm));
        draw(&mut app);
        let tab = app.hits.rect_of(Hit::Tab(TabId::View)).unwrap();
        assert_eq!(app.hits.at(tab.x, tab.y), None, "popup blocks the base");
        click(&mut app, Hit::Key(KeyCode::Char('n')));
        assert!(app.run_confirm.is_none() && app.running_op.is_none());
        click(&mut app, Hit::Tab(TabId::View));
        assert_eq!(app.active_tab, TabId::View);
        click(&mut app, Hit::ViewCycle(ViewFocus::OpSelector, 2));
        assert_eq!(app.view.op, ViewOperationKind::Log);
    }

    /// B83: Config sidebar rows select on click and open on a second click;
    /// the wheel moves the list under the pointer.
    #[test]
    fn mouse_selects_config_rows_and_wheel_scrolls() {
        let mut app = minimal_app();
        app.active_tab = TabId::Config;
        app.config_tab.zone = ConfigZone::FieldTable;
        click(&mut app, Hit::Row(List::ConfigSidebar, 1));
        assert_eq!(app.config_tab.zone, ConfigZone::Sidebar);
        assert_eq!(app.config_tab.sidebar_vp.selected, 1);
        mouse(
            &mut app,
            Hit::Row(List::ConfigSidebar, 1),
            MouseEventKind::ScrollDown,
        );
        assert_eq!(app.config_tab.sidebar_vp.selected, 2);
        mouse(
            &mut app,
            Hit::Row(List::ConfigSidebar, 2),
            MouseEventKind::ScrollUp,
        );
        assert_eq!(app.config_tab.sidebar_vp.selected, 1);
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .unwrap();
        }
    }

    /// Config tab with hosts `alpha`/`bravo` and an inline edit open on
    /// `alpha`'s field `field` (0 = name, 1 = ssh_host).
    fn app_editing_alpha(field: usize) -> App {
        use crate::config::schema::HostEntry;
        let mut app = minimal_app();
        let mut cfg = (*app.config).clone();
        cfg.host = ["alpha", "bravo"]
            .map(|n| Arc::new(HostEntry::placeholder(n, n)))
            .to_vec();
        app.config = Arc::new(cfg);
        // Leaving the tab saves; never to the real config.
        let id = TEST_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        app.config_path = Some(TEST_DIR.path().join(format!("config_{id}.toml")));
        app.active_tab = TabId::Config;
        app.config_tab.reload(&app.config, None);
        click(&mut app, Hit::Row(List::ConfigSidebar, 2));
        click(&mut app, Hit::Row(List::ConfigFields, field));
        click(&mut app, Hit::Row(List::ConfigFields, field));
        assert!(app.config_tab.editing_field.is_some());
        app
    }

    /// B89: a click during an inline edit commits to the entry being edited,
    /// then acts; it never writes to the clicked entry or types into the field.
    #[test]
    fn click_during_inline_edit_commits_to_the_edited_entry() {
        let mut app = app_editing_alpha(1);
        type_text(&mut app, "X");
        click(&mut app, Hit::Row(List::ConfigSidebar, 3));
        assert!(app.config_tab.editing_field.is_none());
        assert_eq!(app.config_tab.sidebar_vp.selected, 3);
        assert_eq!(app.config.host[0].ssh_host, "alphaX");
        assert_eq!(app.config.host[1].ssh_host, "bravo");

        let mut app = app_editing_alpha(1);
        type_text(&mut app, "X");
        click(&mut app, Hit::Tab(TabId::Operate));
        assert_eq!(app.config.host[0].ssh_host, "alphaX");
        assert!(app.config_tab.editing_field.is_none());
    }

    /// B89: a rejected value keeps the edit open and drops the click.
    #[test]
    fn click_during_invalid_inline_edit_keeps_editing() {
        let mut app = minimal_app();
        app.active_tab = TabId::Config;
        let before = app.config.settings.default_timeout;
        click(&mut app, Hit::Row(List::ConfigSidebar, 0));
        click(&mut app, Hit::Row(List::ConfigFields, 0));
        click(&mut app, Hit::Row(List::ConfigFields, 0));
        type_text(&mut app, "x");
        click(&mut app, Hit::Row(List::ConfigSidebar, 1));
        assert!(app.config_tab.editing_field.is_some());
        assert_eq!(app.config_tab.sidebar_vp.selected, 0);
        assert_eq!(app.config.settings.default_timeout, before);
    }

    /// B89: the entry form's text field and its group picker commit first too.
    /// A new group re-sorts the picker, so that click toggles nothing.
    #[test]
    fn click_during_entry_form_text_input_commits_it() {
        let mut app = app_editing_alpha(1);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .unwrap();
        type_text(&mut app, "a");
        click(&mut app, Hit::Row(List::FormFields, 0));
        type_text(&mut app, "zz");
        click(&mut app, Hit::Row(List::FormFields, 1));
        let form = app.config_tab.entry_form.as_ref().unwrap();
        assert_eq!(form.active_input, None);
        assert_eq!(form.fields[0].display_value, "zz");
        assert_eq!(form.field_vp.selected, 1);

        click(&mut app, Hit::Row(List::FormFields, 3));
        click(&mut app, Hit::Row(List::FormFields, 3));
        let picker = |app: &App| {
            let form = app.config_tab.entry_form.as_ref().unwrap();
            let p = form.group_picker.as_ref().unwrap();
            (p.available.clone(), p.checked.clone(), p.add_input_active)
        };
        type_text(&mut app, "am");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(picker(&app).0.len(), 1);
        type_text(&mut app, "ab");
        click(&mut app, Hit::Row(List::FormPicker, 0));
        let (available, checked, adding) = picker(&app);
        assert_eq!(available[0], "b");
        assert_eq!((checked, adding), (vec![true, true], false));
    }

    /// B47: `e` on a sync row of View → List opens that entry's edit form,
    /// also when the config has no `[[check]]` entries.
    #[test]
    fn e_on_list_sync_row_edits_it_without_checks() {
        use crate::config::schema::{HostEntry, SyncEntry};
        let mut app = minimal_app();
        let mut cfg = (*app.config).clone();
        cfg.check.clear();
        cfg.host.push(Arc::new(HostEntry::placeholder("h1", "h1")));
        let sync: SyncEntry = serde_json::from_value(serde_json::json!({
            "name": "s", "paths": ["~/f"]
        }))
        .unwrap();
        cfg.sync.push(sync.clone());
        app.config = Arc::new(cfg);
        app.view.list = Some(crate::commands::list::ListData {
            hosts: vec![(*app.config.host[0]).clone()],
            checks: vec![],
            syncs: vec![sync],
        });
        app.active_tab = TabId::View;
        app.view.op = ViewOperationKind::List;
        app.view.focus = ViewFocus::Result;
        // hosts title/header/separator, h1 (3), blank, checks title, "(none)",
        // blank, syncs title, sync[0] (9)
        app.checkout_viewport.selected = 9;
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.active_tab,
            TabId::Config,
            "`e` should open the sync form"
        );
    }

    /// B50: `render` performs no data load — a dirty View stays dirty until
    /// the event loop refreshes it.
    #[test]
    fn render_does_not_refresh_view() {
        let mut app = minimal_app();
        app.active_tab = TabId::View;
        app.view.dirty = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| app.render(f.area(), f)).unwrap();
        assert!(app.view.dirty, "render must not load view data");
    }

    /// B50: state changes schedule one debounced write instead of writing now.
    #[test]
    fn save_state_is_debounced() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut app = minimal_app();
            let _ = std::fs::remove_file(&app.state_file_path);
            app.save_state();
            assert!(app.state_save_due.is_some());
            assert!(
                !app.state_file_path.exists(),
                "no write before the debounce"
            );
            app.write_state();
            assert!(app.state_file_path.exists());
        });
    }

    /// B50: the results popup is built once when the report arrives.
    #[test]
    fn results_view_built_on_arrival() {
        use crate::commands::report::{CheckReport, CommandReport};
        let mut app = minimal_app();
        let report = CommandReport::Check(CheckReport {
            executed_at: "2026-09-25T00:00:00Z".into(),
            enabled_metrics: vec![],
            targets: vec![],
            hosts: vec![],
        });
        app.handle_tui_event(TuiEvent::OperationFinished(report));
        let view = app.completed_view.as_ref().expect("view cached");
        assert!(view.title.contains("Results"));
        assert!(!view.lines.is_empty());
    }

    /// B50: the target count is memoized per (config, filter).
    #[test]
    fn target_count_memoized_until_filter_changes() {
        let mut app = minimal_app();
        let n = app.target_count();
        assert!(app.target_count_memo.borrow().is_some());
        assert_eq!(app.target_count(), n);
        app.target_filter.skip.push("nobody".into());
        let _ = app.target_count();
        let memo = app.target_count_memo.borrow();
        assert_eq!(memo.as_ref().unwrap().1.skip, vec!["nobody".to_string()]);
    }

    #[test]
    fn app_from_context_with_state_path_uses_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("custom_state.toml");
        let app = minimal_app_with_state_path(state_path.clone());
        assert_eq!(app.state_file_path, state_path);
    }

    fn question_mark_key() -> KeyEvent {
        // `?` is Shift+/ on most keyboards; the dispatcher matches on the
        // resulting Char('?') and ignores modifiers.
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT)
    }

    /// `?` opens Help from the default focus state.
    #[test]
    fn question_mark_opens_help_from_default_focus() {
        let mut app = minimal_app();
        assert!(!app.help_open);
        app.handle_key(question_mark_key()).unwrap();
        assert!(app.help_open, "`?` should open Help from default focus");
    }

    #[test]
    fn i_opens_info_popup() {
        let mut app = minimal_app();
        assert!(!app.info_open);
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.info_open, "`i` should open Info");
        assert_eq!(
            app.info_section,
            super::InfoSection::TabInfo,
            "first open should land on TabInfo section"
        );
    }

    #[test]
    fn i_cycles_info_section_when_already_open() {
        let mut app = minimal_app();
        app.info_open = true;
        app.info_section = super::InfoSection::TabInfo;
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.info_open, "`i` on an open Info popup must not close it");
        assert_eq!(
            app.info_section,
            super::InfoSection::About,
            "`i` on an open Info popup should advance the section"
        );
    }

    #[test]
    fn capital_l_toggles_log_overlay() {
        let mut app = minimal_app();
        assert!(!app.log_overlay_open);
        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(app.log_overlay_open, "`L` should open Log overlay");
        app.handle_key(KeyEvent::new(KeyCode::Char('L'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(
            !app.log_overlay_open,
            "`L` pressed again should close Log overlay"
        );
    }
}

#[cfg(test)]
mod help_section_tests {
    use super::HelpSection;

    #[test]
    fn help_section_cycle_is_two_way() {
        // Mirror of info_section_tests: Tab cycles Help → About → Help.
        let s = HelpSection::Help;
        assert_eq!(s.next(), HelpSection::About);
        assert_eq!(s.next().next(), HelpSection::Help);
    }

    #[test]
    fn help_section_default_is_help() {
        // `?` opens on Help (the keybindings body) so the original user
        // flow is preserved.
        assert_eq!(HelpSection::default(), HelpSection::Help);
    }
}

#[cfg(test)]
mod g4_send_futures {
    use crate::commands::Context;

    // Compile-time regression: the five TUI operation launch sites
    // (`execute_check` / `_run` / `_exec` / `_cp` / `_sync`) hand their
    // future to `tokio::spawn`, which requires `Send`. Phase B made
    // `Context` `Send + Sync` (via `Arc<Mutex<Connection>>`); G1 wrapped
    // `HostEntry` in `Arc`; G2 wrapped `AppConfig` in `Arc`. If any of
    // those regress, this test stops compiling — surfacing the same
    // `Send` failure that motivated the (now-removed) dedicated-OS-thread
    // workaround at app.rs:1194-1247 + 4 similar sites.
    #[test]
    fn context_is_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<Context>();
        assert_sync::<Context>();
    }
}

#[cfg(test)]
mod tests {
    use super::fit_hints;

    /// B80: at 80 columns the help/quit tail survives; extra items drop from the right.
    #[test]
    fn fit_hints_keeps_tail() {
        let items = [
            "↑↓:Fields",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "b",
        ];
        assert_eq!(
            fit_hints(&items[..1], &["?:Help", "q:Quit"], 80),
            "↑↓:Fields ?:Help q:Quit"
        );
        assert_eq!(
            fit_hints(&items, &["?:Help", "q:Quit"], 30),
            "↑↓:Fields ?:Help q:Quit"
        );
        assert_eq!(fit_hints(&items, &["?:Help"], 3), "?:Help");
    }
}
