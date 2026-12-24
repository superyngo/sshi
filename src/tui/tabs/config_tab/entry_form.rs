//! The add / edit form of a `host`, `check` or `sync` entry.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryFormKind {
    Host,
    Check,
    Sync,
}

#[derive(Debug)]
pub struct EntryFormState {
    pub kind: EntryFormKind,
    pub edit_index: Option<usize>,
    pub fields: Vec<FieldDescriptor>,
    pub field_vp: Viewport,
    pub active_input: Option<usize>,
    pub input: InputField,
    pub vec_editor: Option<VecEditorState>,
    pub group_picker: Option<GroupPickerState>,
    pub dirty: bool,
}

impl EntryFormState {
    pub fn new_host(template: &HostEntry) -> Self {
        let fields = host_fields(template);
        let count = fields.len();
        let mut vp = Viewport::new();
        vp.set_dims(count, 0);
        Self {
            kind: EntryFormKind::Host,
            edit_index: None,
            fields,
            field_vp: vp,
            active_input: None,
            input: InputField::new(""),
            vec_editor: None,
            group_picker: None,
            dirty: false,
        }
    }

    pub fn new_check(template: &CheckEntry) -> Self {
        let fields = check_fields(template);
        let count = fields.len();
        let mut vp = Viewport::new();
        vp.set_dims(count, 0);
        Self {
            kind: EntryFormKind::Check,
            edit_index: None,
            fields,
            field_vp: vp,
            active_input: None,
            input: InputField::new(""),
            vec_editor: None,
            group_picker: None,
            dirty: false,
        }
    }

    pub fn new_sync(template: &SyncEntry) -> Self {
        let fields = sync_fields(template);
        let count = fields.len();
        let mut vp = Viewport::new();
        vp.set_dims(count, 0);
        Self {
            kind: EntryFormKind::Sync,
            edit_index: None,
            fields,
            field_vp: vp,
            active_input: None,
            input: InputField::new(""),
            vec_editor: None,
            group_picker: None,
            dirty: false,
        }
    }
}

