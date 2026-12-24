//! The list editor and the checklist picker. The entry form holds one
//! directly; a direct popup wraps the same editor in [`DirectEdit`].

use super::*;

#[derive(Debug, Clone)]
pub struct VecEditorState {
    pub field_index: usize,
    pub items: Vec<String>,
    pub vp: Viewport,
    pub input: InputField,
    pub input_active: bool,
}

impl VecEditorState {
    pub fn new(field_index: usize, items: Vec<String>) -> Self {
        let mut vp = Viewport::new();
        vp.set_dims(items.len(), 0);
        Self {
            field_index,
            items,
            vp,
            input: InputField::new(""),
            input_active: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupPickerState {
    pub field_index: usize,
    pub available: Vec<String>,
    pub checked: Vec<bool>,
    pub vp: Viewport,
    /// Shown next to each option; empty for groups.
    pub descriptions: Vec<String>,
    /// `false` for fixed catalogs (`CheckEnabled`): `a` is a no-op then.
    pub allow_add: bool,
    pub add_input: InputField,
    pub add_input_active: bool,
}

impl GroupPickerState {
    pub fn new(
        field_index: usize,
        available: Vec<String>,
        checked: Vec<bool>,
        descriptions: Vec<String>,
        allow_add: bool,
    ) -> Self {
        let mut vp = Viewport::new();
        vp.set_dims(available.len(), 0);
        Self {
            field_index,
            available,
            checked,
            vp,
            descriptions,
            allow_add,
            add_input: InputField::new(""),
            add_input_active: false,
        }
    }
}

/// An editor opened from the field table, outside the entry form.
#[derive(Debug, Clone)]
pub struct DirectEdit<T> {
    pub sidebar_item: SidebarItem,
    pub field_key: String,
    pub editor: T,
}

pub(super) enum FieldEditor {
    List(VecEditorState),
    Picker(GroupPickerState),
}

/// The editor a field opens, or `None` for a plain text field.
pub(super) fn open_field_editor(
    field_index: usize,
    field: &FieldDescriptor,
    config: &AppConfig,
) -> Option<FieldEditor> {
    let current = || parse_bracket_list(&field.display_value);
    Some(match field.kind {
        FieldKind::CheckEnabled => {
            let current = current();
            let (available, descriptions): (Vec<String>, Vec<String>) = CHECK_ENABLED_OPTIONS
                .iter()
                .map(|(k, d)| (k.to_string(), d.to_string()))
                .unzip();
            let checked = available.iter().map(|k| current.contains(k)).collect();
            FieldEditor::Picker(GroupPickerState::new(
                field_index,
                available,
                checked,
                descriptions,
                false,
            ))
        }
        FieldKind::VecString if field.key == "groups" => {
            let (available, checked) = collect_known_groups(config, &current());
            FieldEditor::Picker(GroupPickerState::new(
                field_index,
                available,
                checked,
                vec![],
                true,
            ))
        }
        FieldKind::VecString | FieldKind::VecCheckPath => {
            FieldEditor::List(VecEditorState::new(field_index, current()))
        }
        _ => return None,
    })
}

fn row_style(selected: bool, theme: &Theme) -> Style {
    if selected {
        Style::default()
            .fg(theme.accent_config)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        Style::default()
    }
}

/// The blank row and input line shown while a new item is typed.
fn push_new_item(
    lines: &mut Vec<Line<'static>>,
    input: &InputField,
    label: &'static str,
    theme: &Theme,
    width: u16,
) {
    let accent = Style::default()
        .fg(theme.accent_config)
        .add_modifier(Modifier::BOLD);
    lines.push(Line::from(""));
    lines.push(input_cursor_line(
        input,
        Span::styled(label, accent),
        accent,
        width,
    ));
}

/// The item rows of a list editor, scrolled by `vp`.
pub(super) fn list_lines(
    ed: &VecEditorState,
    vp: &Viewport,
    theme: &Theme,
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (rel, item) in vp.visible_slice(&ed.items).iter().enumerate() {
        let is_sel = vp.scroll_y + rel == vp.selected;
        let prefix = if is_sel { "▶ " } else { "  " };
        lines.push(Line::from(Span::styled(
            format!("{prefix}{item}"),
            row_style(is_sel, theme),
        )));
    }
    if ed.items.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (empty)",
            Style::default().fg(theme.inactive),
        )));
    }
    if ed.input_active {
        push_new_item(&mut lines, &ed.input, "  New: ", theme, width);
    }
    lines
}

