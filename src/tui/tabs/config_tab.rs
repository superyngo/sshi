//! Config tab — 3-level browser (section → entry → field) + inline editing.
//!
//! Phase 4: read-only browsing + external editor.
//! Phase 7: Case A inline scalar edit, Case B entry forms, toml_edit write-back,
//! `S` save, `a`/`d` add/delete, Vec sub-editors, dirty guard.

use std::sync::Arc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::config::schema::{
    generate_entry_id, AppConfig, CheckEntry, HostEntry, ShellType, SyncEntry,
};

use super::super::components::hitmap::{Hit, HitMap, List};
use super::super::components::input_field::{InputField, InputMode};
use super::super::components::popup::{content_rect, fixed_centered_rect};
use super::super::components::shared;
use super::super::components::viewport::Viewport;
use super::super::theme::Theme;
mod entry_form;
mod list_editor;

pub use entry_form::{EntryFormKind, EntryFormState};
use list_editor::*;
pub use list_editor::{DirectEdit, GroupPickerState, VecEditorState};

use super::config_schema::{
    apply_check, apply_host, apply_settings, apply_sync, check_fields, host_fields,
    parse_bracket_list, settings_fields, sync_fields, FieldDescriptor, FieldKind,
    CHECK_ENABLED_OPTIONS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigZone {
    Sidebar,
    FieldTable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarItem {
    SectionSettings,
    SectionHosts,
    Host(usize),
    SectionChecks,
    Check(usize),
    SectionSyncs,
    Sync(usize),
}

/// Collapse state for the three child-bearing sidebar sections. When a section
/// is collapsed, `build_sidebar_items` omits its child entries. Settings has no
/// children, so it is never collapsible.
#[derive(Debug, Clone, Default)]
pub struct CollapsedSections {
    pub hosts: bool,
    pub checks: bool,
    pub syncs: bool,
}

// FieldKind, FieldDescriptor, and CHECK_ENABLED_OPTIONS now live in
// `super::config_schema` (the unified field schema).

// ── Confirm dialog state ──────────────────────────────────────────────────

#[derive(Debug)]
pub struct ConfirmState {
    pub prompt: String,
    pub action: ConfirmAction,
    pub hints: &'static str,
}

#[derive(Debug)]
pub enum ConfirmAction {
    DeleteEntry { kind: EntryFormKind, index: usize },
    DiscardDirty,
}

// ── Config tab state ──────────────────────────────────────────────────────

pub struct ConfigTabState {
    pub zone: ConfigZone,
    pub items: Vec<SidebarItem>,
    /// Which child-bearing sections are collapsed (children hidden).
    pub collapsed: CollapsedSections,
    pub sidebar_vp: Viewport,
    pub field_vp: Viewport,
    pub reload_banner_until: Option<Instant>,
    /// Config file text as last loaded or saved (`None`: no file). A save is
    /// refused while the file on disk differs from it (B90).
    pub disk_text: Option<String>,
    pub config_dirty: bool,
    pub editing_field: Option<InputField>,
    pub editing_field_index: usize,
    pub entry_form: Option<EntryFormState>,
    pub confirm: Option<ConfirmState>,
    pub pending_delete: Option<(EntryFormKind, usize)>,
    pub pending_open_editor: bool,
    pub pending_save: bool,
    /// Validation error raised at commit time (e.g. empty/duplicate name).
    /// Drained by `app.rs` into the shared error banner after `handle_key`.
    pub pending_error: Option<String>,
    /// Cursor snapshot captured at every commit site (entry form, direct
    /// popup, inline edit, cycle). Consumed by `app.rs` once after save+reload
    /// via [`consume_pending_snapshot`]. Using a stored snapshot (instead of
    /// re-capturing in `save_config`) is the only way to survive the
    /// commit→reload pipeline, which wipes viewports.
    pub pending_restore_snapshot: Option<ConfigSelectionSnapshot>,
    /// Rows the entry form's field list got on the last frame (the popup
    /// minus its hint rows), so key handling scrolls with the real height.
    form_list_height: std::cell::Cell<usize>,
    /// Rows the open list editor / picker got on the last frame.
    editor_list_height: std::cell::Cell<usize>,
    // direct popups
    pub direct_vec_editor: Option<DirectEdit<VecEditorState>>,
    pub direct_group_picker: Option<DirectEdit<GroupPickerState>>,
}

/// Identity of a sidebar entry across config reloads (B4).
#[derive(Clone, Debug, PartialEq, Eq)]
enum EntryKey {
    /// `[[host]]` entries have no `id`; their `name` (unique per config) is it.
    Host(String),
    /// `[[check]]` / `[[sync]]` entries carry a stable `id`.
    Id(String),
}

/// Cursor-position snapshot captured before save+reload, restored after.
///
/// `sidebar_idx` covers what spec §7.2 calls `section_idx + entry_idx`: the real
/// state uses a single flat `sidebar_vp` over `Vec<SidebarItem>` (which interleaves
/// section headers and entries), so one index suffices — clamping against
/// `self.items.len()` is equivalent to per-section clamping in the spec's model.
///
/// `entry_form_open` and `vec_editor_field_index` are defensive guards: a save+reload
/// may close the entry form or invalidate the in-form vec editor, in which case the
/// captured indices must NOT be reapplied to a different form.
///
/// Each field is clamped against the post-reload state in `restore_selection`.
///
/// `entry_key` is the identity of the selected entry at capture time: the
/// host `name`, or the check/sync `id` (audit §1 P8 MED, B4). When set,
/// `restore_selection` looks the entry up by identity, so deleting host #2
/// of 5 keeps the cursor on the same host; it falls back to the positional
/// `sidebar_idx` clamp when the entry is gone, for section headers, and for
/// legacy check/sync entries without an `id`.
#[derive(Default, Clone, Debug)]
pub struct ConfigSelectionSnapshot {
    sidebar_idx: usize,
    entry_key: Option<EntryKey>,
    /// Outer right-panel field cursor. Restored when the entry form is closed
    /// at the time of restoration (i.e. user committed a direct popup or
    /// inline edit and we want to land back on the same row).
    field_vp_idx: usize,
    /// Entry-form internal field cursor (only meaningful if `entry_form_open`).
    field_idx: Option<usize>,
    entry_form_open: bool,
    vec_editor_idx: Option<usize>,
    vec_editor_field_index: Option<usize>,
    direct_vec_idx: Option<usize>,
}

impl ConfigTabState {
    pub fn new(config: &AppConfig, config_path: Option<&std::path::Path>) -> Self {
        let collapsed = CollapsedSections::default();
        let items = build_sidebar_items(config, &collapsed);
        let mut sidebar_vp = Viewport::new();
        sidebar_vp.set_dims(items.len(), 0);

        let disk_text = read_disk_text(config_path);

        Self {
            zone: ConfigZone::Sidebar,
            items,
            collapsed,
            sidebar_vp,
            field_vp: Viewport::new(),
            reload_banner_until: None,
            disk_text,
            config_dirty: false,
            editing_field: None,
            editing_field_index: 0,
            entry_form: None,
            confirm: None,
            pending_delete: None,
            pending_open_editor: false,
            pending_save: false,
            pending_error: None,
            pending_restore_snapshot: None,
            form_list_height: std::cell::Cell::new(0),
            editor_list_height: std::cell::Cell::new(0),
            direct_vec_editor: None,
            direct_group_picker: None,
        }
    }

    /// Take the pending snapshot for `save_config` to consume.
    ///
    /// `app.rs` MUST use this rather than re-capturing — capturing inside
    /// `save_config` happens after `commit_*` already wiped the viewports.
    pub fn consume_pending_snapshot(&mut self) -> Option<ConfigSelectionSnapshot> {
        self.pending_restore_snapshot.take()
    }

    /// Mark config dirty and capture the cursor state for post-reload restore.
    /// Call at every site that mutates `AppConfig` from the UI. This is the
    /// single chokepoint that protects the user's cursor across save+reload.
    ///
    /// Autosaves: sets `pending_save` so `app.rs` flushes every committed
    /// mutation to disk (there is no explicit save key). Quit also flushes via
    /// `flush_dirty_config_to_disk` as a safety net.
    fn mark_dirty(&mut self, config: &AppConfig) {
        if self.pending_restore_snapshot.is_none() {
            self.pending_restore_snapshot = Some(self.capture_selection(config));
        }
        self.config_dirty = true;
        self.pending_save = true;
    }

    pub(crate) fn capture_selection(&self, config: &AppConfig) -> ConfigSelectionSnapshot {
        let mut snap = ConfigSelectionSnapshot {
            sidebar_idx: self.sidebar_vp.selected,
            entry_key: self.selected_entry_key(config),
            field_vp_idx: self.field_vp.selected,
            ..Default::default()
        };
        if let Some(form) = self.entry_form.as_ref() {
            snap.entry_form_open = true;
            snap.field_idx = Some(form.field_vp.selected);
            if let Some(ve) = form.vec_editor.as_ref() {
                snap.vec_editor_field_index = Some(ve.field_index);
                snap.vec_editor_idx = Some(ve.vp.selected);
            }
        }
        if let Some(dve) = self.direct_vec_editor.as_ref() {
            snap.direct_vec_idx = Some(dve.editor.vp.selected);
        }
        snap
    }

    pub fn restore_selection(&mut self, snap: ConfigSelectionSnapshot, config: &AppConfig) {
        let clamp = |idx: usize, len: usize| -> usize {
            if len == 0 {
                0
            } else {
                idx.min(len - 1)
            }
        };
        let sidebar_len = self.items.len();
        let resolved = snap
            .entry_key
            .as_ref()
            .and_then(|key| self.find_sidebar_idx_by_key(key, config));
        self.sidebar_vp.selected = resolved.unwrap_or_else(|| clamp(snap.sidebar_idx, sidebar_len));
        self.sidebar_vp
            .set_dims(sidebar_len, self.sidebar_vp.visible_height);

        // Outer right-panel field cursor: restored whenever the entry form is
        // closed at restore time (direct popup commit, inline edit, cycle).
        // The post-reload field list length depends on the current sidebar
        // selection, so derive it before clamping.
        if self.entry_form.is_none() {
            let field_len = self.outer_field_len(config);
            self.field_vp.selected = clamp(snap.field_vp_idx, field_len);
            self.field_vp
                .set_dims(field_len, self.field_vp.visible_height);
        }

        if snap.entry_form_open {
            if let (Some(form), Some(fi)) = (self.entry_form.as_mut(), snap.field_idx) {
                let flen = form.fields.len();
                form.field_vp.selected = clamp(fi, flen);
                form.field_vp.set_dims(flen, form.field_vp.visible_height);
                if let (Some(ve), Some(target_field), Some(vidx)) = (
                    form.vec_editor.as_mut(),
                    snap.vec_editor_field_index,
                    snap.vec_editor_idx,
                ) {
                    if ve.field_index == target_field {
                        let ilen = ve.items.len();
                        ve.vp.selected = clamp(vidx, ilen);
                        ve.vp.set_dims(ilen, ve.vp.visible_height);
                    }
                }
            }
        }
        if let (Some(dve), Some(didx)) = (self.direct_vec_editor.as_mut(), snap.direct_vec_idx) {
            let ilen = dve.editor.items.len();
            dve.editor.vp.selected = clamp(didx, ilen);
            dve.editor.vp.set_dims(ilen, dve.editor.vp.visible_height);
        }
    }

    /// `id` of the Check/Sync entry under the current sidebar cursor.
    /// `None` for section-header selections, out-of-range indices, and
    /// `Host` entries — `HostEntry` has no `id` field (only Check/Sync got
    /// one per AD-18), so host deletions fall back to positional clamping.
    /// Identity of the selected entry (`None` for section headers and for
    /// check/sync entries without an `id`, which then restore by position).
    fn selected_entry_key(&self, config: &AppConfig) -> Option<EntryKey> {
        match self.items.get(self.sidebar_vp.selected)? {
            SidebarItem::Host(i) => config.host.get(*i).map(|h| EntryKey::Host(h.name.clone())),
            SidebarItem::Check(i) => config.check.get(*i).map(|c| EntryKey::Id(c.id.clone())),
            SidebarItem::Sync(i) => config.sync.get(*i).map(|s| EntryKey::Id(s.id.clone())),
            _ => None,
        }
        .filter(|key| !matches!(key, EntryKey::Id(id) if id.is_empty()))
    }

    /// First sidebar index whose entry has identity `key`; `None` when the
    /// entry is gone from the reloaded config.
    fn find_sidebar_idx_by_key(&self, key: &EntryKey, config: &AppConfig) -> Option<usize> {
        self.items.iter().position(|item| match (item, key) {
            (SidebarItem::Host(idx), EntryKey::Host(name)) => {
                config.host.get(*idx).is_some_and(|h| h.name == *name)
            }
            (SidebarItem::Check(idx), EntryKey::Id(id)) => {
                config.check.get(*idx).is_some_and(|c| c.id == *id)
            }
            (SidebarItem::Sync(idx), EntryKey::Id(id)) => {
                config.sync.get(*idx).is_some_and(|s| s.id == *id)
            }
            _ => false,
        })
    }

    /// Number of fields in the right-panel for the currently-selected sidebar
    /// item. Used by `restore_selection` to clamp `field_vp_idx`.
    fn outer_field_len(&self, config: &AppConfig) -> usize {
        match self.items.get(self.sidebar_vp.selected) {
            Some(SidebarItem::SectionSettings) => settings_fields(&config.settings).len(),
            Some(SidebarItem::Host(i)) => config
                .host
                .get(*i)
                .map(|h| host_fields(h))
                .map(|f| f.len())
                .unwrap_or(0),
            Some(SidebarItem::Check(i)) => config
                .check
                .get(*i)
                .map(check_fields)
                .map(|f| f.len())
                .unwrap_or(0),
            Some(SidebarItem::Sync(i)) => config
                .sync
                .get(*i)
                .map(sync_fields)
                .map(|f| f.len())
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// Toggle collapse on the focused section header (Hosts/Checks/Syncs).
    /// Rebuilds the sidebar and keeps the cursor on the same section header.
    /// Returns false (no-op) when the focused item is not a collapsible section.
    pub fn toggle_section_collapse(&mut self, config: &AppConfig) -> bool {
        let item = match self.items.get(self.sidebar_vp.selected) {
            Some(it) => it.clone(),
            None => return false,
        };
        match item {
            SidebarItem::SectionHosts => self.collapsed.hosts = !self.collapsed.hosts,
            SidebarItem::SectionChecks => self.collapsed.checks = !self.collapsed.checks,
            SidebarItem::SectionSyncs => self.collapsed.syncs = !self.collapsed.syncs,
            _ => return false,
        }
        self.items = build_sidebar_items(config, &self.collapsed);
        // Section headers keep a stable identity across rebuild, so the cursor
        // never lands on a now-hidden child.
        let new_idx = self.items.iter().position(|it| *it == item).unwrap_or(0);
        self.sidebar_vp
            .set_dims(self.items.len(), self.sidebar_vp.visible_height);
        self.sidebar_vp.selected = new_idx;
        self.reset_field_vp(config);
        true
    }

    pub fn reload(&mut self, config: &AppConfig, config_path: Option<&std::path::Path>) {
        // Preserve viewport selections across rebuild — `restore_selection`
        // (called by `save_config` after this) clamps them against the new
        // dimensions. Previously this wiped `field_vp`, which is why the
        // right-panel cursor jumped to the first row after every save.
        self.items = build_sidebar_items(config, &self.collapsed);
        let new_len = self.items.len();
        self.sidebar_vp
            .set_dims(new_len, self.sidebar_vp.visible_height);
        // field_vp dims depend on the (potentially new) selection; leave them
        // for restore_selection to recompute.
        self.disk_text = read_disk_text(config_path);
        self.config_dirty = false;
        self.editing_field = None;
        self.entry_form = None;
        self.confirm = None;
        self.pending_open_editor = false;
    }

    pub fn breadcrumb(&self, config: &AppConfig) -> String {
        if self.entry_form.is_some() {
            let suffix = if self.editing_field.is_some() {
                " [EDIT]"
            } else {
                ""
            };
            return format!("Config > Entry Form{suffix}");
        }
        if self.confirm.is_some() {
            return "Config > Confirm".to_string();
        }
        match self.items.get(self.sidebar_vp.selected) {
            None => "Config".to_string(),
            Some(SidebarItem::SectionSettings) => {
                if self.zone == ConfigZone::FieldTable {
                    let fields = settings_fields(&config.settings);
                    let name = fields
                        .get(self.field_vp.selected)
                        .map(|f| f.key.as_str())
                        .unwrap_or("?");
                    let edit = if self.editing_field.is_some() {
                        " [EDIT]"
                    } else {
                        ""
                    };
                    format!("Config > Settings > {name}{edit}")
                } else {
                    "Config > Settings".to_string()
                }
            }
            Some(SidebarItem::SectionHosts) => "Config > Hosts".to_string(),
            Some(SidebarItem::Host(i)) => {
                let name = config.host.get(*i).map(|h| h.name.as_str()).unwrap_or("?");
                if self.zone == ConfigZone::FieldTable {
                    let fields = config.host.get(*i).map(|h| host_fields(h));
                    let fname = fields
                        .as_ref()
                        .and_then(|f| f.get(self.field_vp.selected))
                        .map(|f| f.key.as_str())
                        .unwrap_or("?");
                    let edit = if self.editing_field.is_some() {
                        " [EDIT]"
                    } else {
                        ""
                    };
                    format!("Config > Hosts > {name} > {fname}{edit}")
                } else {
                    format!("Config > Hosts > {name}")
                }
            }
            Some(SidebarItem::SectionChecks) => "Config > Checks".to_string(),
            Some(SidebarItem::Check(i)) => {
                let label = entry_label_check(config, *i);
                if self.zone == ConfigZone::FieldTable {
                    let fields = config.check.get(*i).map(check_fields);
                    let fname = fields
                        .as_ref()
                        .and_then(|f| f.get(self.field_vp.selected))
                        .map(|f| f.key.as_str())
                        .unwrap_or("?");
                    let edit = if self.editing_field.is_some() {
                        " [EDIT]"
                    } else {
                        ""
                    };
                    format!("Config > Checks > {label} > {fname}{edit}")
                } else {
                    format!("Config > Checks > {label}")
                }
            }
            Some(SidebarItem::SectionSyncs) => "Config > Syncs".to_string(),
            Some(SidebarItem::Sync(i)) => {
                let label = entry_label_sync(config, *i);
                if self.zone == ConfigZone::FieldTable {
                    let fields = config.sync.get(*i).map(sync_fields);
                    let fname = fields
                        .as_ref()
                        .and_then(|f| f.get(self.field_vp.selected))
                        .map(|f| f.key.as_str())
                        .unwrap_or("?");
                    let edit = if self.editing_field.is_some() {
                        " [EDIT]"
                    } else {
                        ""
                    };
                    format!("Config > Syncs > {label} > {fname}{edit}")
                } else {
                    format!("Config > Syncs > {label}")
                }
            }
        }
    }

    /// Returns true when the FieldTable zone cursor is at the first row.
    pub fn field_vp_at_top(&self) -> bool {
        self.field_vp.selected == 0
    }

    /// Returns true when a text input is currently active in the config tab
    /// (inline scalar edit, entry form field input, or vec editor input).
    /// Used by app.rs to suspend global hotkeys.
    #[allow(dead_code)]
    pub fn is_editing_active(&self) -> bool {
        // Previously this only checked for active text inputs. We extend it to
        // return true whenever any popup or interactive input is present so
        // global hotkeys are reliably blocked while config-related popups are
        // open (even if the popup is idle).
        if self.editing_field.is_some() {
            return true;
        }
        if self.entry_form.is_some() {
            return true;
        }
        if self.confirm.is_some() {
            return true;
        }
        if self.direct_vec_editor.is_some() {
            return true;
        }
        if self.direct_group_picker.is_some() {
            return true;
        }
        false
    }

    /// A text input of this tab is taking keystrokes.
    pub fn text_input_active(&self) -> bool {
        let form = self.entry_form.as_ref();
        self.editing_field.is_some()
            || self.group_input_active()
            || self
                .direct_vec_editor
                .as_ref()
                .is_some_and(|e| e.editor.input_active)
            || form.is_some_and(|f| {
                f.active_input.is_some() || f.vec_editor.as_ref().is_some_and(|e| e.input_active)
            })
    }

    /// The "new group" input of a group picker is taking keystrokes.
    pub fn group_input_active(&self) -> bool {
        let form = self.entry_form.as_ref();
        self.direct_group_picker
            .as_ref()
            .is_some_and(|p| p.editor.add_input_active)
            || form
                .and_then(|f| f.group_picker.as_ref())
                .is_some_and(|p| p.add_input_active)
    }

    pub fn is_any_popup_open(&self) -> bool {
        self.entry_form.is_some()
            || self.confirm.is_some()
            || self.editing_field.is_some()
            || self.direct_vec_editor.is_some()
            || self.direct_group_picker.is_some()
    }

    /// Handle keypress. Returns true if dirty/redraw needed.
    /// `config` is mutable here for inline edits.
    pub fn handle_key(&mut self, key: KeyEvent, config: &mut AppConfig) -> bool {
        // Route direct sub-popups first (Step 6)
        if self.direct_group_picker.is_some() {
            return self.handle_direct_group_picker_key(key, config);
        }
        if self.direct_vec_editor.is_some() {
            return self.handle_direct_vec_editor_key(key, config);
        }

        if self.entry_form.is_some() {
            return self.handle_entry_form_key(key, config);
        }
        if self.confirm.is_some() {
            return self.handle_confirm_key(key);
        }
        if let Some(mut input) = self.editing_field.take() {
            let handled = self.handle_inline_edit_key(key, &mut input, config);
            if input.mode == InputMode::Active {
                self.editing_field = Some(input);
            }
            return handled;
        }
        match self.zone {
            ConfigZone::Sidebar => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.sidebar_vp.move_up();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.sidebar_vp.move_down();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::PageUp => {
                    self.sidebar_vp.page_up();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::PageDown => {
                    self.sidebar_vp.page_down();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::Home => {
                    self.sidebar_vp.home();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::End => {
                    self.sidebar_vp.end();
                    self.reset_field_vp(config);
                    true
                }
                KeyCode::Right | KeyCode::Tab => {
                    self.zone = ConfigZone::FieldTable;
                    true
                }
                KeyCode::Char('e') => {
                    self.start_edit_entry(config);
                    true
                }
                KeyCode::Char(' ') => {
                    // Space toggles collapse on a section header; no-op elsewhere.
                    self.toggle_section_collapse(config)
                }
                KeyCode::Enter => {
                    match self.items.get(self.sidebar_vp.selected).cloned() {
                        Some(
                            SidebarItem::Host(_) | SidebarItem::Check(_) | SidebarItem::Sync(_),
                        ) => {
                            self.zone = ConfigZone::FieldTable;
                        }
                        Some(
                            SidebarItem::SectionHosts
                            | SidebarItem::SectionChecks
                            | SidebarItem::SectionSyncs,
                        ) => {
                            self.toggle_section_collapse(config);
                        }
                        _ => {}
                    }
                    true
                }
                _ => false,
            },
            ConfigZone::FieldTable => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.field_vp.move_up();
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.field_vp.move_down();
                    true
                }
                KeyCode::PageUp => {
                    self.field_vp.page_up();
                    true
                }
                KeyCode::PageDown => {
                    self.field_vp.page_down();
                    true
                }
                KeyCode::Home => {
                    self.field_vp.home();
                    true
                }
                KeyCode::End => {
                    self.field_vp.end();
                    true
                }
                KeyCode::Left | KeyCode::BackTab => {
                    // Left/Right no longer cycle option fields (Space/Enter do
                    // that now); Left returns to the sidebar zone.
                    self.zone = ConfigZone::Sidebar;
                    true
                }
                // Del quick-clears an optional scalar field. `[[check]]`/`[[sync]]`
                // names are required, so clearing them is refused with a banner.
                KeyCode::Delete => {
                    let sel = self.field_vp.selected;
                    let fields = self.current_descriptors(config);
                    let target = fields.get(sel).and_then(|f| {
                        matches!(f.kind, FieldKind::OptionalString)
                            .then(|| (f.key.clone(), f.display_value.is_empty()))
                    });
                    if let Some((key, is_empty)) = target {
                        if key == "name" {
                            self.pending_error =
                                Some("Name is required and cannot be cleared.".to_string());
                        } else if !is_empty {
                            self.editing_field_index = sel;
                            let _ = self.commit_inline_edit("", config);
                            self.mark_dirty(config);
                        }
                        return true;
                    }
                    false
                }
                KeyCode::Char(' ') => {
                    let fields = self.current_descriptors(config);
                    if let Some(f) = fields.get(self.field_vp.selected) {
                        if let Some(new_val) = cycle_option_value(&f.kind, &f.display_value) {
                            self.editing_field_index = self.field_vp.selected;
                            let _ = self.commit_inline_edit(&new_val, config);
                            self.mark_dirty(config);
                            return true;
                        }
                    }
                    false
                }
                KeyCode::Char('e') | KeyCode::Enter => {
                    let field_idx = self.field_vp.selected;
                    let fields = self.current_descriptors(config);
                    if let Some(f) = fields.get(field_idx) {
                        if let Some(new_val) = cycle_option_value(&f.kind, &f.display_value) {
                            self.editing_field_index = field_idx;
                            let _ = self.commit_inline_edit(&new_val, config);
                            self.mark_dirty(config);
                            return true;
                        }
                        if let Some(editor) = open_field_editor(self.field_vp.selected, f, config) {
                            let sidebar_item = self.items[self.sidebar_vp.selected].clone();
                            let field_key = f.key.clone();
                            match editor {
                                FieldEditor::List(editor) => {
                                    self.direct_vec_editor = Some(DirectEdit {
                                        sidebar_item,
                                        field_key,
                                        editor,
                                    });
                                }
                                FieldEditor::Picker(editor) => {
                                    self.direct_group_picker = Some(DirectEdit {
                                        sidebar_item,
                                        field_key,
                                        editor,
                                    });
                                }
                            }
                            return true;
                        }
                    }
                    self.activate_inline_edit(config)
                }
                _ => false,
            },
        }
    }

    fn handle_inline_edit_key(
        &mut self,
        key: KeyEvent,
        input: &mut InputField,
        config: &mut AppConfig,
    ) -> bool {
        if input.mode == InputMode::Active {
            if key.code == KeyCode::Esc {
                // Cancel: restore original value, do NOT save
                input.cancel();
                // mode is now Normal so editing_field won't be restored by caller
                return true;
            }
            input.handle_key(key);
            if input.mode == InputMode::Normal {
                // Confirmed via Enter. Required [[check]]/[[sync]] names are
                // validated here too (not just in the add/edit form); on failure
                // the edit is rejected and the old value kept.
                if let Some(err) = self.validate_inline_name(&input.value, config) {
                    self.pending_error = Some(err);
                    input.mode = InputMode::Active;
                    return true;
                }
                if let Err(err) = self.commit_inline_edit(&input.value, config) {
                    self.pending_error = Some(err);
                    input.mode = InputMode::Active;
                    return true;
                }
                self.mark_dirty(config);
            }
            return true;
        }
        if key.code == KeyCode::Esc {
            self.editing_field = None;
            return true;
        }
        false
    }

    fn activate_inline_edit(&mut self, config: &AppConfig) -> bool {
        let fields = self.current_descriptors(config);
        let idx = self.field_vp.selected;
        if idx >= fields.len() {
            return false;
        }
        let field = &fields[idx];
        if !field.editable {
            return false;
        }
        match &field.kind {
            FieldKind::VecString
            | FieldKind::VecCheckPath
            | FieldKind::Bool
            | FieldKind::ShellEnum
            | FieldKind::Enum { .. } => return false,
            _ => {}
        }
        let raw_value = strip_unit(&field.kind, &field.display_value);
        let mut input = InputField::new(&raw_value);
        input.activate();
        self.editing_field = Some(input);
        self.editing_field_index = idx;
        true
    }

    /// Validate an inline edit of a `[[host]]`/`[[check]]`/`[[sync]]` `name` field: reject
    /// empty or duplicate names. Returns `None` for any other field. Mirrors
    /// [`validate_entry_name`] for the inline-edit path.
    fn validate_inline_name(&self, new_value: &str, config: &AppConfig) -> Option<String> {
        let item = self.items.get(self.sidebar_vp.selected)?.clone();
        let idx = self.editing_field_index;
        let (kind_label, others): (&str, Vec<&str>) = match item {
            SidebarItem::Host(i) => {
                let key = host_fields(config.host.get(i)?).get(idx)?.key.clone();
                if key != "name" {
                    return None;
                }
                (
                    "[[host]]",
                    config
                        .host
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .map(|(_, h)| h.name.as_str())
                        .collect(),
                )
            }
            SidebarItem::Check(i) => {
                let key = check_fields(config.check.get(i)?).get(idx)?.key.clone();
                if key != "name" {
                    return None;
                }
                (
                    "[[check]]",
                    config
                        .check
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .filter_map(|(_, c)| c.name.as_deref())
                        .collect(),
                )
            }
            SidebarItem::Sync(i) => {
                let key = sync_fields(config.sync.get(i)?).get(idx)?.key.clone();
                if key != "name" {
                    return None;
                }
                (
                    "[[sync]]",
                    config
                        .sync
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .filter_map(|(_, s)| s.name.as_deref())
                        .collect(),
                )
            }
            _ => return None,
        };
        let name = new_value.trim();
        if name.is_empty() {
            return Some(format!("{kind_label} name cannot be empty."));
        }
        if others.iter().any(|n| n.trim() == name) {
            return Some(format!("{kind_label} name '{name}' is already in use."));
        }
        None
    }

    fn commit_inline_edit(
        &mut self,
        new_value: &str,
        config: &mut AppConfig,
    ) -> Result<(), String> {
        let item = match self.items.get(self.sidebar_vp.selected) {
            Some(i) => i.clone(),
            None => return Ok(()),
        };
        let idx = self.editing_field_index;
        // Look up the key from the current schema. The index→key indirection
        // is the bridge between the viewport (index-based) and apply (key-based).
        match item {
            SidebarItem::SectionSettings => {
                if let Some(key) = settings_fields(&config.settings)
                    .get(idx)
                    .map(|f| f.key.clone())
                {
                    apply_settings(config, &key, new_value)?;
                }
            }
            SidebarItem::Host(i) => {
                let key = config
                    .host
                    .get(i)
                    .and_then(|h| host_fields(h).get(idx).map(|f| f.key.clone()));
                if let (Some(h), Some(key)) = (config.host.get_mut(i), key) {
                    apply_host(Arc::make_mut(h), &key, new_value);
                }
            }
            SidebarItem::Check(i) => {
                let key = config
                    .check
                    .get(i)
                    .and_then(|c| check_fields(c).get(idx).map(|f| f.key.clone()));
                if let (Some(c), Some(key)) = (config.check.get_mut(i), key) {
                    apply_check(c, &key, new_value);
                }
            }
            SidebarItem::Sync(i) => {
                let key = config
                    .sync
                    .get(i)
                    .and_then(|s| sync_fields(s).get(idx).map(|f| f.key.clone()));
                if let (Some(s), Some(key)) = (config.sync.get_mut(i), key) {
                    apply_sync(s, &key, new_value);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> bool {
        // A bare Enter must not delete an entry (B79): delete takes `y` only.
        let enter_confirms = !matches!(
            self.confirm.as_ref().map(|c| &c.action),
            Some(ConfirmAction::DeleteEntry { .. })
        );
        match key.code {
            KeyCode::Char('y') => self.accept_confirm(),
            KeyCode::Enter if enter_confirms => self.accept_confirm(),
            KeyCode::Char('n') | KeyCode::Esc => {
                self.confirm = None;
                true
            }
            _ => false,
        }
    }

    fn accept_confirm(&mut self) -> bool {
        let Some(confirm) = self.confirm.take() else {
            return false;
        };
        match confirm.action {
            ConfirmAction::DeleteEntry { kind, index } => {
                // Delete is handled by execute_delete which is called from App
                // Re-store for App to pick up.
                self.pending_delete = Some((kind, index));
            }
            ConfirmAction::DiscardDirty => {
                self.entry_form = None;
                self.editing_field = None;
            }
        }
        true
    }

    pub fn execute_delete(&mut self, config: &mut AppConfig, kind: EntryFormKind, index: usize) {
        self.mark_dirty(config);
        match kind {
            EntryFormKind::Host => {
                if index < config.host.len() {
                    config.host.remove(index);
                }
            }
            EntryFormKind::Check => {
                if index < config.check.len() {
                    config.check.remove(index);
                }
            }
            EntryFormKind::Sync => {
                if index < config.sync.len() {
                    config.sync.remove(index);
                }
            }
        }
        let items = build_sidebar_items(config, &self.collapsed);
        self.items = items;
        self.sidebar_vp
            .set_dims(self.items.len(), self.sidebar_vp.visible_height);
    }

    /// Navigate the sidebar to a specific entry (expanding its section if
    /// collapsed) so that `start_edit_entry` will target the right item.
    pub fn navigate_to_entry(&mut self, kind: EntryFormKind, index: usize, config: &AppConfig) {
        // Expand the relevant section if collapsed.
        match kind {
            EntryFormKind::Host => self.collapsed.hosts = false,
            EntryFormKind::Check => self.collapsed.checks = false,
            EntryFormKind::Sync => self.collapsed.syncs = false,
        }
        self.items = build_sidebar_items(config, &self.collapsed);
        self.sidebar_vp
            .set_dims(self.items.len(), self.sidebar_vp.visible_height);

        // Find the sidebar position for this entry.
        let target = match kind {
            EntryFormKind::Host => SidebarItem::Host(index),
            EntryFormKind::Check => SidebarItem::Check(index),
            EntryFormKind::Sync => SidebarItem::Sync(index),
        };
        if let Some(pos) = self.items.iter().position(|it| *it == target) {
            self.sidebar_vp.selected = pos;
        }
        self.zone = ConfigZone::Sidebar;
    }

    pub fn request_delete(&mut self, config: &AppConfig) {
        let item = match self.items.get(self.sidebar_vp.selected) {
            Some(i) => i.clone(),
            None => return,
        };
        match item {
            SidebarItem::Host(i) => {
                let name = config
                    .host
                    .get(i)
                    .map(|h| h.name.as_str())
                    .unwrap_or("?")
                    .to_string();
                self.confirm = Some(ConfirmState {
                    prompt: format!("Delete host \"{name}\"?"),
                    action: ConfirmAction::DeleteEntry {
                        kind: EntryFormKind::Host,
                        index: i,
                    },
                    hints: "[y] Delete   [n/Esc] Cancel",
                });
            }
            SidebarItem::Check(i) => {
                let name = config
                    .check
                    .get(i)
                    .and_then(|c| c.name.as_deref())
                    .unwrap_or("?")
                    .to_string();
                self.confirm = Some(ConfirmState {
                    prompt: format!("Delete check \"{name}\"?"),
                    action: ConfirmAction::DeleteEntry {
                        kind: EntryFormKind::Check,
                        index: i,
                    },
                    hints: "[y] Delete   [n/Esc] Cancel",
                });
            }
            SidebarItem::Sync(i) => {
                let name = config
                    .sync
                    .get(i)
                    .and_then(|s| s.name.as_deref())
                    .unwrap_or("?")
                    .to_string();
                self.confirm = Some(ConfirmState {
                    prompt: format!("Delete sync \"{name}\"?"),
                    action: ConfirmAction::DeleteEntry {
                        kind: EntryFormKind::Sync,
                        index: i,
                    },
                    hints: "[y] Delete   [n/Esc] Cancel",
                });
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        config: &AppConfig,
        config_path: Option<&std::path::Path>,
        overlay_open: bool,
        hits: &HitMap,
    ) {
        // The base screen is always drawn; popups overlay it bottom → top
        // (entry form, direct editors, then confirm), matching key routing.
        let base_focus = overlay_open
            || self.entry_form.is_some()
            || self.confirm.is_some()
            || self.direct_vec_editor.is_some()
            || self.direct_group_picker.is_some();
        let vert = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(area);

        let horiz = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(22), Constraint::Min(0)])
            .split(vert[0]);

        self.render_sidebar(horiz[0], frame, theme, config, base_focus, hits);
        self.render_field_table(horiz[1], frame, theme, config, base_focus, hits);

        let crumb = self.breadcrumb(config);
        let dirty_star = if self.config_dirty { " *" } else { "" };
        let used = crumb.width() + dirty_star.len() + 4;
        let path_hint = config_path
            .map(|p| {
                format!(
                    "  [{}]",
                    short_path(p, (vert[1].width as usize).saturating_sub(used))
                )
            })
            .unwrap_or_default();
        let crumb_line = Line::from(vec![
            Span::styled(crumb, Style::default().fg(theme.inactive)),
            Span::styled(
                dirty_star.to_string(),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(path_hint, Style::default().fg(theme.border_inactive)),
        ]);
        frame.render_widget(Paragraph::new(crumb_line), vert[1]);

        if let Some(ref form) = self.entry_form {
            hits.barrier();
            self.render_entry_form(area, frame, theme, form, hits);
        }
        if let Some(ref dve) = self.direct_vec_editor {
            hits.barrier();
            self.render_direct_vec_editor(area, frame, theme, dve, hits);
        } else if let Some(ref dgp) = self.direct_group_picker {
            hits.barrier();
            self.render_direct_group_picker(area, frame, theme, dgp, hits);
        }
        if let Some(ref confirm) = self.confirm {
            hits.barrier();
            self.render_confirm(area, frame, theme, confirm, hits);
        }
    }

    /// B83: a click on row `idx` of `list`. Selects the row; returns the key
    /// to press next — Enter when the row was already selected (open / edit),
    /// Space for picker rows (toggle).
    pub fn click(&mut self, list: List, idx: usize, config: &AppConfig) -> Option<KeyCode> {
        fn pick(vp: &mut Viewport, idx: usize) -> bool {
            let again = vp.selected == idx;
            vp.selected = idx;
            again
        }
        let enter_if = |again: bool| again.then_some(KeyCode::Enter);
        match list {
            List::ConfigSidebar => {
                let again = self.zone == ConfigZone::Sidebar && self.sidebar_vp.selected == idx;
                self.zone = ConfigZone::Sidebar;
                if !again {
                    self.sidebar_vp.selected = idx;
                    self.reset_field_vp(config);
                }
                enter_if(again)
            }
            List::ConfigFields => {
                let again = self.zone == ConfigZone::FieldTable && self.field_vp.selected == idx;
                self.zone = ConfigZone::FieldTable;
                self.field_vp.selected = idx;
                enter_if(again)
            }
            List::FormFields => {
                let form = self.entry_form.as_mut()?;
                enter_if(pick(&mut form.field_vp, idx))
            }
            List::FormPicker => {
                pick(
                    &mut self.entry_form.as_mut()?.group_picker.as_mut()?.vp,
                    idx,
                );
                Some(KeyCode::Char(' '))
            }
            List::FormVec => {
                pick(&mut self.entry_form.as_mut()?.vec_editor.as_mut()?.vp, idx);
                None
            }
            List::DirectVec => {
                pick(&mut self.direct_vec_editor.as_mut()?.editor.vp, idx);
                None
            }
            List::DirectPicker => {
                pick(&mut self.direct_group_picker.as_mut()?.editor.vp, idx);
                Some(KeyCode::Char(' '))
            }
            List::ViewResult | List::MemberPicker => None,
        }
    }

    pub fn banner_active(&self) -> bool {
        self.reload_banner_until
            .map(|t| std::time::Instant::now() < t)
            .unwrap_or(false)
    }

    fn render_confirm(
        &self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        confirm: &ConfirmState,
        hits: &HitMap,
    ) {
        // Sized to content (B79): border + blank + prompt + blank + hints.
        let text_w = confirm.prompt.width().max(confirm.hints.width()) as u16 + 6;
        let popup_area = fixed_centered_rect(text_w.max(30), 6, area);
        frame.render_widget(Clear, popup_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.warning))
            .title(" Confirm ");
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);
        hits.push(popup_area, Hit::Inert);
        let hint_row = list_rect(inner, 3, 1);
        hits.yes_no(hint_row, &format!("  {}", confirm.hints));

        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("  {}", confirm.prompt),
                Style::default()
                    .fg(theme.warning)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                format!("  {}", confirm.hints),
                Style::default().fg(theme.inactive),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }

    pub fn reset_field_vp(&mut self, config: &AppConfig) {
        let count = self.current_descriptors(config).len();
        self.field_vp = Viewport::new();
        self.field_vp.set_dims(count, 0);
    }

    pub fn current_descriptors(&self, config: &AppConfig) -> Vec<FieldDescriptor> {
        match self.items.get(self.sidebar_vp.selected) {
            None => vec![],
            Some(SidebarItem::SectionSettings) => settings_fields(&config.settings),
            Some(SidebarItem::SectionHosts) => {
                vec![FieldDescriptor::readonly(
                    "hosts",
                    format!("{} configured", config.host.len()),
                )]
            }
            Some(SidebarItem::Host(i)) => config
                .host
                .get(*i)
                .map(|h| host_fields(h))
                .unwrap_or_default(),
            Some(SidebarItem::SectionChecks) => {
                vec![FieldDescriptor::readonly(
                    "checks",
                    format!("{} configured", config.check.len()),
                )]
            }
            Some(SidebarItem::Check(i)) => {
                config.check.get(*i).map(check_fields).unwrap_or_default()
            }
            Some(SidebarItem::SectionSyncs) => {
                vec![FieldDescriptor::readonly(
                    "syncs",
                    format!("{} configured", config.sync.len()),
                )]
            }
            Some(SidebarItem::Sync(i)) => config.sync.get(*i).map(sync_fields).unwrap_or_default(),
        }
    }

    fn render_sidebar(
        &mut self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        config: &AppConfig,
        overlay_open: bool,
        hits: &HitMap,
    ) {
        let focused = !overlay_open && self.zone == ConfigZone::Sidebar;
        let border_style = Style::default().fg(if focused {
            theme.accent_config
        } else {
            theme.border_inactive
        });
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(" Config ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let visible_h = inner.height as usize;
        self.sidebar_vp.set_dims(self.items.len(), visible_h);

        let max_w = inner.width.saturating_sub(1) as usize;
        let (start, end) = self.sidebar_vp.visible_range();
        hits.rows(List::ConfigSidebar, inner, start, end - start);

        let lines: Vec<Line> = self.items[start..end]
            .iter()
            .enumerate()
            .map(|(rel, item)| {
                let abs = start + rel;
                let is_sel = abs == self.sidebar_vp.selected;

                let (prefix, text, is_header) = sidebar_item_display(item, config);
                // Collapsible section headers show a ▼/▶ disclosure triangle in
                // the cursor column; selection is conveyed by style alone
                // (reverse when focused, bold otherwise). Other rows keep the
                // normal selection cursor.
                let glyph = if let Some(g) = collapse_glyph(item, &self.collapsed) {
                    g
                } else if is_sel && focused {
                    "▶ "
                } else if is_sel {
                    "> "
                } else {
                    "  "
                };
                let label = shared::truncate(&format!("{glyph}{prefix}{text}"), max_w);

                let style = if is_sel && focused {
                    Style::default()
                        .fg(theme.accent_config)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else if is_sel {
                    Style::default().add_modifier(Modifier::BOLD)
                } else if is_header {
                    Style::default().fg(theme.accent_config)
                } else {
                    Style::default()
                };

                Line::from(Span::styled(label, style))
            })
            .collect();

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn render_field_table(
        &mut self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        config: &AppConfig,
        overlay_open: bool,
        hits: &HitMap,
    ) {
        let focused = !overlay_open && self.zone == ConfigZone::FieldTable;
        let border_style = Style::default().fg(if focused {
            theme.accent_config
        } else {
            theme.border_inactive
        });
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style);
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let fields = self.current_descriptors(config);
        hits.push(inner, Hit::Area(List::ConfigFields));
        let visible_h = inner.height as usize;
        self.field_vp.set_dims(fields.len(), visible_h);

        if fields.is_empty() {
            let msg = match self.items.get(self.sidebar_vp.selected) {
                Some(SidebarItem::SectionHosts) if config.host.is_empty() => {
                    "(no hosts configured — press 'a' to add)"
                }
                Some(SidebarItem::SectionHosts) => "(select a host entry in the sidebar  ↑↓)",
                Some(SidebarItem::SectionChecks) if config.check.is_empty() => {
                    "(no [[check]] entries — press 'a' to add)"
                }
                Some(SidebarItem::SectionChecks) => "(select a check entry in the sidebar  ↑↓)",
                Some(SidebarItem::SectionSyncs) if config.sync.is_empty() => {
                    "(no [[sync]] entries — press 'a' to add)"
                }
                Some(SidebarItem::SectionSyncs) => "(select a sync entry in the sidebar  ↑↓)",
                _ => "(nothing to show)",
            };
            frame.render_widget(
                Paragraph::new(Span::styled(msg, Style::default().fg(theme.inactive))),
                inner,
            );
            return;
        }

        let key_w = fields
            .iter()
            .map(|f| f.key.width())
            .max()
            .unwrap_or(10)
            .min(30) as u16;

        let (start, end) = self.field_vp.visible_range();
        hits.rows(List::ConfigFields, inner, start, end - start);
        let rows: Vec<Row> = fields[start..end]
            .iter()
            .enumerate()
            .map(|(rel, f)| {
                let abs = start + rel;
                let is_sel = abs == self.field_vp.selected && focused;
                let is_editing = self.editing_field.is_some() && self.editing_field_index == abs;

                let key_style = if is_sel {
                    Style::default()
                        .fg(theme.accent_config)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    Style::default().fg(theme.inactive)
                };

                if is_editing {
                    if let Some(ref input) = self.editing_field {
                        let accent = Style::default()
                            .fg(theme.accent_config)
                            .add_modifier(Modifier::BOLD);
                        let val_cell = if input.mode == InputMode::Active {
                            // Value column = table width − key column − " = ".
                            let value_w = inner.width.saturating_sub(key_w + 3);
                            Cell::from(Line::from(input.cursor_spans(usize::from(value_w), accent)))
                        } else {
                            Cell::from(input.value.clone()).style(accent)
                        };
                        return Row::new(vec![
                            Cell::from(f.key.as_str()).style(key_style),
                            Cell::from(" = ").style(Style::default().fg(theme.warning)),
                            val_cell,
                        ]);
                    }
                }

                let val_style = if is_sel {
                    Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else if !f.editable {
                    Style::default().fg(theme.inactive)
                } else {
                    Style::default()
                };
                // Unset optional values read "(none)", like empty lists.
                let (val, val_style) = if f.display_value.is_empty() {
                    ("(none)", val_style.fg(theme.inactive))
                } else {
                    (f.display_value.as_str(), val_style)
                };
                Row::new(vec![
                    Cell::from(f.key.as_str()).style(key_style),
                    Cell::from(" = ").style(Style::default().fg(theme.inactive)),
                    Cell::from(val).style(val_style),
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(key_w),
                Constraint::Length(3),
                Constraint::Min(0),
            ],
        );
        frame.render_widget(table, inner);
    }

    // --- Direct popup handlers (Step 7-9)
}

// ── Sidebar construction ─────────────────────────────────────────────────────

/// `h` rows of `inner` starting `dy` rows down (clamped to `inner`).
fn list_rect(inner: Rect, dy: u16, h: usize) -> Rect {
    let y = inner.y.saturating_add(dy).min(inner.bottom());
    let h = (h as u16).min(inner.bottom() - y);
    Rect::new(inner.x, y, inner.width, h)
}

fn build_sidebar_items(config: &AppConfig, collapsed: &CollapsedSections) -> Vec<SidebarItem> {
    let mut items = vec![SidebarItem::SectionSettings, SidebarItem::SectionHosts];
    if !collapsed.hosts {
        for i in 0..config.host.len() {
            items.push(SidebarItem::Host(i));
        }
    }
    items.push(SidebarItem::SectionChecks);
    if !collapsed.checks {
        for i in 0..config.check.len() {
            items.push(SidebarItem::Check(i));
        }
    }
    items.push(SidebarItem::SectionSyncs);
    if !collapsed.syncs {
        for i in 0..config.sync.len() {
            items.push(SidebarItem::Sync(i));
        }
    }
    items
}

/// Disclosure triangle for collapsible section headers: `▼ ` expanded, `▶ `
/// collapsed. Returns `None` for non-collapsible rows (Settings + children),
/// which fall back to the normal selection cursor.
fn collapse_glyph(item: &SidebarItem, collapsed: &CollapsedSections) -> Option<&'static str> {
    let c = match item {
        SidebarItem::SectionHosts => collapsed.hosts,
        SidebarItem::SectionChecks => collapsed.checks,
        SidebarItem::SectionSyncs => collapsed.syncs,
        _ => return None,
    };
    Some(if c { "▶ " } else { "▼ " })
}

fn sidebar_item_display(item: &SidebarItem, config: &AppConfig) -> (&'static str, String, bool) {
    match item {
        SidebarItem::SectionSettings => ("", "Settings".to_string(), true),
        SidebarItem::SectionHosts => ("", format!("Hosts ({})", config.host.len()), true),
        SidebarItem::Host(i) => {
            let name = config.host.get(*i).map(|h| h.name.as_str()).unwrap_or("?");
            ("  ", name.to_string(), false)
        }
        SidebarItem::SectionChecks => ("", format!("Checks ({})", config.check.len()), true),
        SidebarItem::Check(i) => ("  ", entry_label_check(config, *i), false),
        SidebarItem::SectionSyncs => ("", format!("Syncs ({})", config.sync.len()), true),
        SidebarItem::Sync(i) => ("  ", entry_label_sync(config, *i), false),
    }
}

// ── Label helpers ────────────────────────────────────────────────────────────

pub fn entry_label_check(config: &AppConfig, i: usize) -> String {
    config
        .check
        .get(i)
        .and_then(|c| c.name.as_deref().filter(|n| !n.is_empty()))
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("Check #{}", i + 1))
}

pub fn entry_label_sync(config: &AppConfig, i: usize) -> String {
    config
        .sync
        .get(i)
        .and_then(|s| s.name.as_deref().filter(|n| !n.is_empty()))
        .map(|n| n.to_string())
        .unwrap_or_else(|| format!("Sync #{}", i + 1))
}

// ── Utilities ────────────────────────────────────────────────────────────────

/// Raw text of the config file, `None` when it cannot be read.
pub fn read_disk_text(config_path: Option<&std::path::Path>) -> Option<String> {
    std::fs::read_to_string(crate::config::app::resolve_path(Some(config_path?)).ok()?).ok()
}

fn enum_cycle(variants: &[&str], current: &str, forward: bool) -> String {
    if variants.is_empty() {
        return current.to_string();
    }
    let pos = variants.iter().position(|&v| v == current).unwrap_or(0);
    let next = if forward {
        (pos + 1) % variants.len()
    } else {
        (pos + variants.len() - 1) % variants.len()
    };
    variants[next].to_string()
}

const SHELL_VARIANTS: &[&str] = &ShellType::VARIANTS;

fn shell_cycle_fwd(s: &str) -> String {
    if !SHELL_VARIANTS.contains(&s) {
        tracing::warn!(shell = s, "unknown shell value, defaulting to sh");
    }
    enum_cycle(SHELL_VARIANTS, s, true)
}

#[allow(dead_code)]
fn shell_cycle_back(s: &str) -> String {
    if !SHELL_VARIANTS.contains(&s) {
        tracing::warn!(shell = s, "unknown shell value, defaulting to sh");
    }
    enum_cycle(SHELL_VARIANTS, s, false)
}

/// Forward-cycle a rotating/toggle option field's value, or `None` for kinds
/// that aren't cycleable options (text, vec, path, …).
///
/// Single shared path behind both Space and Enter so every option kind (Bool,
/// ShellEnum, Enum) advances identically; Left/Right stay free for
/// navigation.
fn cycle_option_value(kind: &FieldKind, current: &str) -> Option<String> {
    match kind {
        FieldKind::Bool => Some(if current == "true" { "false" } else { "true" }.to_string()),
        FieldKind::ShellEnum => Some(shell_cycle_fwd(current)),
        FieldKind::Enum { variants } => Some(enum_cycle(variants, current, true)),
        _ => None,
    }
}

/// Editable text for a field: U64 fields are displayed with a unit suffix
/// (`30s`, `90d`) that must be removed; every other kind is edited verbatim.
fn strip_unit(kind: &FieldKind, s: &str) -> String {
    match kind {
        FieldKind::U64 => s.trim_end_matches(['s', 'd']).to_string(),
        _ => s.to_string(),
    }
}

// Collect known groups across config (Step 3)
fn collect_known_groups(config: &AppConfig, current: &[String]) -> (Vec<String>, Vec<bool>) {
    let available = shared::collect_groups(config, current);
    let checked: Vec<bool> = available.iter().map(|g| current.contains(g)).collect();
    (available, checked)
}

// input cursor helper for rendering (Step 10)
/// `prefix` then the active field, scrolled to fit `width` columns (B48).
fn input_cursor_line<'a>(
    input: &InputField,
    prefix: Span<'a>,
    style: Style,
    width: u16,
) -> Line<'a> {
    let avail = usize::from(width).saturating_sub(prefix.width());
    let mut spans = vec![prefix];
    spans.extend(input.cursor_spans(avail, style));
    Line::from(spans)
}

/// `~`-relative path, middle-elided with `…` to at most `max` columns.
fn short_path(p: &std::path::Path, max: usize) -> String {
    let full = p.display().to_string();
    let s = match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && full.starts_with(&home) => {
            format!("~{}", &full[home.len()..])
        }
        _ => full,
    };
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s;
    }
    if max < 2 {
        return "…".chars().take(max).collect();
    }
    let keep = max - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

#[cfg(test)]
mod tests {
    /// B82: breadcrumb path keeps both ends and fits the width.
    #[test]
    fn short_path_elides_middle() {
        let p = std::path::Path::new("/a/very/long/dir/config.toml");
        assert_eq!(super::short_path(p, 100), "/a/very/long/dir/config.toml");
        let s = super::short_path(p, 15);
        assert_eq!(s, "/a/very…ig.toml");
        assert_eq!(s.chars().count(), 15);
    }

    #[test]
    fn strip_unit_only_touches_u64_fields() {
        assert_eq!(strip_unit(&FieldKind::U64, "30s"), "30");
        assert_eq!(strip_unit(&FieldKind::U64, "90d"), "90");
        assert_eq!(strip_unit(&FieldKind::String, "prod"), "prod");
        assert_eq!(strip_unit(&FieldKind::String, "hosts"), "hosts");
        assert_eq!(strip_unit(&FieldKind::OptionalString, "50%"), "50%");
    }
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::{backend::TestBackend, Terminal};

    fn render_once(state: &mut ConfigTabState, config: &AppConfig) {
        // Create a 80x24 test terminal and render one frame.
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let theme = Theme::default_palette();
        terminal
            .draw(|f| {
                state.render(
                    Rect::new(0, 0, 80, 24),
                    f,
                    &theme,
                    config,
                    None,
                    false,
                    &HitMap::default(),
                )
            })
            .unwrap();
    }

    #[test]
    fn test_enum_cycle_forward() {
        assert_eq!(enum_cycle(&["a", "b", "c"], "a", true), "b");
        assert_eq!(enum_cycle(&["a", "b", "c"], "c", true), "a");
    }

    #[test]
    fn test_enum_cycle_backward() {
        assert_eq!(enum_cycle(&["a", "b", "c"], "c", false), "b");
        assert_eq!(enum_cycle(&["a", "b", "c"], "a", false), "c");
    }

    #[test]
    fn test_enum_cycle_unknown_defaults_to_first() {
        assert_eq!(enum_cycle(&["a", "b"], "z", true), "b");
    }

    #[test]
    fn test_enum_cycle_unknown_backward_defaults_to_last() {
        assert_eq!(enum_cycle(&["a", "b", "c"], "z", false), "c");
    }

    #[test]
    fn test_shell_cycle_fwd() {
        assert_eq!(shell_cycle_fwd("sh"), "powershell");
        assert_eq!(shell_cycle_fwd("powershell"), "cmd");
        assert_eq!(shell_cycle_fwd("cmd"), "sh");
    }

    #[test]
    fn test_shell_cycle_back() {
        assert_eq!(shell_cycle_back("sh"), "cmd");
        assert_eq!(shell_cycle_back("cmd"), "powershell");
        assert_eq!(shell_cycle_back("powershell"), "sh");
    }

    #[test]
    fn test_cycle_option_value_advances_each_option_kind() {
        assert_eq!(
            cycle_option_value(&FieldKind::Bool, "true").as_deref(),
            Some("false")
        );
        assert_eq!(
            cycle_option_value(&FieldKind::Bool, "false").as_deref(),
            Some("true")
        );
        assert_eq!(
            cycle_option_value(&FieldKind::ShellEnum, "sh").as_deref(),
            Some("powershell")
        );
        assert_eq!(
            cycle_option_value(
                &FieldKind::Enum {
                    variants: vec!["newest", "skip"]
                },
                "newest"
            )
            .as_deref(),
            Some("skip")
        );
    }

    #[test]
    fn test_cycle_option_value_none_for_non_option_kinds() {
        assert_eq!(cycle_option_value(&FieldKind::String, "x"), None);
        assert_eq!(cycle_option_value(&FieldKind::U64, "5"), None);
        assert_eq!(cycle_option_value(&FieldKind::VecString, "[a]"), None);
        assert_eq!(
            cycle_option_value(&FieldKind::CheckEnabled, "[online]"),
            None
        );
    }

    #[test]
    fn toggle_section_collapse_hides_children_and_keeps_cursor() {
        let mut config = AppConfig::default();
        for n in ["h1", "h2", "h3"] {
            config.host.push(Arc::new(HostEntry {
                name: n.to_string(),
                ssh_host: "1.1.1.1".to_string(),
                shell: ShellType::Sh,
                groups: vec![],
                proxy_jump: None,
            }));
        }
        let mut state = ConfigTabState::new(&config, None);
        // Focus the Hosts section header.
        let hosts_idx = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::SectionHosts))
            .unwrap();
        state.sidebar_vp.selected = hosts_idx;
        let expanded_len = state.items.len();

        // Collapse: the 3 host children disappear, cursor stays on the header.
        assert!(state.toggle_section_collapse(&config));
        assert!(state.collapsed.hosts);
        assert_eq!(state.items.len(), expanded_len - 3);
        assert!(!state
            .items
            .iter()
            .any(|i| matches!(i, SidebarItem::Host(_))));
        assert!(matches!(
            state.items.get(state.sidebar_vp.selected),
            Some(SidebarItem::SectionHosts)
        ));

        // Expand again: children return.
        assert!(state.toggle_section_collapse(&config));
        assert!(!state.collapsed.hosts);
        assert_eq!(state.items.len(), expanded_len);
    }

    #[test]
    fn toggle_section_collapse_noop_on_non_section() {
        let config = AppConfig::default();
        let mut state = ConfigTabState::new(&config, None);
        // Settings header is not collapsible.
        let settings_idx = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::SectionSettings))
            .unwrap();
        state.sidebar_vp.selected = settings_idx;
        assert!(!state.toggle_section_collapse(&config));
    }

    #[test]
    fn render_does_not_panic_empty_sync_paths() {
        let mut config = AppConfig::default();
        config.sync.push(SyncEntry {
            name: None,
            id: generate_entry_id("sync"),
            paths: vec![],
            recursive: false,
            mode: None,
            source: None,
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Sync(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state.start_edit_entry(&config);
        if let Some(ref mut form) = state.entry_form {
            let fi = form.fields.iter().position(|f| f.key == "paths").unwrap();
            form.vec_editor = Some(VecEditorState::new(fi, vec![]));
        } else {
            panic!("entry_form not set");
        }
        render_once(&mut state, &config);
    }

    #[test]
    fn render_does_not_panic_empty_skipped_hosts_direct_vec() {
        let config = AppConfig::default();
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::SectionSettings))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state.direct_vec_editor = Some(DirectEdit {
            sidebar_item: SidebarItem::SectionSettings,
            field_key: "skipped_hosts".to_string(),
            editor: VecEditorState::new(0, vec![]),
        });
        render_once(&mut state, &config);
    }

    #[test]
    fn render_does_not_panic_empty_check_enabled_direct_vec() {
        let mut config = AppConfig::default();
        config.check.push(CheckEntry {
            name: None,
            id: generate_entry_id("check"),
            enabled: vec![],
            path: vec![],
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Check(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state.direct_vec_editor = Some(DirectEdit {
            sidebar_item: state.items[sid].clone(),
            field_key: "enabled".to_string(),
            editor: VecEditorState::new(0, vec![]),
        });
        render_once(&mut state, &config);
    }

    #[test]
    fn snapshot_round_trip_no_form_no_popup() {
        let mut config = AppConfig::default();
        config.host.push(Arc::new(HostEntry {
            name: "h1".to_string(),
            ssh_host: "1.1.1.1".to_string(),
            shell: ShellType::Sh,
            groups: vec![],
            proxy_jump: None,
        }));
        config.host.push(Arc::new(HostEntry {
            name: "h2".to_string(),
            ssh_host: "2.2.2.2".to_string(),
            shell: ShellType::Sh,
            groups: vec![],
            proxy_jump: None,
        }));
        let mut state = ConfigTabState::new(&config, None);
        state.sidebar_vp.move_down();
        state.sidebar_vp.move_down();
        let captured_sidebar = state.sidebar_vp.selected;
        let snap = state.capture_selection(&config);
        state.sidebar_vp = Viewport::new();
        state.sidebar_vp.set_dims(state.items.len(), 0);
        state.restore_selection(snap, &config);
        assert_eq!(state.sidebar_vp.selected, captured_sidebar);
    }

    #[test]
    fn snapshot_clamps_when_entry_deleted() {
        let mut config = AppConfig::default();
        for i in 0..3 {
            config.host.push(Arc::new(HostEntry {
                name: format!("h{i}"),
                ssh_host: format!("{i}.{i}.{i}.{i}"),
                shell: ShellType::Sh,
                groups: vec![],
                proxy_jump: None,
            }));
        }
        let mut state = ConfigTabState::new(&config, None);
        let last = state.items.len() - 1;
        for _ in 0..last {
            state.sidebar_vp.move_down();
        }
        let snap = state.capture_selection(&config);
        config.host.pop();
        state.items = build_sidebar_items(&config, &state.collapsed);
        state.sidebar_vp = Viewport::new();
        state.sidebar_vp.set_dims(state.items.len(), 0);
        state.restore_selection(snap, &config);
        let expected = state.items.len().saturating_sub(1);
        assert_eq!(state.sidebar_vp.selected, expected);
    }

    #[test]
    fn snapshot_restores_by_entry_id_when_position_changes() {
        // E5: delete sync #2 of 3; cursor must land on the entry that took
        // position 2's *id* (i.e. the original #3), not on the entry that
        // now occupies position 2 (the original #1).
        let mut config = AppConfig::default();
        for i in 0..3 {
            config.sync.push(crate::config::schema::SyncEntry {
                name: Some(format!("s{i}")),
                id: format!("id-{i}"),
                paths: vec![format!("p{i}")],
                recursive: false,
                mode: None,
                source: None,
            });
        }
        let mut state = ConfigTabState::new(&config, None);
        // Walk to Sync #1 (id "id-1"): SectionSettings, SectionHosts,
        // SectionChecks, Check(0) (default), SectionSyncs, Sync(0), Sync(1).
        for _ in 0..6 {
            state.sidebar_vp.move_down();
        }
        let captured_idx = state.sidebar_vp.selected;
        assert!(matches!(
            state.items.get(captured_idx),
            Some(SidebarItem::Sync(1))
        ));
        let snap = state.capture_selection(&config);
        assert_eq!(snap.entry_key, Some(EntryKey::Id("id-1".into())));

        // Simulate reload after the user deleted the *first* sync entry.
        // The captured cursor was on Sync(1) → after deletion, the same
        // entry is now at Sync(0). Positional restore would land on Sync(1)
        // of the new list (which is the original Sync(2)). Identity restore
        // must land on Sync(0) of the new list (the original Sync(1)).
        config.sync.remove(0);
        state.items = build_sidebar_items(&config, &state.collapsed);
        state.sidebar_vp = Viewport::new();
        state.sidebar_vp.set_dims(state.items.len(), 0);
        state.restore_selection(snap, &config);

        // Find the sidebar index of Sync(0) in the rebuilt list.
        let expected = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Sync(0)))
            .unwrap();
        assert_eq!(
            state.sidebar_vp.selected, expected,
            "identity restore must land on the original Sync(1) entry"
        );
        // The landed entry's id matches what we captured.
        match state.items.get(state.sidebar_vp.selected) {
            Some(SidebarItem::Sync(i)) => {
                assert_eq!(config.sync.get(*i).map(|s| s.id.as_str()), Some("id-1"));
            }
            other => panic!("expected Sync(0) after restore, got {other:?}"),
        }
    }

    #[test]
    fn snapshot_restores_host_by_name() {
        // B4: hosts have no `id`; their name is the identity. Deleting another
        // host keeps the cursor on the same host, deleting the selected one
        // falls back to the same position (the next host).
        let mut config = AppConfig::default();
        for i in 0..5 {
            config.host.push(Arc::new(HostEntry {
                name: format!("h{i}"),
                ssh_host: format!("{i}.{i}.{i}.{i}"),
                shell: ShellType::Sh,
                groups: vec![],
                proxy_jump: None,
            }));
        }
        let rebuild = |state: &mut ConfigTabState, config: &AppConfig| {
            state.items = build_sidebar_items(config, &state.collapsed);
            state.sidebar_vp = Viewport::new();
            state.sidebar_vp.set_dims(state.items.len(), 0);
        };
        let host_at = |state: &ConfigTabState, config: &AppConfig| match state
            .items
            .get(state.sidebar_vp.selected)
        {
            Some(SidebarItem::Host(i)) => config.host[*i].name.clone(),
            other => panic!("expected a host row, got {other:?}"),
        };
        let mut state = ConfigTabState::new(&config, None);
        // SectionSettings, SectionHosts, Host(0) .. → Host(3) = "h3".
        for _ in 0..5 {
            state.sidebar_vp.move_down();
        }
        assert_eq!(host_at(&state, &config), "h3");
        let snap = state.capture_selection(&config);
        assert_eq!(snap.entry_key, Some(EntryKey::Host("h3".into())));

        // Delete host 2 of 5 ("h1"): the cursor stays on "h3".
        config.host.remove(1);
        rebuild(&mut state, &config);
        state.restore_selection(snap, &config);
        assert_eq!(host_at(&state, &config), "h3");

        // Delete the selected host: position fallback lands on the next one.
        let snap = state.capture_selection(&config);
        let idx = config.host.iter().position(|h| h.name == "h3").unwrap();
        config.host.remove(idx);
        rebuild(&mut state, &config);
        state.restore_selection(snap, &config);
        assert_eq!(host_at(&state, &config), "h4");
    }

    #[test]
    fn snapshot_clamps_on_empty_list() {
        // Spec §7.4 empty-list edge case: post-reload length 0 → cursor at 0, no panic.
        let mut config = AppConfig::default();
        config.host.push(Arc::new(HostEntry {
            name: "h1".to_string(),
            ssh_host: "1.1.1.1".to_string(),
            shell: ShellType::Sh,
            groups: vec![],
            proxy_jump: None,
        }));
        let mut state = ConfigTabState::new(&config, None);
        // Move cursor off zero.
        state.sidebar_vp.move_down();
        let snap = state.capture_selection(&config);
        // Simulate a reload that ends up with zero items.
        state.items = vec![];
        state.sidebar_vp = Viewport::new();
        state.sidebar_vp.set_dims(0, 0);
        state.restore_selection(snap, &config);
        assert_eq!(state.sidebar_vp.selected, 0);
    }

    #[test]
    fn snapshot_restores_entry_form_field_cursor() {
        let mut config = AppConfig::default();
        config.host.push(Arc::new(crate::config::schema::HostEntry {
            name: "h1".to_string(),
            ssh_host: "1.1.1.1".to_string(),
            shell: crate::config::schema::ShellType::Sh,
            groups: vec![],
            proxy_jump: None,
        }));
        let mut state = ConfigTabState::new(&config, None);
        let form = EntryFormState::new_host(&config.host[0]);
        state.entry_form = Some(form);
        // Move the field cursor inside the form to a non-zero position.
        if let Some(form) = state.entry_form.as_mut() {
            assert!(
                form.fields.len() >= 2,
                "host form should have multiple fields"
            );
            form.field_vp.set_dims(form.fields.len(), 0);
            form.field_vp.move_down();
            form.field_vp.move_down();
        }
        let captured_field = state
            .entry_form
            .as_ref()
            .map(|f| f.field_vp.selected)
            .unwrap();
        let snap = state.capture_selection(&config);
        // Simulate reload that resets the form's field cursor to 0.
        if let Some(form) = state.entry_form.as_mut() {
            form.field_vp = Viewport::new();
            form.field_vp.set_dims(form.fields.len(), 0);
        }
        state.restore_selection(snap, &config);
        let restored_field = state
            .entry_form
            .as_ref()
            .map(|f| f.field_vp.selected)
            .unwrap();
        assert_eq!(restored_field, captured_field);
    }

    #[test]
    fn snapshot_restores_in_form_vec_editor_cursor() {
        let mut config = AppConfig::default();
        config.sync.push(crate::config::schema::SyncEntry {
            name: Some("test".to_string()),
            id: "sync-test".to_string(),
            paths: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            recursive: false,
            mode: None,
            source: None,
        });
        let mut state = ConfigTabState::new(&config, None);
        let form = EntryFormState::new_sync(&config.sync[0]);
        state.entry_form = Some(form);
        let paths_field_idx = state
            .entry_form
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .position(|f| f.key == "paths")
            .expect("paths field must exist");
        if let Some(form) = state.entry_form.as_mut() {
            form.field_vp.selected = paths_field_idx;
            let mut ve = VecEditorState::new(
                paths_field_idx,
                vec!["a".to_string(), "b".to_string(), "c".to_string()],
            );
            ve.vp.set_dims(3, 0);
            ve.vp.move_down();
            ve.vp.move_down();
            form.vec_editor = Some(ve);
        }
        let captured_ve = state
            .entry_form
            .as_ref()
            .and_then(|f| f.vec_editor.as_ref())
            .map(|ve| ve.vp.selected)
            .unwrap();
        assert_eq!(captured_ve, 2);
        let snap = state.capture_selection(&config);
        // Reset the vec editor's cursor to 0.
        if let Some(form) = state.entry_form.as_mut() {
            if let Some(ve) = form.vec_editor.as_mut() {
                ve.vp = Viewport::new();
                ve.vp.set_dims(ve.items.len(), 0);
            }
        }
        state.restore_selection(snap, &config);
        let restored_ve = state
            .entry_form
            .as_ref()
            .and_then(|f| f.vec_editor.as_ref())
            .map(|ve| ve.vp.selected)
            .unwrap();
        assert_eq!(restored_ve, captured_ve);
    }

    #[test]
    fn snapshot_vec_editor_field_index_guard_prevents_wrong_apply() {
        let mut config = AppConfig::default();
        config.sync.push(crate::config::schema::SyncEntry {
            name: Some("test".to_string()),
            id: "sync-test".to_string(),
            paths: vec!["a".to_string(), "b".to_string()],
            recursive: false,
            mode: None,
            source: None,
        });
        let mut state = ConfigTabState::new(&config, None);
        let form = EntryFormState::new_sync(&config.sync[0]);
        state.entry_form = Some(form);
        let paths_idx = state
            .entry_form
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .position(|f| f.key == "paths")
            .unwrap();
        let other_idx = state
            .entry_form
            .as_ref()
            .unwrap()
            .fields
            .iter()
            .position(|f| f.key == "recursive")
            .unwrap();
        assert_ne!(paths_idx, other_idx);
        // Capture with vec_editor on `paths` at cursor 1.
        if let Some(form) = state.entry_form.as_mut() {
            let mut ve = VecEditorState::new(paths_idx, vec!["a".to_string(), "b".to_string()]);
            ve.vp.set_dims(2, 0);
            ve.vp.move_down();
            form.vec_editor = Some(ve);
        }
        let snap = state.capture_selection(&config);
        // Between capture and restore, the form's vec_editor switches to another field.
        if let Some(form) = state.entry_form.as_mut() {
            form.vec_editor = Some(VecEditorState::new(
                other_idx,
                vec!["g1".to_string(), "g2".to_string()],
            ));
        }
        state.restore_selection(snap, &config);
        // Restored cursor must remain 0 — guard rejected the cross-field apply.
        let ve_sel = state
            .entry_form
            .as_ref()
            .and_then(|f| f.vec_editor.as_ref())
            .map(|ve| ve.vp.selected)
            .unwrap();
        assert_eq!(ve_sel, 0, "guard must prevent cross-field cursor apply");
    }

    #[test]
    fn snapshot_restores_direct_vec_editor_cursor() {
        let mut config = AppConfig::default();
        config.settings.skipped_hosts = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let mut state = ConfigTabState::new(&config, None);
        let mut dve = DirectEdit {
            sidebar_item: SidebarItem::SectionSettings,
            field_key: "skipped_hosts".to_string(),
            editor: VecEditorState::new(0, vec!["a".to_string(), "b".to_string(), "c".to_string()]),
        };
        dve.editor.vp.set_dims(3, 0);
        dve.editor.vp.move_down();
        dve.editor.vp.move_down();
        state.direct_vec_editor = Some(dve);
        let snap = state.capture_selection(&config);
        if let Some(dve) = state.direct_vec_editor.as_mut() {
            dve.editor.vp = Viewport::new();
            dve.editor.vp.set_dims(dve.editor.items.len(), 0);
        }
        state.restore_selection(snap, &config);
        let restored = state
            .direct_vec_editor
            .as_ref()
            .map(|d| d.editor.vp.selected)
            .unwrap();
        assert_eq!(restored, 2);
    }

    // ── New tests covering the unified-schema refactor (2026-05-21) ──────────
    //
    // These reproduce the three production bugs that the refactor targets:
    //   1. Hosts/Checks/Syncs Vec edits via direct popup were silently dropped
    //   2. Cursor jumped to first row after entry-form commit (sidebar)
    //   3. Cursor jumped to first row after direct popup commit (field_vp)

    fn make_host_config() -> AppConfig {
        let mut c = AppConfig::default();
        c.host.push(Arc::new(HostEntry {
            name: "h1".into(),
            ssh_host: "1.2.3.4".into(),
            shell: ShellType::Sh,
            groups: vec!["old".into()],
            proxy_jump: None,
        }));
        c
    }

    #[test]
    fn direct_popup_commit_persists_host_groups() {
        let mut config = make_host_config();
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Host(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        // Simulate: open direct vec editor on "groups" field (index 3 in host_fields)
        state.direct_vec_editor = Some(DirectEdit {
            sidebar_item: state.items[sid].clone(),
            field_key: "groups".to_string(),
            editor: VecEditorState::new(3, vec!["a".into(), "b".into()]),
        });
        // Commit via the same code path the 's' key takes.
        state.commit_direct_popup_field(state.items[sid].clone(), 3, "[a, b]", &mut config);
        // The Vec field MUST be written through to config (the original bug).
        assert_eq!(config.host[0].groups, vec!["a", "b"]);
    }

    #[test]
    fn direct_popup_commit_preserves_field_vp_cursor() {
        let mut config = make_host_config();
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Host(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state
            .field_vp
            .set_dims(host_fields(&config.host[0]).len(), 0);
        // Move field cursor to "groups" (index 3) before opening popup.
        state.field_vp.selected = 3;

        state.direct_vec_editor = Some(DirectEdit {
            sidebar_item: state.items[sid].clone(),
            field_key: "groups".to_string(),
            editor: VecEditorState::new(3, vec!["x".into()]),
        });
        state.commit_direct_popup_field(state.items[sid].clone(), 3, "[x]", &mut config);
        state.direct_vec_editor = None;
        // Snapshot must have been captured by commit_direct_popup_field's mark_dirty.
        let snap = state.consume_pending_snapshot().expect("snapshot captured");
        assert_eq!(
            snap.field_vp_idx, 3,
            "snapshot must remember field_vp cursor"
        );

        // Simulate save_config's reload+restore (without touching disk).
        state.reload(&config, None);
        state.restore_selection(snap, &config);
        assert_eq!(
            state.field_vp.selected, 3,
            "field cursor must stay on the edited row, not jump to 0"
        );
    }

    #[test]
    fn entry_form_commit_preserves_sidebar_cursor() {
        let mut config = make_host_config();
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Host(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        // Open entry form (edit-in-place via `e`).
        state.entry_form = Some(EntryFormState::new_host(&config.host[0]));
        if let Some(form) = state.entry_form.as_mut() {
            form.edit_index = Some(0);
        }
        // Commit (== pressing 's' in the form).
        state.commit_entry_form(&mut config);
        let snap = state.consume_pending_snapshot().expect("snapshot captured");
        assert_eq!(snap.sidebar_idx, sid);

        state.reload(&config, None);
        state.restore_selection(snap, &config);
        assert_eq!(
            state.sidebar_vp.selected, sid,
            "sidebar cursor must stay on the edited entry, not jump to 0"
        );
    }

    #[test]
    fn check_enabled_via_direct_popup_persists() {
        let mut config = AppConfig::default();
        config.check.push(CheckEntry {
            name: None,
            id: generate_entry_id("check"),
            enabled: vec![],
            path: vec![],
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|i| matches!(i, SidebarItem::Check(_)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        // enabled is index 1 in check_fields (name is index 0).
        state.direct_group_picker = Some(DirectEdit {
            sidebar_item: state.items[sid].clone(),
            field_key: "enabled".to_string(),
            editor: GroupPickerState::new(
                1,
                vec!["online".into(), "cpu_load".into()],
                vec![true, true],
                vec![],
                false,
            ),
        });
        state.commit_direct_popup_field(
            state.items[sid].clone(),
            1,
            "[online, cpu_load]",
            &mut config,
        );
        assert_eq!(config.check[0].enabled, vec!["online", "cpu_load"]);
    }

    /// Set the open entry form's `name` field display value.
    fn set_form_name(state: &mut ConfigTabState, name: &str) {
        let form = state.entry_form.as_mut().unwrap();
        let f = form.fields.iter_mut().find(|f| f.key == "name").unwrap();
        f.display_value = name.to_string();
    }

    #[test]
    fn commit_rejects_empty_check_name() {
        let mut config = AppConfig::default();
        config.check.clear(); // test needs an empty list
        let mut state = ConfigTabState::new(&config, None);
        state.start_add_entry(EntryFormKind::Check);
        set_form_name(&mut state, "   ");
        state.commit_entry_form(&mut config);
        assert!(state.entry_form.is_some(), "form stays open on empty name");
        assert!(state.pending_error.is_some());
        assert!(config.check.is_empty());
    }

    #[test]
    fn commit_rejects_duplicate_sync_name() {
        let mut config = AppConfig::default();
        config.sync.push(crate::config::schema::SyncEntry {
            name: Some("alpha".to_string()),
            id: "sync-a".to_string(),
            paths: vec!["x".to_string()],
            recursive: false,
            mode: None,
            source: None,
        });
        let mut state = ConfigTabState::new(&config, None);
        state.start_add_entry(EntryFormKind::Sync);
        set_form_name(&mut state, "alpha");
        state.commit_entry_form(&mut config);
        assert!(state.entry_form.is_some(), "form stays open on duplicate");
        assert!(state.pending_error.is_some());
        assert_eq!(config.sync.len(), 1);
    }

    #[test]
    fn commit_accepts_unique_nonempty_name() {
        let mut config = AppConfig::default();
        config.check.clear(); // test needs an empty list to check final len == 1
        let mut state = ConfigTabState::new(&config, None);
        state.start_add_entry(EntryFormKind::Check);
        set_form_name(&mut state, "beta");
        state.commit_entry_form(&mut config);
        assert!(state.entry_form.is_none(), "form closes on success");
        assert!(state.pending_error.is_none());
        assert_eq!(config.check.len(), 1);
        assert_eq!(config.check[0].name.as_deref(), Some("beta"));
    }

    #[test]
    fn commit_allows_editing_entry_keeping_its_own_name() {
        let mut config = AppConfig::default();
        config.check.clear(); // start clean, add our own entry only
        config.check.push(crate::config::schema::CheckEntry {
            name: Some("gamma".to_string()),
            id: "check-g".to_string(),
            enabled: vec![],
            path: vec![],
        });
        let mut state = ConfigTabState::new(&config, None);
        let mut form = EntryFormState::new_check(&config.check[0]);
        form.edit_index = Some(0);
        state.entry_form = Some(form);
        set_form_name(&mut state, "gamma");
        state.commit_entry_form(&mut config);
        assert!(state.entry_form.is_none());
        assert!(state.pending_error.is_none());
        assert_eq!(config.check.len(), 1);
    }

    #[test]
    fn inline_name_validation_rejects_empty_and_duplicate() {
        let mut config = AppConfig::default();
        config.check.clear(); // start clean so indices are predictable
        config.check.push(crate::config::schema::CheckEntry {
            name: Some("a".to_string()),
            id: "c-a".to_string(),
            enabled: vec![],
            path: vec![],
        });
        config.check.push(crate::config::schema::CheckEntry {
            name: Some("b".to_string()),
            id: "c-b".to_string(),
            enabled: vec![],
            path: vec![],
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|it| matches!(it, SidebarItem::Check(1)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state.editing_field_index = 0; // the "name" field

        assert!(state.validate_inline_name("", &config).is_some());
        assert!(state.validate_inline_name("a", &config).is_some());
        assert!(state.validate_inline_name("b", &config).is_none()); // own name
        assert!(state.validate_inline_name("c", &config).is_none()); // unique
    }

    #[test]
    fn inline_name_validation_covers_hosts() {
        let mut config = AppConfig::default();
        config.host = ["a", "b"]
            .map(|n| {
                std::sync::Arc::new(crate::config::schema::HostEntry {
                    name: n.to_string(),
                    ssh_host: n.to_string(),
                    shell: crate::config::schema::ShellType::Sh,
                    groups: vec![],
                    proxy_jump: None,
                })
            })
            .to_vec();
        let mut state = ConfigTabState::new(&config, None);
        state.sidebar_vp.selected = state
            .items
            .iter()
            .position(|it| matches!(it, SidebarItem::Host(1)))
            .unwrap();
        state.editing_field_index = 0; // the "name" field

        assert!(state.validate_inline_name("", &config).is_some());
        assert!(state.validate_inline_name("a", &config).is_some());
        assert!(state.validate_inline_name("b", &config).is_none()); // own name
    }

    #[test]
    fn inline_name_validation_ignores_non_name_fields() {
        let mut config = AppConfig::default();
        config.sync.push(crate::config::schema::SyncEntry {
            name: Some("s1".to_string()),
            id: "s-1".to_string(),
            paths: vec!["p".to_string()],
            recursive: false,
            mode: None,
            source: None,
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|it| matches!(it, SidebarItem::Sync(0)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        // `source` field (not "name") → never validated, even when empty.
        let source_idx = sync_fields(&config.sync[0])
            .iter()
            .position(|f| f.key == "source")
            .unwrap();
        state.editing_field_index = source_idx;
        assert!(state.validate_inline_name("", &config).is_none());
    }
    #[test]
    fn breadcrumb_stale_index_does_not_panic() {
        let config = AppConfig::default(); // host, check, sync are empty
        let mut state = ConfigTabState::new(&config, None);
        state.zone = ConfigZone::FieldTable;

        // Host with stale index
        state.items = vec![SidebarItem::Host(99)];
        state.sidebar_vp.selected = 0;
        let crumb = state.breadcrumb(&config);
        assert_eq!(crumb, "Config > Hosts > ? > ?");

        // Check with stale index
        state.items = vec![SidebarItem::Check(99)];
        state.sidebar_vp.selected = 0;
        let crumb = state.breadcrumb(&config);
        assert_eq!(crumb, "Config > Checks > Check #100 > ?");

        // Sync with stale index
        state.items = vec![SidebarItem::Sync(99)];
        state.sidebar_vp.selected = 0;
        let crumb = state.breadcrumb(&config);
        assert_eq!(crumb, "Config > Syncs > Sync #100 > ?");
    }
    #[test]
    fn path_rows_are_readonly_and_cannot_activate_inline_edit() {
        let mut config = AppConfig::default();
        config.check.clear();
        config.check.push(crate::config::schema::CheckEntry {
            name: Some("c1".to_string()),
            id: "c-1".to_string(),
            enabled: vec![],
            path: vec![crate::config::schema::CheckPath {
                label: "app".to_string(),
                path: "/var/app".to_string(),
            }],
        });
        let mut state = ConfigTabState::new(&config, None);
        let sid = state
            .items
            .iter()
            .position(|it| matches!(it, SidebarItem::Check(0)))
            .unwrap();
        state.sidebar_vp.selected = sid;
        state.zone = ConfigZone::FieldTable;

        let fields = state.current_descriptors(&config);
        let path_idx = fields.iter().position(|f| f.key == "path:0").unwrap();
        assert!(!fields[path_idx].editable);
        assert!(fields[path_idx].display_value.contains("(read-only)"));

        state.field_vp.selected = path_idx;
        assert!(!state.activate_inline_edit(&config));
        assert!(state.editing_field.is_none());
    }

    #[test]
    fn numeric_settings_bad_input_shows_error_and_keeps_editor_open() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut config = AppConfig::default();
        let orig_timeout = config.settings.default_timeout;
        let mut state = ConfigTabState::new(&config, None);
        state.sidebar_vp.selected = 0;
        state.zone = ConfigZone::FieldTable;

        state.field_vp.selected = 0;
        assert!(state.activate_inline_edit(&config));
        assert!(state.editing_field.is_some());
        if let Some(input) = &mut state.editing_field {
            input.value = "abc".to_string();
        }

        let enter_key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let handled = state.handle_key(enter_key, &mut config);
        assert!(handled);

        assert!(
            state.editing_field.is_some(),
            "editor must stay open on bad number"
        );
        assert_eq!(
            state.editing_field.as_ref().unwrap().mode,
            InputMode::Active
        );
        assert!(state.pending_error.is_some());
        assert_eq!(config.settings.default_timeout, orig_timeout);
    }

    fn press(state: &mut ConfigTabState, config: &mut AppConfig, code: KeyCode) {
        state.handle_key(
            KeyEvent::new(code, crossterm::event::KeyModifiers::NONE),
            config,
        );
    }

    /// B79: a bare Enter never confirms a delete; `y` does. Discard still takes Enter.
    #[test]
    fn delete_confirm_needs_y_not_enter() {
        let mut config = AppConfig::default();
        let mut state = ConfigTabState::new(&config, None);
        let delete = || ConfirmState {
            prompt: "Delete host \"a\"?".to_string(),
            action: ConfirmAction::DeleteEntry {
                kind: EntryFormKind::Host,
                index: 0,
            },
            hints: "[y] Delete   [n/Esc] Cancel",
        };
        state.confirm = Some(delete());
        press(&mut state, &mut config, KeyCode::Enter);
        assert!(state.confirm.is_some() && state.pending_delete.is_none());
        press(&mut state, &mut config, KeyCode::Char('y'));
        assert!(state.confirm.is_none() && state.pending_delete.is_some());

        state.confirm = Some(ConfirmState {
            prompt: "Discard unsaved changes?".to_string(),
            action: ConfirmAction::DiscardDirty,
            hints: "[y/Enter] Yes   [n/Esc] No",
        });
        press(&mut state, &mut config, KeyCode::Enter);
        assert!(state.confirm.is_none());
    }
    /// B46: the entry-form vec editor and the direct popup obey one rule —
    /// Esc discards the edit, `s` saves it.
    #[test]
    fn vec_editors_share_esc_discards_s_saves() {
        // Entry form (sync `paths`).
        let mut config = AppConfig::default();
        config.sync.push(crate::config::schema::SyncEntry {
            name: Some("t".to_string()),
            id: "sync-t".to_string(),
            paths: vec!["a".to_string()],
            recursive: false,
            mode: None,
            source: None,
        });
        let open_form = |state: &mut ConfigTabState, config: &AppConfig| {
            let mut form = EntryFormState::new_sync(&config.sync[0]);
            let idx = form.fields.iter().position(|f| f.key == "paths").unwrap();
            form.vec_editor = Some(VecEditorState::new(idx, vec!["a".to_string()]));
            state.entry_form = Some(form);
            idx
        };
        let mut state = ConfigTabState::new(&config, None);
        let idx = open_form(&mut state, &config);
        press(&mut state, &mut config, KeyCode::Char('d'));
        press(&mut state, &mut config, KeyCode::Esc);
        let form = state.entry_form.as_ref().unwrap();
        assert!(form.vec_editor.is_none(), "Esc closes the editor");
        assert_eq!(form.fields[idx].display_value, "[a]", "Esc discards");
        assert!(!form.dirty);

        let idx = open_form(&mut state, &config);
        press(&mut state, &mut config, KeyCode::Char('d'));
        press(&mut state, &mut config, KeyCode::Char('s'));
        let form = state.entry_form.as_ref().unwrap();
        assert!(form.vec_editor.is_none());
        assert_eq!(form.fields[idx].display_value, "(none)", "s saves");
        assert!(form.dirty);

        // Direct popup (settings `skipped_hosts`).
        let mut config = AppConfig::default();
        config.settings.skipped_hosts = vec!["x".to_string()];
        let mut state = ConfigTabState::new(&config, None);
        let skipped_idx = settings_fields(&config.settings)
            .iter()
            .position(|f| f.key == "skipped_hosts")
            .unwrap();
        let open_direct = |state: &mut ConfigTabState| {
            state.direct_vec_editor = Some(DirectEdit {
                sidebar_item: SidebarItem::SectionSettings,
                field_key: "skipped_hosts".to_string(),
                editor: VecEditorState::new(skipped_idx, vec!["x".to_string()]),
            });
        };
        open_direct(&mut state);
        press(&mut state, &mut config, KeyCode::Char('d'));
        press(&mut state, &mut config, KeyCode::Esc);
        assert!(state.direct_vec_editor.is_none());
        assert_eq!(
            config.settings.skipped_hosts,
            vec!["x".to_string()],
            "Esc discards"
        );
        open_direct(&mut state);
        press(&mut state, &mut config, KeyCode::Char('d'));
        press(&mut state, &mut config, KeyCode::Char('s'));
        assert!(state.direct_vec_editor.is_none());
        assert!(config.settings.skipped_hosts.is_empty(), "s saves");
    }

    /// B46: a form taller than the popup scrolls with a sticky cursor instead
    /// of pinning the selected row to the top.
    #[test]
    fn entry_form_scrolls_with_sticky_cursor() {
        let mut config = AppConfig::default();
        let mut state = ConfigTabState::new(&config, None);
        state.entry_form = Some(EntryFormState::new_sync(
            &crate::config::schema::SyncEntry {
                name: Some("t".to_string()),
                id: "sync-t".to_string(),
                paths: vec![],
                recursive: false,
                mode: None,
                source: None,
            },
        ));
        let fields = state.entry_form.as_ref().unwrap().fields.len();
        // A terminal so short the form's list gets fewer rows than fields.
        let mut term = Terminal::new(TestBackend::new(80, 9)).unwrap();
        let theme = Theme::default_palette();
        term.draw(|f| {
            state.render(
                Rect::new(0, 0, 80, 9),
                f,
                &theme,
                &config,
                None,
                false,
                &HitMap::default(),
            )
        })
        .unwrap();
        let rows = state.form_list_height.get();
        assert!(rows > 0 && rows < fields, "rows={rows} fields={fields}");
        for _ in 0..fields {
            press(&mut state, &mut config, KeyCode::Down);
        }
        let vp = &state.entry_form.as_ref().unwrap().field_vp;
        assert_eq!(vp.selected, fields - 1);
        assert_eq!(
            vp.scroll_y,
            fields - rows,
            "cursor sticks to the last visible row"
        );
        press(&mut state, &mut config, KeyCode::Up);
        let vp = &state.entry_form.as_ref().unwrap().field_vp;
        assert_eq!(
            vp.scroll_y,
            fields - rows,
            "moving up inside the window does not scroll"
        );
    }

    /// The rows of the popup whose title contains `title`: its text, then the
    /// highlighted (`R`) and dimmed (`D`) parts of each row.
    fn popup_rows(state: &mut ConfigTabState, config: &AppConfig, title: &str) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let theme = Theme::default_palette();
        terminal
            .draw(|f| {
                let area = Rect::new(0, 0, 80, 24);
                state.render(area, f, &theme, config, None, false, &HitMap::default())
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let row = |y: u16| -> Vec<&str> { (0..80).map(|x| buf[(x, y)].symbol()).collect() };
        let (top, x0, x1) = (0..24)
            .find_map(|y| {
                let cells = row(y);
                let at = (0..80).find(|&x| cells[x..].concat().starts_with(title))?;
                let x0 = (0..at).rev().find(|&x| cells[x] == "┌")?;
                let x1 = (at..80).find(|&x| cells[x] == "┐")?;
                Some((y, x0, x1))
            })
            .unwrap_or_else(|| panic!("no popup titled {title}"));
        let mut out = Vec::new();
        for y in top + 1..24 {
            if row(y)[x0] == "└" {
                break;
            }
            let pick = |keep: &dyn Fn(&ratatui::buffer::Cell) -> bool| -> String {
                (x0 + 1..x1)
                    .filter(|&x| keep(&buf[(x as u16, y)]))
                    .map(|x| buf[(x as u16, y)].symbol())
                    .collect::<String>()
                    .trim()
                    .to_string()
            };
            let mut line = pick(&|_| true);
            let reversed = pick(&|c| c.modifier.contains(Modifier::REVERSED));
            let dim = pick(&|c| c.fg == theme.border_inactive && c.symbol() != " ");
            if !reversed.is_empty() {
                line += &format!(" R<{reversed}>");
            }
            if !dim.is_empty() {
                line += &format!(" D<{dim}>");
            }
            if !line.is_empty() {
                out.push(line);
            }
        }
        out
    }

    /// Open the editor of `key` in the direct popup or in the entry form.
    fn open_editor(config: &mut AppConfig, key: &str, entry: &str, form: bool) -> ConfigTabState {
        let mut state = ConfigTabState::new(config, None);
        state.sidebar_vp.selected = state
            .items
            .iter()
            .position(|i| match i {
                SidebarItem::Host(_) => entry == "Host",
                SidebarItem::Check(_) => entry == "Check",
                SidebarItem::Sync(_) => entry == "Sync",
                _ => false,
            })
            .unwrap();
        if form {
            state.start_edit_entry(config);
            let f = state.entry_form.as_mut().unwrap();
            f.field_vp.selected = f.fields.iter().position(|d| d.key == key).unwrap();
        } else {
            state.zone = ConfigZone::FieldTable;
            state.field_vp.selected = state
                .current_descriptors(config)
                .iter()
                .position(|d| d.key == key)
                .unwrap();
        }
        press(&mut state, config, KeyCode::Enter);
        state
    }

    fn editor_config() -> AppConfig {
        let mut config = make_host_config();
        config.check.push(CheckEntry {
            name: Some("c".into()),
            id: generate_entry_id("check"),
            enabled: vec!["online".into()],
            path: vec![],
        });
        config
    }

    /// B116: what the editors show and save, from either way of opening them.
    fn editor_dump() -> String {
        let mut out = String::new();
        for form in [false, true] {
            let mut config = editor_config();
            config.sync.push(SyncEntry {
                name: Some("s".into()),
                id: generate_entry_id("sync"),
                paths: vec!["~/a".into(), "~/b".into()],
                recursive: false,
                mode: None,
                source: None,
            });
            for (key, sidebar) in [("groups", "Host"), ("enabled", "Check"), ("paths", "Sync")] {
                let mut state = open_editor(&mut config, key, sidebar, form);
                let title = match (form, key) {
                    (false, "paths") => " Edit: ",
                    (false, _) => " Pick: ",
                    (true, _) => " Add/Edit ",
                };
                let mut dump = |state: &mut ConfigTabState, config: &AppConfig, step: &str| {
                    out += &format!("== form={form} {key} {step}\n");
                    for row in popup_rows(state, config, title) {
                        out += &row;
                        out += "\n";
                    }
                };
                dump(&mut state, &config, "open");
                if key != "enabled" {
                    press(&mut state, &mut config, KeyCode::Char('a'));
                    press(&mut state, &mut config, KeyCode::Char('z'));
                    dump(&mut state, &config, "adding");
                    press(&mut state, &mut config, KeyCode::Enter);
                    dump(&mut state, &config, "added");
                }
            }
        }
        out
    }

    const EDITORS_LOOK: &str = r#"
== form=false groups open
(Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old R<◉ old>
== form=false groups adding
(Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old R<◉ old>
New group: z
== form=false groups added
(Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old
◉ z R<◉ z>
== form=false enabled open
(Space:toggle  Enter/s:apply  Esc:cancel)
◉ online  — Check if host is online R<◉ online> D<—Checkifhostisonline>
◉ system_info  — System info (uname / systeminfo) D<—Systeminfo(uname/systeminfo)>
◉ cpu_arch  — CPU architecture D<—CPUarchitecture>
◉ memory  — Memory usage D<—Memoryusage>
◉ swap  — Swap usage D<—Swapusage>
◉ disk  — Disk usage D<—Diskusage>
◉ cpu_load  — CPU load D<—CPUload>
◉ network  — Network interface info D<—Networkinterfaceinfo>
◉ battery  — Battery status D<—Batterystatus>
◉ ip_address  — IP address D<—IPaddress>
== form=false paths open
(a:add  d:del  s:save  Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
== form=false paths adding
(a:add  d:del  s:save  Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
New: z
== form=false paths added
(a:add  d:del  s:save  Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
z
== form=true groups open
Pick groups  (Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old R<◉ old>
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true groups adding
Pick groups  (Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old R<◉ old>
New group: z
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true groups added
Pick groups  (Space:toggle  a:add  Enter/s:apply  Esc:cancel)
◉ old
◉ z R<◉ z>
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true enabled open
Editing: enabled  (Space:toggle  Enter/s:apply  Esc:cancel)
◉ online  — Check if host is online R<◉ online> D<—Checkifhostisonline>
◉ system_info  — System info (uname / systeminfo) D<—Systeminfo(uname/systeminfo)>
◉ cpu_arch  — CPU architecture D<—CPUarchitecture>
◉ memory  — Memory usage D<—Memoryusage>
◉ swap  — Swap usage D<—Swapusage>
◉ disk  — Disk usage D<—Diskusage>
◉ cpu_load  — CPU load D<—CPUload>
◉ network  — Network interface info D<—Networkinterfaceinfo>
◉ battery  — Battery status D<—Batterystatus>
◉ ip_address  — IP address D<—IPaddress>
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true paths open
Editing: paths (a:add d:del s:save Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true paths adding
Editing: paths (a:add d:del s:save Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
New: z
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
== form=true paths added
Editing: paths (a:add d:del s:save Esc:cancel)
▶ ~/a R<▶ ~/a>
~/b
z
[Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel D<[Enter/e]Edit[Space]Cycleoption[s]Save[Esc]Cancel>
"#;

    #[test]
    fn editors_look() {
        assert_eq!(editor_dump(), EDITORS_LOOK.trim_start());
    }
}