impl ConfigTabState {
    pub(super) fn handle_entry_form_key(&mut self, key: KeyEvent, config: &mut AppConfig) -> bool {
        // Confirm dialog overlays the form — route to it first.
        if self.confirm.is_some() {
            return self.handle_confirm_key(key);
        }

        // Sub-editors inside the form share their key map and Esc rule with
        // the direct popups (`list_editor_key` / `picker_key`, B46).
        let height = self.editor_list_height.get();
        if let Some(mut ve) = self.entry_form.as_mut().and_then(|f| f.vec_editor.take()) {
            let outcome = list_editor_key(&mut ve, key, height);
            if let Some(form) = self.entry_form.as_mut() {
                match outcome {
                    EditorOutcome::Continue => form.vec_editor = Some(ve),
                    EditorOutcome::Commit(display) => {
                        form.fields[ve.field_index].display_value = display;
                        form.dirty = true;
                    }
                    EditorOutcome::Cancel => {}
                }
            }
            return true;
        }
        if let Some(mut gp) = self.entry_form.as_mut().and_then(|f| f.group_picker.take()) {
            let outcome = picker_key(&mut gp, key, height);
            if let Some(form) = self.entry_form.as_mut() {
                match outcome {
                    EditorOutcome::Continue => form.group_picker = Some(gp),
                    EditorOutcome::Commit(display) => {
                        form.fields[gp.field_index].display_value = display;
                        form.dirty = true;
                    }
                    EditorOutcome::Cancel => {}
                }
            }
            return true;
        }

        let Some(form) = self.entry_form.as_mut() else {
            return false;
        };

        if let Some(idx) = form.active_input {
            let is_cancel = key.code == KeyCode::Esc;
            form.input.handle_key(key);
            if form.input.mode == InputMode::Normal {
                form.fields[idx].display_value = form.input.value.clone();
                if !is_cancel {
                    form.dirty = true;
                }
                form.active_input = None;
            }
            return true;
        }

        // The field list's real on-screen height (set by `render_entry_form`)
        // so the cursor scrolls with the list instead of pinning to the top.
        let rows = form.fields.len();
        form.field_vp.set_dims(rows, self.form_list_height.get());
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                form.field_vp.move_up();
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                form.field_vp.move_down();
                true
            }
            KeyCode::Char(' ') => {
                // Space cycles any option field (Bool, ShellEnum,
                // Enum); Left/Right are left free for navigation.
                let idx = form.field_vp.selected;
                if idx < form.fields.len() && form.fields[idx].editable {
                    if let Some(new_val) =
                        cycle_option_value(&form.fields[idx].kind, &form.fields[idx].display_value)
                    {
                        form.fields[idx].display_value = new_val;
                        form.dirty = true;
                        return true;
                    }
                }
                false
            }
            KeyCode::Char('e') | KeyCode::Enter => {
                let idx = form.field_vp.selected;
                if idx < form.fields.len() {
                    let field = &form.fields[idx];
                    if field.editable {
                        if let Some(new_val) = cycle_option_value(&field.kind, &field.display_value)
                        {
                            form.fields[idx].display_value = new_val;
                            form.dirty = true;
                            return true;
                        }
                        match open_field_editor(idx, field, config) {
                            Some(FieldEditor::List(ve)) => form.vec_editor = Some(ve),
                            Some(FieldEditor::Picker(gp)) => form.group_picker = Some(gp),
                            None => {
                                let raw = strip_unit(&field.kind, &field.display_value);
                                form.input = InputField::new(&raw);
                                form.input.activate();
                                form.active_input = Some(idx);
                            }
                        }
                    }
                }
                true
            }
            KeyCode::Char('s') => {
                // commit_entry_form already marks dirty (sets pending_save +
                // captures snapshot) and takes self.entry_form.
                self.commit_entry_form(config);
                true
            }
            KeyCode::Esc => {
                if form.dirty {
                    self.confirm = Some(ConfirmState {
                        prompt: "Discard unsaved changes?".to_string(),
                        action: ConfirmAction::DiscardDirty,
                        hints: "[y/Enter] Yes   [n/Esc] No",
                    });
                } else {
                    self.entry_form = None;
                }
                true
            }
            _ => false,
        }
    }

    /// Validate the name of the open entry form. Returns an error message if
    /// the name is empty or collides with another entry of the same kind.
    pub(super) fn validate_entry_name(&self, config: &AppConfig) -> Option<String> {
        let form = self.entry_form.as_ref()?;
        let (kind_label, existing): (&str, Vec<&str>) = match form.kind {
            EntryFormKind::Check => (
                "[[check]]",
                config
                    .check
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| Some(*i) != form.edit_index)
                    .filter_map(|(_, c)| c.name.as_deref())
                    .collect(),
            ),
            EntryFormKind::Sync => (
                "[[sync]]",
                config
                    .sync
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| Some(*i) != form.edit_index)
                    .filter_map(|(_, s)| s.name.as_deref())
                    .collect(),
            ),
            EntryFormKind::Host => (
                "[[host]]",
                config
                    .host
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| Some(*i) != form.edit_index)
                    .map(|(_, h)| h.name.as_str())
                    .collect(),
            ),
        };
        let name = form
            .fields
            .iter()
            .find(|f| f.key == "name")
            .map(|f| f.display_value.trim())
            .unwrap_or("");
        if name.is_empty() {
            return Some(format!("{kind_label} name cannot be empty."));
        }
        if existing.iter().any(|n| n.trim() == name) {
            return Some(format!("{kind_label} name '{name}' is already in use."));
        }
        None
    }

    pub(super) fn commit_entry_form(&mut self, config: &mut AppConfig) {
        // Check/Sync names are keys (used for name-based selection): reject empty
        // or duplicate names before committing. The form stays open so the user
        // can fix the name; the error is drained into the shared banner.
        if let Some(err) = self.validate_entry_name(config) {
            self.pending_error = Some(err);
            return;
        }
        // Snapshot BEFORE any state mutation. After this point the entry form
        // closes and the sidebar/field viewports get rebuilt; capturing later
        // would lose the user's cursor position.
        if self.entry_form.is_none() {
            return;
        }
        self.mark_dirty(config);
        let Some(form) = self.entry_form.take() else {
            return;
        };
        // Single dispatch: feed every form field through the unified apply().
        // Same code path as right-panel inline edits.
        match form.kind {
            EntryFormKind::Host => {
                let mut h = if let Some(idx) = form.edit_index {
                    (*config.host[idx]).clone()
                } else {
                    HostEntry {
                        name: String::new(),
                        ssh_host: String::new(),
                        shell: ShellType::Sh,
                        groups: vec![],
                        proxy_jump: None,
                    }
                };
                for f in &form.fields {
                    apply_host(&mut h, &f.key, &f.display_value);
                }
                if let Some(idx) = form.edit_index {
                    config.host[idx] = Arc::new(h);
                } else {
                    config.host.push(Arc::new(h));
                }
            }
            EntryFormKind::Check => {
                let mut c = if let Some(idx) = form.edit_index {
                    config.check[idx].clone()
                } else {
                    CheckEntry {
                        name: None,
                        id: generate_entry_id("check"),
                        enabled: vec![],
                        path: vec![],
                    }
                };
                for f in &form.fields {
                    apply_check(&mut c, &f.key, &f.display_value);
                }
                if let Some(idx) = form.edit_index {
                    config.check[idx] = c;
                } else {
                    config.check.push(c);
                }
            }
            EntryFormKind::Sync => {
                let mut s = if let Some(idx) = form.edit_index {
                    config.sync[idx].clone()
                } else {
                    SyncEntry {
                        name: None,
                        id: generate_entry_id("sync"),
                        paths: vec![],
                        recursive: false,
                        mode: None,
                        source: None,
                    }
                };
                for f in &form.fields {
                    apply_sync(&mut s, &f.key, &f.display_value);
                }
                if let Some(idx) = form.edit_index {
                    config.sync[idx] = s;
                } else {
                    config.sync.push(s);
                }
            }
        }
        // A freshly added entry must be visible — expand its section so the
        // new row isn't hidden by a prior collapse.
        if form.edit_index.is_none() {
            match form.kind {
                EntryFormKind::Host => self.collapsed.hosts = false,
                EntryFormKind::Check => self.collapsed.checks = false,
                EntryFormKind::Sync => self.collapsed.syncs = false,
            }
        }
        // Rebuild sidebar items but preserve viewport selections (clamp later
        // in restore_selection). `mark_dirty` above already captured the
        // pre-rebuild indices into pending_restore_snapshot.
        let items = build_sidebar_items(config, &self.collapsed);
        self.items = items;
        self.sidebar_vp
            .set_dims(self.items.len(), self.sidebar_vp.visible_height);
    }

    pub fn start_add_entry(&mut self, kind: EntryFormKind) {
        let form = match kind {
            EntryFormKind::Host => EntryFormState::new_host(&HostEntry {
                name: String::new(),
                ssh_host: String::new(),
                shell: ShellType::Sh,
                groups: vec![],
                proxy_jump: None,
            }),
            EntryFormKind::Check => EntryFormState::new_check(&CheckEntry {
                name: None,
                id: generate_entry_id("check"),
                enabled: vec![],
                path: vec![],
            }),
            EntryFormKind::Sync => EntryFormState::new_sync(&SyncEntry {
                name: None,
                id: generate_entry_id("sync"),
                paths: vec![],
                recursive: false,
                mode: None,
                source: None,
            }),
        };
        self.entry_form = Some(form);
    }

    pub fn start_edit_entry(&mut self, config: &AppConfig) {
        let item = match self.items.get(self.sidebar_vp.selected) {
            Some(i) => i.clone(),
            None => return,
        };
        let form = match item {
            SidebarItem::Host(i) => {
                if let Some(h) = config.host.get(i) {
                    let mut f = EntryFormState::new_host(h);
                    f.edit_index = Some(i);
                    Some(f)
                } else {
                    None
                }
            }
            SidebarItem::Check(i) => {
                if let Some(c) = config.check.get(i) {
                    let mut f = EntryFormState::new_check(c);
                    f.edit_index = Some(i);
                    Some(f)
                } else {
                    None
                }
            }
            SidebarItem::Sync(i) => {
                if let Some(s) = config.sync.get(i) {
                    let mut f = EntryFormState::new_sync(s);
                    f.edit_index = Some(i);
                    Some(f)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(form) = form {
            self.entry_form = Some(form);
        }
    }

    pub(super) fn render_entry_form(
        &self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        form: &EntryFormState,
        hits: &HitMap,
    ) {
        // Plain field list: size to the fields + blank + hint row; a nested
        // picker / list editor keeps the larger fixed share.
        let popup_area = if form.group_picker.is_none() && form.vec_editor.is_none() {
            content_rect(66, form.fields.len() + 2, area)
        } else {
            content_rect(66, area.height as usize * 7 / 10, area)
        };
        frame.render_widget(Clear, popup_area);

        let title = match form.kind {
            EntryFormKind::Host => " Add/Edit Host ",
            EntryFormKind::Check => " Add/Edit Check ",
            EntryFormKind::Sync => " Add/Edit Sync ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent_config))
            .title(title);
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);
        hits.push(popup_area, Hit::Inert);

        let visible_h = inner.height as usize;
        // The field list shares the popup with a blank + hint row at the
        // bottom; key handling reads this height back (B46).
        let list_h = visible_h.saturating_sub(2);
        self.form_list_height.set(list_h);
        let count = form.fields.len();
        let mut vp = form.field_vp.clone();
        vp.set_dims(count, list_h);

        let (start, end) = vp.visible_range();

        let mut lines: Vec<Line> = Vec::new();

        if let Some(ref gp) = form.group_picker {
            let picker_title = if gp.descriptions.is_empty() {
                "  Pick groups  (Space:toggle  a:add  Enter/s:apply  Esc:cancel)".to_string()
            } else {
                format!(
                    "  Editing: {}  (Space:toggle  Enter/s:apply  Esc:cancel)",
                    form.fields[gp.field_index].key
                )
            };
            lines.push(Line::from(Span::styled(
                picker_title,
                Style::default().fg(theme.warning),
            )));
            lines.push(Line::from(""));

            let gp_visible_h = visible_h.saturating_sub(5);
            self.editor_list_height.set(gp_visible_h);
            let mut gp_vp = gp.vp.clone();
            gp_vp.set_dims(gp.available.len(), gp_visible_h);
            let (s0, s1) = gp_vp.visible_range();
            hits.rows(
                List::FormPicker,
                list_rect(inner, 2, gp_visible_h),
                s0,
                s1 - s0,
            );
            lines.extend(picker_lines(
                gp,
                &gp_vp,
                theme,
                inner.width,
                "  (no known groups — define groups on hosts first)",
            ));
        } else if let Some(ref ve) = form.vec_editor {
            lines.push(Line::from(Span::styled(
                format!(
                    "  Editing: {} (a:add d:del s:save Esc:cancel)",
                    form.fields[ve.field_index].key
                ),
                Style::default().fg(theme.warning),
            )));
            lines.push(Line::from(""));

            let ve_visible_h = visible_h.saturating_sub(6);
            self.editor_list_height.set(ve_visible_h);
            let mut ve_vp = ve.vp.clone();
            ve_vp.set_dims(ve.items.len(), ve_visible_h);
            let (s0, s1) = ve_vp.visible_range();
            hits.rows(
                List::FormVec,
                list_rect(inner, 2, ve_visible_h),
                s0,
                s1 - s0,
            );
            lines.extend(list_lines(ve, &ve_vp, theme, inner.width));
        } else {
            hits.rows(
                List::FormFields,
                list_rect(inner, 0, list_h),
                start,
                end - start,
            );
            for rel in 0..(end - start) {
                let abs = start + rel;
                if abs >= form.fields.len() {
                    break;
                }
                let field = &form.fields[abs];
                let is_sel = abs == vp.selected;
                let is_editing = form.active_input == Some(abs);

                let key_style = if is_sel {
                    Style::default()
                        .fg(theme.accent_config)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.inactive)
                };

                let val = if is_editing {
                    format!("{}▏", form.input.value)
                } else if field.display_value.is_empty() {
                    "(none)".to_string()
                } else {
                    field.display_value.clone()
                };
                let val_style = if is_editing {
                    Style::default()
                        .fg(theme.accent_config)
                        .add_modifier(Modifier::BOLD)
                } else if is_sel {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };

                let prefix = if is_sel { "▶ " } else { "  " };
                let max_w = inner.width as usize;
                let key_str = shared::truncate(&format!("{prefix}{} = ", field.key), max_w / 3);
                let val_str = shared::truncate(&val, max_w.saturating_sub(key_str.width()));

                lines.push(Line::from(vec![
                    Span::styled(key_str, key_style),
                    Span::styled(val_str, val_style),
                ]));
            }
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  [Enter/e] Edit  [Space] Cycle option  [s] Save  [Esc] Cancel",
            Style::default().fg(theme.inactive),
        )));

        frame.render_widget(Paragraph::new(lines), inner);
    }
}