/// The option rows of a picker, scrolled by `vp`.
pub(super) fn picker_lines(
    picker: &GroupPickerState,
    vp: &Viewport,
    theme: &Theme,
    width: u16,
    empty: &'static str,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (rel, option) in vp.visible_slice(&picker.available).iter().enumerate() {
        let abs = vp.scroll_y + rel;
        let checked = picker.checked.get(abs).copied().unwrap_or(false);
        let mark = if checked { "◉" } else { "○" };
        let mut spans = vec![Span::styled(
            format!("  {mark} {option}"),
            row_style(abs == vp.selected, theme),
        )];
        if let Some(desc) = picker.descriptions.get(abs).filter(|d| !d.is_empty()) {
            let dim = Style::default().fg(theme.border_inactive);
            spans.push(Span::styled(format!("  — {desc}"), dim));
        }
        lines.push(Line::from(spans));
    }
    if picker.available.is_empty() {
        lines.push(Line::from(Span::styled(
            empty,
            Style::default().fg(theme.inactive),
        )));
    }
    if picker.add_input_active {
        push_new_item(&mut lines, &picker.add_input, "  New group: ", theme, width);
    }
    lines
}

/// What a key did in a list editor or picker. The entry-form and the
/// direct-popup variants share one key map and one Esc rule (B46): `Esc`
/// discards the pending changes, `s` saves (Enter too, in pickers).
pub(super) enum EditorOutcome {
    Continue,
    /// Close and apply this display value (`(none)` or `[a, b]`).
    Commit(String),
    /// Close without applying anything.
    Cancel,
}

fn list_display(items: &[String]) -> String {
    super::super::config_schema::fmt_vec(items)
}

/// Keys of a list editor: move, `a`/Enter add, `d` delete, `s` save, Esc
/// cancel (Esc while adding cancels only the new item). `height` is the
/// list's on-screen row count.
pub(super) fn list_editor_key(
    ed: &mut VecEditorState,
    key: KeyEvent,
    height: usize,
) -> EditorOutcome {
    let VecEditorState {
        items,
        vp,
        input,
        input_active,
        ..
    } = ed;
    vp.set_dims(items.len(), height);
    if *input_active {
        if key.code == KeyCode::Esc {
            *input = InputField::new("");
            *input_active = false;
            return EditorOutcome::Continue;
        }
        input.handle_key(key);
        if input.mode == InputMode::Normal {
            if !input.value.is_empty() {
                items.push(std::mem::take(&mut input.value));
                vp.set_dims(items.len(), height);
            }
            *input_active = false;
        }
        return EditorOutcome::Continue;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => vp.move_up(),
        KeyCode::Down | KeyCode::Char('j') => vp.move_down(),
        KeyCode::PageUp => vp.page_up(),
        KeyCode::PageDown => vp.page_down(),
        KeyCode::Home => vp.home(),
        KeyCode::End => vp.end(),
        KeyCode::Char('a') | KeyCode::Enter => {
            *input = InputField::new("");
            input.activate();
            *input_active = true;
        }
        KeyCode::Char('d') => {
            if vp.selected < items.len() {
                items.remove(vp.selected);
                // `set_dims` clamps the selection onto the new last row.
                vp.set_dims(items.len(), height);
            }
        }
        KeyCode::Char('s') => return EditorOutcome::Commit(list_display(items)),
        KeyCode::Esc => return EditorOutcome::Cancel,
        // Swallow everything else so global keys (q, ?) don't fire.
        _ => {}
    }
    EditorOutcome::Continue
}

/// Keys of a checklist picker: move, Space toggle, `a` add (when allowed),
/// Enter/`s` apply, Esc cancel (Esc while adding cancels only the new entry).
pub(super) fn picker_key(p: &mut GroupPickerState, key: KeyEvent, height: usize) -> EditorOutcome {
    p.vp.set_dims(p.available.len(), height);
    if p.add_input_active {
        if key.code == KeyCode::Esc {
            p.add_input = InputField::new("");
            p.add_input_active = false;
            return EditorOutcome::Continue;
        }
        p.add_input.handle_key(key);
        if p.add_input.mode == InputMode::Normal {
            apply_add_input_to_picker(
                &p.add_input.value,
                &mut p.available,
                &mut p.checked,
                &mut p.vp,
            );
            p.add_input = InputField::new("");
            p.add_input_active = false;
        }
        return EditorOutcome::Continue;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => p.vp.move_up(),
        KeyCode::Down | KeyCode::Char('j') => p.vp.move_down(),
        KeyCode::PageUp => p.vp.page_up(),
        KeyCode::PageDown => p.vp.page_down(),
        KeyCode::Home => p.vp.home(),
        KeyCode::End => p.vp.end(),
        KeyCode::Char(' ') => {
            if let Some(c) = p.checked.get_mut(p.vp.selected) {
                *c = !*c;
            }
        }
        KeyCode::Char('a') if p.allow_add => {
            p.add_input = InputField::new("");
            p.add_input.activate();
            p.add_input_active = true;
        }
        KeyCode::Enter | KeyCode::Char('s') => {
            let selected: Vec<String> = p
                .available
                .iter()
                .zip(p.checked.iter())
                .filter(|(_, &c)| c)
                .map(|(g, _)| g.clone())
                .collect();
            return EditorOutcome::Commit(list_display(&selected));
        }
        KeyCode::Esc => return EditorOutcome::Cancel,
        _ => {}
    }
    EditorOutcome::Continue
}

fn apply_add_input_to_picker(
    value: &str,
    available: &mut Vec<String>,
    checked: &mut Vec<bool>,
    vp: &mut Viewport,
) {
    let new_group = value.trim().to_string();
    if !new_group.is_empty() && !available.contains(&new_group) {
        let pos = available.partition_point(|g| g.as_str() < new_group.as_str());
        available.insert(pos, new_group);
        checked.insert(pos, true);
        // Update viewport dims first (clamps selection if needed), then set the
        // selected index to the insertion position. Viewport::set_dims may
        // adjust `selected` when item_count==0 or selected >= item_count, so
        // explicitly assigning `vp.selected = pos` afterwards guarantees the
        // desired selection.
        vp.set_dims(available.len(), 0);
        vp.selected = pos;
    }
}

impl ConfigTabState {
    pub(super) fn commit_direct_popup_field(
        &mut self,
        item: SidebarItem,
        field_index: usize,
        display_value: &str,
        config: &mut AppConfig,
    ) {
        // `item` identifies the sidebar entry being edited. Since is_any_popup_open()
        // blocks sidebar navigation while this popup is open, self.sidebar_vp.selected
        // always points to the same entry as `item`. commit_inline_edit uses the
        // viewport selection, so both paths are consistent.
        let _ = item; // documented invariant — not needed at runtime
                      // Snapshot BEFORE mutation; the popup will be closed by the caller
                      // right after this returns, and save_config's reload would otherwise
                      // wipe the field_vp cursor.
        self.mark_dirty(config);
        self.editing_field_index = field_index;
        let _ = self.commit_inline_edit(display_value, config);
    }

    pub(super) fn handle_direct_vec_editor_key(
        &mut self,
        key: KeyEvent,
        config: &mut AppConfig,
    ) -> bool {
        let Some(mut ve) = self.direct_vec_editor.take() else {
            return false;
        };
        match list_editor_key(&mut ve.editor, key, self.editor_list_height.get()) {
            EditorOutcome::Continue => self.direct_vec_editor = Some(ve),
            EditorOutcome::Commit(display) => self.commit_direct_popup_field(
                ve.sidebar_item,
                ve.editor.field_index,
                &display,
                config,
            ),
            EditorOutcome::Cancel => {}
        }
        true
    }

    pub(super) fn handle_direct_group_picker_key(
        &mut self,
        key: KeyEvent,
        config: &mut AppConfig,
    ) -> bool {
        let Some(mut gp) = self.direct_group_picker.take() else {
            return false;
        };
        match picker_key(&mut gp.editor, key, self.editor_list_height.get()) {
            EditorOutcome::Continue => self.direct_group_picker = Some(gp),
            EditorOutcome::Commit(display) => self.commit_direct_popup_field(
                gp.sidebar_item,
                gp.editor.field_index,
                &display,
                config,
            ),
            EditorOutcome::Cancel => {}
        }
        true
    }

    pub(super) fn render_direct_vec_editor(
        &self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        dve: &DirectEdit<VecEditorState>,
        hits: &HitMap,
    ) {
        let widest = dve
            .editor
            .items
            .iter()
            .map(|i| i.width() + 2)
            .max()
            .unwrap_or(0);
        let popup_area = content_rect(widest.max(48), dve.editor.items.len().max(1) + 4, area);
        frame.render_widget(Clear, popup_area);
        let title = format!(" Edit: {} ", dve.field_key);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent_config))
            .title(title.as_str());
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let visible_h = inner.height as usize;
        let list_h = visible_h.saturating_sub(3);
        self.editor_list_height.set(list_h);
        let mut vp = dve.editor.vp.clone();
        vp.set_dims(dve.editor.items.len(), list_h);
        hits.push(popup_area, Hit::Inert);
        let (s0, s1) = vp.visible_range();
        hits.rows(List::DirectVec, list_rect(inner, 2, list_h), s0, s1 - s0);
        let mut lines: Vec<Line> = vec![
            Line::from(Span::styled(
                "  (a:add  d:del  s:save  Esc:cancel)",
                Style::default().fg(theme.warning),
            )),
            Line::from(""),
        ];
        lines.extend(list_lines(&dve.editor, &vp, theme, inner.width));
        frame.render_widget(Paragraph::new(lines), inner);
    }

    pub(super) fn render_direct_group_picker(
        &self,
        area: Rect,
        frame: &mut Frame,
        theme: &Theme,
        dgp: &DirectEdit<GroupPickerState>,
        hits: &HitMap,
    ) {
        let widest = (0..dgp.editor.available.len())
            .map(|i| {
                dgp.editor.available[i].width()
                    + 4
                    + dgp.editor.descriptions.get(i).map_or(0, |d| d.width() + 2)
            })
            .max()
            .unwrap_or(0);
        let extra = if dgp.editor.add_input_active { 4 } else { 2 };
        let popup_area = content_rect(
            widest.max(54),
            dgp.editor.available.len().max(1) + extra + 2,
            area,
        );
        frame.render_widget(Clear, popup_area);
        let title = format!(" Pick: {} ", dgp.field_key);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent_config))
            .title(title.as_str());
        let inner = block.inner(popup_area);
        frame.render_widget(block, popup_area);

        let visible_h = inner.height as usize;
        let mut vp = dgp.editor.vp.clone();
        let list_h = visible_h.saturating_sub(extra + 2);
        self.editor_list_height.set(list_h);
        vp.set_dims(dgp.editor.available.len(), list_h);
        hits.push(popup_area, Hit::Inert);
        let (s0, s1) = vp.visible_range();
        hits.rows(List::DirectPicker, list_rect(inner, 2, list_h), s0, s1 - s0);
        let hints = if dgp.editor.allow_add {
            "  (Space:toggle  a:add  Enter/s:apply  Esc:cancel)"
        } else {
            "  (Space:toggle  Enter/s:apply  Esc:cancel)"
        };
        let mut lines: Vec<Line> = vec![
            Line::from(Span::styled(hints, Style::default().fg(theme.warning))),
            Line::from(""),
        ];
        lines.extend(picker_lines(
            &dgp.editor,
            &vp,
            theme,
            inner.width,
            "  (no options)",
        ));
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
