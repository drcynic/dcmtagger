use dicom_core::{DataElement, DicomValue, PrimitiveValue, Tag, VR, header::Header, value::C};
use dicom_dictionary_std::tags;
use dicom_encoding::text::{SpecificCharacterSet, TextCodec};
use dicom_object::InMemDicomObject;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use ratatui_textarea::{DataCursor, Input, TextArea};

use crate::dicom::{self, TagElement};
use crate::person_name::{self, PersonNameFields};
use crate::theme;

/// How the editor behaves for a given VR.
#[derive(Debug, Clone, PartialEq)]
enum EditMode {
    /// Multiline text (LT, ST, UT)
    Multiline,
    /// Single-line text with no further constraints
    SingleLine,
    /// Unsigned integer with a maximum value (UL → u32::MAX, US → u16::MAX, UV → u64::MAX)
    UnsignedInt { max: u64 },
    /// Signed integer with min/max (SL, SS, SV)
    SignedInt { min: i64, max: i64 },
    /// Floating-point number (FL → f32, FD → f64, DS)
    Float { is_f32: bool },
    /// Attribute tags (AT) in hex
    AttributeTag,
    /// Whitespace-separated hex bytes (OB, UN) or 16-bit words (OW) over several lines
    Hex { word: bool },
}

pub const MAX_BINARY_EDIT_BYTES: usize = 4096;
const HEX_BYTES_PER_LINE: usize = 16;
const HEX_WORDS_PER_LINE: usize = 8;

/// Dataset-level information the editor needs beyond the element itself.
#[derive(Debug, Clone, Default)]
pub struct EditContext {
    /// Character set text values must be representable in; `None` disables the check.
    charset: Option<SpecificCharacterSet>,
    /// Where a nested element sits, e.g. `RequestAttributesSequence[1] › StudyInstanceUID`.
    path_label: Option<String>,
}

impl EditContext {
    pub fn for_dataset(dataset: &InMemDicomObject) -> Self {
        let first_value = dataset
            .element(tags::SPECIFIC_CHARACTER_SET)
            .ok()
            .and_then(|elem| elem.to_multi_str().ok().and_then(|values| values.first().cloned()));
        Self::with_specific_character_set(first_value.as_deref())
    }

    pub fn with_path_label(mut self, label: String) -> Self {
        self.path_label = Some(label);
        self
    }

    /// Missing or empty means the default repertoire; an unknown term disables the check.
    fn with_specific_character_set(first_value: Option<&str>) -> Self {
        let code = first_value.map_or("", str::trim);
        let charset = if code.is_empty() {
            Some(SpecificCharacterSet::ISO_IR_6)
        } else {
            SpecificCharacterSet::from_code(code)
        };
        Self { charset, path_label: None }
    }
}

#[derive(Debug)]
pub enum State {
    Editing,
    Canceled,
    Updated(TagElement),
    /// A wider scope was chosen in the Scope row: its index in the scope labels and the value typed so far.
    ChangeScope(usize, String),
}

#[derive(Debug)]
pub struct TagEdit {
    element: TagElement,
    text_area: TextArea<'static>,
    initial_lines: Vec<String>,
    edit_mode: EditMode,
    rule: Option<StringRule>,
    context: EditContext,
    error_msg: Option<String>,
    /// The element does not exist yet, so confirming the initial (empty) value adds it.
    adding: bool,
    /// PN values are edited in component fields unless the value does not fit them.
    person_name: Option<PersonNameFields>,
    /// Why a PN value is edited as raw text.
    raw_person_name: Option<&'static str>,
    /// Labels of the Scope row, "This file" first; empty without wider scopes.
    scopes: Vec<String>,
    scope_focused: bool,
}

impl TagEdit {
    #[cfg(test)]
    pub fn new(element: &TagElement) -> Self {
        Self::with_context(element, EditContext::default())
    }

    pub fn with_context(element: &TagElement, context: EditContext) -> Self {
        let element = element.clone();
        let edit_mode = edit_mode_for_vr(element.vr());
        let mut lines = initial_text(&element);
        let (person_name, raw_person_name) = match element.vr() {
            VR::PN => match PersonNameFields::new(&lines.join("\n")) {
                Ok(fields) => {
                    lines = vec![fields.value()];
                    (Some(fields), None)
                }
                Err(reason) => (None, Some(reason)),
            },
            _ => (None, None),
        };

        let mut text_area = TextArea::new(lines.clone());
        text_area.move_cursor(ratatui_textarea::CursorMove::Bottom);
        text_area.move_cursor(ratatui_textarea::CursorMove::End);
        text_area.set_cursor_line_style(Style::default());
        text_area.set_style(Style::default().fg(theme::FG).bg(theme::SURFACE));

        Self {
            rule: string_rule(element.vr()),
            element,
            text_area,
            initial_lines: lines,
            edit_mode,
            context,
            error_msg: None,
            adding: false,
            person_name,
            raw_person_name,
            scopes: Vec::new(),
            scope_focused: false,
        }
    }

    /// Shows the Scope row if there is more than one label (the first is the current file).
    pub fn with_scopes(mut self, labels: Vec<String>) -> Self {
        if labels.len() > 1 {
            self.scopes = labels;
        }
        self
    }

    /// Replaces the value with `text` (as typed, unvalidated), e.g. when returning from the multi-edit.
    pub fn with_value(mut self, text: &str) -> Self {
        if self.element.vr() == VR::PN {
            match PersonNameFields::new(text) {
                Ok(fields) => {
                    self.person_name = Some(fields);
                    self.raw_person_name = None;
                }
                Err(reason) => {
                    self.person_name = None;
                    self.raw_person_name = Some(reason);
                }
            }
        }
        let style = self.text_area.style();
        self.text_area = TextArea::new(text.split('\n').map(str::to_string).collect());
        self.text_area.move_cursor(ratatui_textarea::CursorMove::Bottom);
        self.text_area.move_cursor(ratatui_textarea::CursorMove::End);
        self.text_area.set_cursor_line_style(Style::default());
        self.text_area.set_style(style);
        self
    }

    fn typed_text(&self) -> String {
        match &self.person_name {
            Some(fields) => fields.value(),
            None => self.text_area.lines().join("\n"),
        }
    }

    /// Tab/BackTab cycle through the Scope row and the value field(s); returns `None` if the key is not handled here.
    fn handle_scope_key(&mut self, key_event: KeyEvent) -> Option<State> {
        let delta = match key_event.code {
            KeyCode::Tab => 1,
            KeyCode::BackTab => -1,
            _ if !self.scope_focused => return None,
            KeyCode::Esc => return Some(State::Canceled),
            KeyCode::Enter | KeyCode::Char('\n' | '\r') => return Some(self.try_commit()),
            KeyCode::Char('m') if is_ctrl_shortcut(key_event.modifiers) => return Some(self.try_commit()),
            KeyCode::Right | KeyCode::Char('l' | ' ') => return Some(self.change_scope(1)),
            KeyCode::Left | KeyCode::Char('h') => return Some(self.change_scope(self.scopes.len() - 1)),
            _ => return Some(State::Editing),
        };
        let last = person_name::COMPONENTS - 1;
        match (self.scope_focused, self.person_name.as_mut()) {
            (true, Some(fields)) => {
                fields.set_focus(if delta > 0 { 0 } else { last });
                self.scope_focused = false;
            }
            (false, Some(fields)) if (delta > 0 && fields.focus() < last) || (delta < 0 && fields.focus() > 0) => fields.move_focus(delta),
            _ => self.scope_focused = !self.scope_focused,
        }
        Some(State::Editing)
    }

    fn change_scope(&mut self, index: usize) -> State {
        let value = self.typed_text();
        if value.contains('\n') {
            self.error_msg = Some("multi-line values can only be set in this file".to_string());
            return State::Editing;
        }
        State::ChangeScope(index, value)
    }

    pub fn adding(mut self) -> Self {
        self.adding = true;
        self
    }

    /// Returns the editing [`State`] after processing the key:
    /// - [`State::Canceled`] on Esc – discard changes, or on (Alt+)Enter without changes
    /// - [`State::Updated`]  on (Alt+)Enter – carries the rebuilt [`TagElement`]
    /// - [`State::Editing`]  otherwise – key was forwarded to the text area
    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> State {
        if !self.scopes.is_empty()
            && let Some(state) = self.handle_scope_key(key_event)
        {
            return state;
        }
        if let Some(fields) = self.person_name.as_mut() {
            return match key_event.code {
                KeyCode::Esc => State::Canceled,
                KeyCode::Enter | KeyCode::Char('\n' | '\r') => self.try_commit(),
                KeyCode::Char('m') if is_ctrl_shortcut(key_event.modifiers) => self.try_commit(),
                KeyCode::Tab | KeyCode::Down => {
                    fields.move_focus(1);
                    State::Editing
                }
                KeyCode::BackTab | KeyCode::Up => {
                    fields.move_focus(-1);
                    State::Editing
                }
                _ => {
                    if fields.handle_key(key_event) {
                        self.error_msg = None;
                    }
                    State::Editing
                }
            };
        }
        match key_event.code {
            KeyCode::Esc => State::Canceled,
            KeyCode::Enter => self.handle_enter(key_event),
            // tui-textarea inserts a newline for these, so they must not bypass the Enter handling.
            KeyCode::Char('\n' | '\r') => self.handle_enter(KeyEvent::new(KeyCode::Enter, key_event.modifiers)),
            KeyCode::Char('m') if is_ctrl_shortcut(key_event.modifiers) => {
                self.handle_enter(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            }
            KeyCode::Tab if self.edit_mode != EditMode::Multiline => State::Editing,
            // tui-textarea pastes its kill buffer on Ctrl+Y, which must pass the same filter as pasted text.
            KeyCode::Char('y') if is_ctrl_shortcut(key_event.modifiers) && self.edit_mode != EditMode::Multiline => {
                self.handle_paste(&self.text_area.yank_text());
                State::Editing
            }
            KeyCode::Char(c) if !key_event.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                let c = if self.rule.is_some_and(|rule| rule.uppercase) {
                    c.to_ascii_uppercase()
                } else {
                    c
                };
                if self.accepts_typed_char(c) {
                    self.text_area
                        .input(Input::from(KeyEvent::new(KeyCode::Char(c), key_event.modifiers)));
                    self.error_msg = None;
                }
                State::Editing
            }
            _ => {
                self.text_area.input(Input::from(key_event));
                State::Editing
            }
        }
    }

    /// Inserts pasted text as a whole. In single-line modes a trailing line break is dropped, and text with
    /// further line breaks or characters that could not be typed at their position is rejected with an error.
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(fields) = self.person_name.as_mut() {
            self.error_msg = fields.handle_paste(text).err();
            return;
        }
        let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
        if self.rule.is_some_and(|rule| rule.uppercase) {
            text.make_ascii_uppercase();
        }
        if self.edit_mode == EditMode::Multiline {
            self.text_area.insert_str(&text);
            self.error_msg = None;
            return;
        }
        if matches!(self.edit_mode, EditMode::Hex { .. }) {
            if let Some(c) = text.chars().find(|c| !c.is_ascii_hexdigit() && !c.is_whitespace()) {
                self.error_msg = Some(format!("Pasted text contains {c:?}, which is not a hex digit"));
                return;
            }
            let text: String = text.chars().map(|c| if c.is_whitespace() && c != '\n' { ' ' } else { c }).collect();
            self.text_area.insert_str(text);
            self.error_msg = None;
            return;
        }

        let text = text.strip_suffix('\n').unwrap_or(&text);
        if text.contains('\n') {
            self.error_msg = Some("Pasted text must be a single line".to_string());
            return;
        }
        let mut preview = self.text_area.clone();
        preview.cut();
        for c in text.chars() {
            if !accepts_char(&self.edit_mode, self.rule.as_ref(), &preview, c) {
                self.error_msg = Some(format!(
                    "Pasted text contains {c:?}, which is not allowed for VR {}",
                    self.element.vr()
                ));
                return;
            }
            preview.insert_char(c);
        }
        self.text_area.insert_str(text);
        self.error_msg = None;
    }

    /// Checks `c` against the text that remains once a selection has been replaced by it.
    fn accepts_typed_char(&self, c: char) -> bool {
        if !self.text_area.is_selecting() {
            return accepts_char(&self.edit_mode, self.rule.as_ref(), &self.text_area, c);
        }
        let mut preview = self.text_area.clone();
        preview.cut();
        accepts_char(&self.edit_mode, self.rule.as_ref(), &preview, c)
    }

    /// Alt+Enter in multiline mode confirms and plain Enter inserts a newline; in all other modes Enter confirms.
    fn handle_enter(&mut self, key_event: KeyEvent) -> State {
        if self.edit_mode == EditMode::Multiline && !key_event.modifiers.contains(KeyModifiers::ALT) {
            self.text_area.input(Input::from(key_event));
            State::Editing
        } else {
            self.try_commit()
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let is_multiline = self.edit_mode == EditMode::Multiline;
        let text_lines = if self.person_name.is_some() {
            person_name::COMPONENTS as u16
        } else if is_multiline || matches!(self.edit_mode, EditMode::Hex { .. }) {
            (self.text_area.lines().len() as u16).clamp(3, 8)
        } else {
            1u16
        };

        let error_rows = if self.error_msg.is_some() { 1u16 } else { 0 };
        let path_rows = if self.context.path_label.is_some() { 1u16 } else { 0 };
        let scope_rows = if self.scopes.is_empty() { 0 } else { 1u16 };
        let popup_height = 2 + 4 + path_rows + scope_rows + error_rows + text_lines;
        let popup_width = (area.width as f32 * 0.65) as u16;
        let popup_x = (area.width.saturating_sub(popup_width)) / 2;
        let popup_y = (area.height.saturating_sub(popup_height)) / 2;

        let popup_area = Rect {
            x: area.x + popup_x,
            y: area.y + popup_y,
            width: popup_width,
            height: popup_height,
        };

        Clear.render(popup_area, buf);

        let confirm_key = if is_multiline { "alt+enter" } else { "enter" };
        let mut hints = vec![(confirm_key, "confirm"), ("esc", "cancel")];
        match (self.person_name.is_some(), self.scopes.is_empty()) {
            (true, true) => hints.insert(1, ("tab/↑/↓", "component")),
            (true, false) => hints.splice(1..1, [("tab", "field"), ("↑/↓", "component")]).for_each(drop),
            (false, false) => hints.insert(1, ("tab", "scope")),
            (false, true) => {}
        }
        if self.scope_focused {
            hints.insert(1, ("←/→ h/l", "widen"));
        }
        let outer_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip(if self.adding { "Add Tag" } else { "Edit Tag" })))
            .title_bottom(Line::from(theme::key_hints(&hints)).right_aligned());

        let inner_area = outer_block.inner(popup_area);
        outer_block.render(popup_area, buf);

        // Build vertical layout inside the popup
        let mut constraints = vec![
            Constraint::Length(path_rows),
            Constraint::Length(1), // group
            Constraint::Length(1), // element
            Constraint::Length(1), // name
            Constraint::Length(1), // vr
            Constraint::Length(scope_rows),
        ];
        if self.error_msg.is_some() {
            constraints.push(Constraint::Length(1)); // error
        }
        constraints.push(Constraint::Length(text_lines)); // input

        let rows = Layout::vertical(constraints).split(inner_area);
        let (path_row, scope_row, rows) = (rows[0], rows[5], [&rows[1..5], &rows[6..]].concat());

        let label = |text: &'static str| Span::styled(text, theme::muted());
        let value = |text: String| Span::styled(text, Style::default().fg(theme::FG));
        let tag = self.element.header().tag();
        if let Some(path) = &self.context.path_label {
            Line::from(vec![label("Path     "), value(path.clone())]).render(path_row, buf);
        }
        Line::from(vec![label("Group    "), value(format!("0x{:04X}", tag.group()))]).render(rows[0], buf);
        Line::from(vec![label("Element  "), value(format!("0x{:04X}", tag.element()))]).render(rows[1], buf);
        Line::from(vec![
            label("Name     "),
            Span::styled(
                dicom::get_tag_name(&self.element),
                Style::default().fg(theme::FG).add_modifier(Modifier::BOLD),
            ),
        ])
        .render(rows[2], buf);
        Line::from(vec![
            label("VR       "),
            Span::styled(self.element.vr().to_string(), theme::accent()),
            Span::raw("  "),
            Span::styled(self.vr_hint(), theme::muted()),
        ])
        .render(rows[3], buf);
        if !self.scopes.is_empty() {
            self.render_scope_row(scope_row, buf);
        }

        // Optional error msg row
        let input_row_idx = if let Some(err) = &self.error_msg {
            Line::from(Span::styled(format!("✗ {err}"), Style::default().fg(theme::RED))).render(rows[4], buf);
            5
        } else {
            4
        };

        if let Some(fields) = &self.person_name {
            let field_rows = Layout::vertical([Constraint::Length(1); person_name::COMPONENTS]).split(rows[input_row_idx]);
            for (i, &row) in field_rows.iter().enumerate() {
                let [label_col, input_col] = Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(row);
                let focused = !self.scope_focused && fields.focus() == i;
                let style = if focused { theme::accent() } else { theme::muted() };
                Span::styled(person_name::LABELS[i], style).render(label_col, buf);
                fields.render_field(i, input_col, buf, focused);
            }
            return;
        }
        let [label_col, input_col] = Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(rows[input_row_idx]);
        label("Value    ").render(label_col, buf);
        if self.scope_focused {
            let mut text_area = self.text_area.clone();
            text_area.set_cursor_style(text_area.style());
            text_area.render(input_col, buf);
        } else {
            self.text_area.render(input_col, buf);
        }
    }

    fn render_scope_row(&self, area: Rect, buf: &mut Buffer) {
        let label_style = if self.scope_focused { theme::accent() } else { theme::muted() };
        let value_style = Style::default().fg(theme::FG);
        let mut spans = vec![Span::styled("Scope    ", label_style)];
        if self.scope_focused {
            spans.extend([
                Span::styled("‹ ", theme::accent()),
                Span::styled(self.scopes[0].clone(), value_style),
                Span::styled(" ›", theme::accent()),
            ]);
        } else {
            spans.push(Span::styled(self.scopes[0].clone(), value_style));
        }
        spans.push(Span::styled(format!("   also: {}", self.scopes[1..].join(" · ")), theme::muted()));
        Line::from(spans).render(area, buf);
    }

    fn try_commit(&mut self) -> State {
        let lines = match &self.person_name {
            Some(fields) => vec![fields.value()],
            None => self.text_area.lines().to_vec(),
        };
        if lines == self.initial_lines && !self.adding {
            return State::Canceled;
        }

        let result = build_value(self.element.vr(), &lines).and_then(|value| {
            self.check_context(&lines, &value)?;
            Ok(value)
        });
        match result {
            Ok(value) => {
                self.error_msg = None;
                State::Updated(DataElement::new(self.element.header().tag(), self.element.vr(), value))
            }
            Err(msg) => {
                self.error_msg = Some(msg);
                State::Editing
            }
        }
    }

    /// Checks that need more than the VR: the character set of the dataset and the terms of (0008,0005) itself.
    fn check_context(&self, lines: &[String], value: &PrimitiveValue) -> Result<(), String> {
        check_in_context(self.element.tag(), self.rule.as_ref(), &self.context, &lines.join("\n"), value)
    }

    /// Short human-readable hint describing the VR constraints.
    fn vr_hint(&self) -> String {
        match &self.edit_mode {
            EditMode::SingleLine if self.person_name.is_some() => "(person name, alphabetic group; max 64 characters)".to_string(),
            EditMode::SingleLine if let Some(reason) = self.raw_person_name => {
                format!("(person name as raw text, it has {reason}; ^ separates components, = groups, \\ values)")
            }
            EditMode::Multiline | EditMode::SingleLine => match &self.rule {
                Some(rule) if self.edit_mode == EditMode::Multiline => format!("({} — Alt+Enter to confirm)", rule.hint),
                Some(rule) if rule.multi_valued => format!("({}; \\ separates values)", rule.hint),
                Some(rule) => format!("({})", rule.hint),
                None => "(text)".to_string(),
            },
            EditMode::Hex { word: false } => format!("(hex bytes, max {MAX_BINARY_EDIT_BYTES}; odd count padded with 00)"),
            EditMode::Hex { word: true } => format!("(16-bit hex words, max {})", MAX_BINARY_EDIT_BYTES / 2),
            EditMode::UnsignedInt { max } => format!("(unsigned integer, 0 – {max}; \\ separates values)"),
            EditMode::SignedInt { min, max } => format!("(signed integer, {min} – {max}; \\ separates values)"),
            EditMode::Float { is_f32: true } => "(32-bit float; \\ separates values)".to_string(),
            EditMode::Float { is_f32: false } => "(64-bit float / decimal string; \\ separates values)".to_string(),
            EditMode::AttributeTag => "(tag as (gggg,eeee), gggg,eeee or ggggeeee in hex; \\ separates values)".to_string(),
        }
    }
}

/// Matches how tui-textarea detects Ctrl shortcuts: Shift is ignored, Alt selects a different shortcut.
fn is_ctrl_shortcut(modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::CONTROL) && !modifiers.contains(KeyModifiers::ALT)
}

/// Returns `true` for VRs whose raw bytes are not meaningful to a human editor.
fn is_binary_vr(vr: VR) -> bool {
    matches!(vr, VR::OB | VR::OD | VR::OF | VR::OL | VR::OV | VR::OW | VR::UN)
}

/// Whether `elem` may be opened in the editor; the error explains why not.
pub fn editability(elem: &TagElement) -> Result<(), String> {
    if elem.tag().group() == 0x7FE0 {
        return Err("pixel data elements cannot be edited".to_string());
    }
    match elem.value() {
        DicomValue::PixelSequence(_) => Err("pixel data cannot be edited".to_string()),
        DicomValue::Sequence(_) => Err("open the sequence and edit its elements".to_string()),
        _ if elem.vr() == VR::SQ => Err("open the sequence and edit its elements".to_string()),
        DicomValue::Primitive(value) if is_binary_vr(elem.vr()) && value.calculate_byte_len() > MAX_BINARY_EDIT_BYTES => Err(format!(
            "binary value too large to edit ({} bytes, max {MAX_BINARY_EDIT_BYTES})",
            value.calculate_byte_len()
        )),
        DicomValue::Primitive(_) => Ok(()),
    }
}

fn edit_mode_for_vr(vr: VR) -> EditMode {
    match vr {
        // Multiline text
        VR::LT | VR::ST | VR::UT => EditMode::Multiline,

        // Unsigned integers
        VR::UL | VR::OL => EditMode::UnsignedInt { max: u32::MAX as u64 },
        VR::US => EditMode::UnsignedInt { max: u16::MAX as u64 },
        VR::UV | VR::OV => EditMode::UnsignedInt { max: u64::MAX },

        // Signed integers
        VR::SL => EditMode::SignedInt {
            min: i32::MIN as i64,
            max: i32::MAX as i64,
        },
        VR::SS => EditMode::SignedInt {
            min: i16::MIN as i64,
            max: i16::MAX as i64,
        },
        VR::SV => EditMode::SignedInt {
            min: i64::MIN,
            max: i64::MAX,
        },
        VR::IS => EditMode::SignedInt { min: IS_MIN, max: IS_MAX },

        // Floating point
        VR::FL | VR::OF => EditMode::Float { is_f32: true },
        VR::FD | VR::OD => EditMode::Float { is_f32: false },
        VR::DS => EditMode::Float { is_f32: false },

        VR::AT => EditMode::AttributeTag,

        VR::OB | VR::UN => EditMode::Hex { word: false },
        VR::OW => EditMode::Hex { word: true },

        // Everything else is treated as single-line text
        _ => EditMode::SingleLine,
    }
}

/// Initial text to show in the editor for a given element.
fn initial_text(element: &TagElement) -> Vec<String> {
    if let EditMode::Hex { word } = edit_mode_for_vr(element.vr()) {
        return match element.value() {
            DicomValue::Primitive(value) => hex_lines(value, word),
            _ => vec![String::new()],
        };
    }
    let raw = dicom::get_editable_value_string(element);
    // Normalize line endings (\r\n or \r → \n) then split.
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|s| s.to_string())
        .collect()
}

fn hex_lines(value: &PrimitiveValue, word: bool) -> Vec<String> {
    let (tokens, per_line): (Vec<String>, usize) = if word {
        (
            dicom::ow_words(value).iter().map(|w| format!("{w:04X}")).collect(),
            HEX_WORDS_PER_LINE,
        )
    } else {
        (value.to_bytes().iter().map(|b| format!("{b:02X}")).collect(), HEX_BYTES_PER_LINE)
    };
    if tokens.is_empty() {
        return vec![String::new()];
    }
    tokens.chunks(per_line).map(|chunk| chunk.join(" ")).collect()
}

const VALUE_SEPARATOR: char = '\\';

// DICOM PS3.5 6.2: IS is limited to 12 bytes and [-2^31, 2^31 - 1], DS to 16 bytes.
const IS_MIN: i64 = i32::MIN as i64;
const IS_MAX: i64 = i32::MAX as i64;
const IS_MAX_LEN: usize = 12;
const DS_MAX_LEN: usize = 16;

/// Builds the value to store for `vr` from the editor lines. Numeric binary VRs and AT get their native
/// representation, since writing a string value for them produces a corrupt file.
pub(crate) fn build_value(vr: VR, lines: &[String]) -> Result<PrimitiveValue, String> {
    let text = lines.first().map_or("", String::as_str);
    let value = match vr {
        VR::US => PrimitiveValue::U16(parse_values(text, |s| parse_unsigned(s, u16::MAX.into()).map(|v| v as u16))?),
        VR::UL | VR::OL => PrimitiveValue::U32(parse_values(text, |s| parse_unsigned(s, u32::MAX.into()).map(|v| v as u32))?),
        VR::UV | VR::OV => PrimitiveValue::U64(parse_values(text, |s| parse_unsigned(s, u64::MAX))?),
        VR::SS => PrimitiveValue::I16(parse_values(text, |s| {
            parse_signed(s, i16::MIN.into(), i16::MAX.into()).map(|v| v as i16)
        })?),
        VR::SL => PrimitiveValue::I32(parse_values(text, |s| {
            parse_signed(s, i32::MIN.into(), i32::MAX.into()).map(|v| v as i32)
        })?),
        VR::SV => PrimitiveValue::I64(parse_values(text, |s| parse_signed(s, i64::MIN, i64::MAX))?),
        VR::FL | VR::OF => PrimitiveValue::F32(parse_values(text, parse_f32)?),
        VR::FD | VR::OD => PrimitiveValue::F64(parse_values(text, parse_f64)?),
        VR::IS => PrimitiveValue::Strs(parse_values(text, |s| validate_is(s).map(|()| s.to_string()))?),
        VR::DS => PrimitiveValue::Strs(parse_values(text, |s| validate_ds(s).map(|()| s.to_string()))?),
        VR::AT => PrimitiveValue::Tags(parse_values(text, parse_tag)?),
        VR::OB | VR::UN => PrimitiveValue::U8(parse_hex_bytes(lines)?.into()),
        VR::OW => PrimitiveValue::U16(parse_hex_words(lines)?.into()),
        _ => match string_rule(vr) {
            Some(rule) if rule.multi_valued => PrimitiveValue::Strs(parse_str_values(text, &rule)?),
            Some(rule) => {
                let text = if edit_mode_for_vr(vr) == EditMode::Multiline {
                    lines.join("\r\n")
                } else {
                    text.to_string()
                };
                check_str_value(&text, &rule)?;
                PrimitiveValue::from(text)
            }
            None => PrimitiveValue::from(text),
        },
    };
    if is_binary_vr(vr) && value.calculate_byte_len() > MAX_BINARY_EDIT_BYTES {
        return Err(format!(
            "Binary value too large ({} bytes, max {MAX_BINARY_EDIT_BYTES})",
            value.calculate_byte_len()
        ));
    }
    Ok(value)
}

/// Bytes as whitespace-separated tokens of an even number of hex digits; an odd total is padded with 00 to even length.
fn parse_hex_bytes(lines: &[String]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for token in lines.iter().flat_map(|line| line.split_whitespace()) {
        if token.len() % 2 != 0 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{token}: enter bytes as pairs of hex digits"));
        }
        for pair in token.as_bytes().chunks(2) {
            let pair = std::str::from_utf8(pair).map_err(|e| e.to_string())?;
            bytes.push(u8::from_str_radix(pair, 16).map_err(|e| e.to_string())?);
        }
    }
    if bytes.len() % 2 != 0 {
        bytes.push(0);
    }
    Ok(bytes)
}

/// Words as whitespace-separated tokens of 1 to 4 hex digits.
fn parse_hex_words(lines: &[String]) -> Result<Vec<u16>, String> {
    lines
        .iter()
        .flat_map(|line| line.split_whitespace())
        .map(|token| {
            if token.len() > 4 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("{token}: enter 16-bit words as 1 to 4 hex digits"));
            }
            u16::from_str_radix(token, 16).map_err(|e| e.to_string())
        })
        .collect()
}

type ValueCheck = fn(&str) -> Result<(), String>;

/// Format, length and repertoire rules of a string VR (PS3.5 6.2). Lengths are per value, in characters.
#[derive(Debug, Clone, Copy)]
struct StringRule {
    max_len: Option<usize>,
    multi_valued: bool,
    allowed: fn(char) -> bool,
    check: Option<ValueCheck>,
    /// Leading and trailing spaces are insignificant and removed from each value.
    trim: bool,
    uppercase: bool,
    /// Values may contain characters outside the default repertoire, so they depend on (0008,0005).
    charset_sensitive: bool,
    hint: &'static str,
}

const TEXT_RULE: StringRule = StringRule {
    max_len: None,
    multi_valued: true,
    allowed: is_text_char,
    check: None,
    trim: false,
    uppercase: false,
    charset_sensitive: true,
    hint: "text",
};

const ASCII_RULE: StringRule = StringRule {
    trim: true,
    charset_sensitive: false,
    ..TEXT_RULE
};

fn string_rule(vr: VR) -> Option<StringRule> {
    let rule = match vr {
        VR::AE => StringRule {
            max_len: Some(16),
            allowed: is_ae_char,
            hint: "application entity, max 16",
            ..ASCII_RULE
        },
        VR::AS => StringRule {
            max_len: Some(4),
            allowed: |c| c.is_ascii_digit() || matches!(c, 'D' | 'W' | 'M' | 'Y'),
            check: Some(validate_as),
            uppercase: true,
            hint: "age nnnD, nnnW, nnnM or nnnY",
            ..ASCII_RULE
        },
        VR::CS => StringRule {
            max_len: Some(16),
            allowed: |c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ' ' | '_'),
            uppercase: true,
            hint: "code string, A-Z 0-9 _ and space, max 16",
            ..ASCII_RULE
        },
        VR::DA => StringRule {
            max_len: Some(8),
            allowed: |c| c.is_ascii_digit(),
            check: Some(validate_da),
            hint: "date YYYYMMDD",
            ..ASCII_RULE
        },
        VR::TM => StringRule {
            max_len: Some(14),
            allowed: |c| c.is_ascii_digit() || c == '.',
            check: Some(validate_tm),
            hint: "time HH[MM[SS[.FFFFFF]]]",
            ..ASCII_RULE
        },
        VR::DT => StringRule {
            max_len: Some(26),
            allowed: |c| c.is_ascii_digit() || matches!(c, '.' | '+' | '-'),
            check: Some(validate_dt),
            hint: "date time YYYY[MM[DD[HH[MM[SS[.FFFFFF]]]]]][±HHMM]",
            ..ASCII_RULE
        },
        VR::UI => StringRule {
            max_len: Some(64),
            allowed: |c| c.is_ascii_digit() || c == '.',
            check: Some(validate_ui),
            hint: "UID, digits and dots, max 64",
            ..ASCII_RULE
        },
        VR::LO => StringRule {
            max_len: Some(64),
            hint: "text, max 64",
            ..TEXT_RULE
        },
        VR::SH => StringRule {
            max_len: Some(16),
            hint: "text, max 16",
            ..TEXT_RULE
        },
        VR::PN => StringRule {
            check: Some(validate_pn),
            hint: "person name Family^Given^Middle^Prefix^Suffix, groups separated by =",
            ..TEXT_RULE
        },
        VR::UC => TEXT_RULE,
        VR::LT => StringRule {
            max_len: Some(10240),
            multi_valued: false,
            allowed: is_multiline_char,
            hint: "multiline text, max 10240",
            ..TEXT_RULE
        },
        VR::ST => StringRule {
            max_len: Some(1024),
            multi_valued: false,
            allowed: is_multiline_char,
            hint: "multiline text, max 1024",
            ..TEXT_RULE
        },
        VR::UT => StringRule {
            multi_valued: false,
            allowed: is_multiline_char,
            hint: "multiline text",
            ..TEXT_RULE
        },
        VR::UR => StringRule {
            multi_valued: false,
            allowed: is_ae_char,
            check: Some(validate_ur),
            trim: false,
            charset_sensitive: false,
            hint: "URI or URL",
            ..TEXT_RULE
        },
        _ => return None,
    };
    Some(rule)
}

fn is_text_char(c: char) -> bool {
    !c.is_control()
}

fn is_multiline_char(c: char) -> bool {
    !c.is_control() || matches!(c, '\r' | '\n' | '\t' | '\x0C')
}

/// Printable ASCII without the value separator (AE, UR).
fn is_ae_char(c: char) -> bool {
    (' '..='~').contains(&c) && c != VALUE_SEPARATOR
}

/// Splits backslash-separated string values without trimming them unless the rule says so; every value is checked.
fn parse_str_values(text: &str, rule: &StringRule) -> Result<C<String>, String> {
    let parts: Vec<&str> = text.split(VALUE_SEPARATOR).collect();
    let is_multi = parts.len() > 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let value = if rule.trim { part.trim_matches([' ', '\0']) } else { part };
            check_str_value(value, rule)
                .map(|()| value.to_string())
                .map_err(|msg| if is_multi { format!("Value {}: {msg}", i + 1) } else { msg })
        })
        .collect()
}

fn check_str_value(value: &str, rule: &StringRule) -> Result<(), String> {
    if let Some(c) = value.chars().find(|&c| !(rule.allowed)(c)) {
        return Err(format!("{c:?} is not allowed for this VR"));
    }
    if value.is_empty() {
        return Ok(());
    }
    if let Some(max_len) = rule.max_len
        && value.chars().count() > max_len
    {
        return Err(format!("Value must not exceed {max_len} characters"));
    }
    rule.check.map_or(Ok(()), |check| check(value))
}

/// The dataset-dependent checks of the edit popup (character set) for a value built with `build_value` from `text`.
pub(crate) fn check_in_dataset(tag: Tag, vr: VR, text: &str, value: &PrimitiveValue, dataset: &InMemDicomObject) -> Result<(), String> {
    check_in_context(tag, string_rule(vr).as_ref(), &EditContext::for_dataset(dataset), text, value)
}

fn check_in_context(tag: Tag, rule: Option<&StringRule>, context: &EditContext, text: &str, value: &PrimitiveValue) -> Result<(), String> {
    if tag == tags::SPECIFIC_CHARACTER_SET {
        check_charset_terms(value)?;
    }
    if let Some(rule) = rule
        && rule.charset_sensitive
        && let Some(charset) = &context.charset
    {
        check_charset(text, charset)?;
    }
    Ok(())
}

fn check_charset(text: &str, charset: &SpecificCharacterSet) -> Result<(), String> {
    let representable = |text: &str| {
        if *charset == SpecificCharacterSet::ISO_IR_6 {
            text.is_ascii()
        } else {
            charset.encode(text).is_ok()
        }
    };
    if representable(text) {
        return Ok(());
    }
    let mut buf = [0u8; 4];
    let c = text.chars().find(|c| !representable(c.encode_utf8(&mut buf))).unwrap_or('?');
    Err(format!(
        "{c:?} is not representable in {}; set Specific Character Set (0008,0005), e.g. ISO_IR 192",
        charset.name()
    ))
}

fn check_charset_terms(value: &PrimitiveValue) -> Result<(), String> {
    for term in value.to_multi_str().iter().filter(|term| !term.is_empty()) {
        if SpecificCharacterSet::from_code(term).is_none() {
            return Err(format!("{term} is not a supported Specific Character Set term"));
        }
    }
    Ok(())
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a field of ASCII digits that was already checked with [`all_digits`].
fn number(digits: &str) -> u32 {
    digits.bytes().fold(0, |acc, b| acc * 10 + u32::from(b - b'0'))
}

fn days_in_month(year: u32, month: u32) -> u32 {
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

/// Checks `YYYY[MM[DD]]` (digits already verified).
fn check_date_fields(digits: &str) -> Result<(), String> {
    let year = number(&digits[..4]);
    if digits.len() >= 6 {
        let month = number(&digits[4..6]);
        if !(1..=12).contains(&month) {
            return Err(format!("Month {month:02} is out of range"));
        }
        if digits.len() >= 8 {
            let day = number(&digits[6..8]);
            if day == 0 || day > days_in_month(year, month) {
                return Err(format!("{digits} is not a valid calendar date"));
            }
        }
    }
    Ok(())
}

/// Checks `HH[MM[SS]]` (digits already verified).
fn check_time_fields(digits: &str) -> Result<(), String> {
    let limits = [23, 59, 60];
    for (i, limit) in limits.iter().enumerate().take(digits.len() / 2) {
        if number(&digits[2 * i..2 * i + 2]) > *limit {
            return Err("Time out of range (HH ≤ 23, MM ≤ 59, SS ≤ 60)".to_string());
        }
    }
    Ok(())
}

fn split_fraction(text: &str) -> (&str, Option<&str>) {
    match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    }
}

fn is_valid_fraction(fraction: Option<&str>, whole_is_complete: bool) -> bool {
    fraction.is_none_or(|f| whole_is_complete && all_digits(f) && f.len() <= 6)
}

fn validate_da(text: &str) -> Result<(), String> {
    if text.len() != 8 || !all_digits(text) {
        return Err("Enter a date as YYYYMMDD".to_string());
    }
    check_date_fields(text)
}

fn validate_tm(text: &str) -> Result<(), String> {
    let (whole, fraction) = split_fraction(text);
    if !matches!(whole.len(), 2 | 4 | 6) || !all_digits(whole) || !is_valid_fraction(fraction, whole.len() == 6) {
        return Err("Enter a time as HH[MM[SS[.FFFFFF]]]".to_string());
    }
    check_time_fields(whole)
}

fn validate_dt(text: &str) -> Result<(), String> {
    let invalid = || "Enter a date time as YYYY[MM[DD[HH[MM[SS[.FFFFFF]]]]]][±HHMM]".to_string();
    let (main, offset) = match text.find(['+', '-']) {
        Some(i) => (&text[..i], Some((text.as_bytes()[i] == b'-', &text[i + 1..]))),
        None => (text, None),
    };
    let (whole, fraction) = split_fraction(main);
    if !matches!(whole.len(), 4 | 6 | 8 | 10 | 12 | 14) || !all_digits(whole) || !is_valid_fraction(fraction, whole.len() == 14) {
        return Err(invalid());
    }
    check_date_fields(&whole[..whole.len().min(8)])?;
    if whole.len() > 8 {
        check_time_fields(&whole[8..])?;
    }
    if let Some((negative, offset)) = offset {
        if offset.len() != 4 || !all_digits(offset) || number(&offset[2..]) > 59 {
            return Err(invalid());
        }
        let hhmm = number(offset);
        if (negative && hhmm > 1200) || (!negative && hhmm > 1400) {
            return Err("UTC offset must be within -1200 and +1400".to_string());
        }
    }
    Ok(())
}

fn validate_as(text: &str) -> Result<(), String> {
    let valid = text.len() == 4 && all_digits(&text[..3]) && matches!(text.as_bytes()[3], b'D' | b'W' | b'M' | b'Y');
    if valid {
        Ok(())
    } else {
        Err("Enter an age as nnnD, nnnW, nnnM or nnnY, e.g. 042Y".to_string())
    }
}

fn validate_ui(text: &str) -> Result<(), String> {
    for component in text.split('.') {
        if component.is_empty() {
            return Err("UID components must not be empty (no leading, trailing or double dots)".to_string());
        }
        if component.len() > 1 && component.starts_with('0') {
            return Err(format!("UID component {component} must not start with 0"));
        }
    }
    Ok(())
}

fn validate_pn(text: &str) -> Result<(), String> {
    let groups: Vec<&str> = text.split('=').collect();
    if groups.len() > 3 {
        return Err("A person name has at most 3 component groups separated by =".to_string());
    }
    for group in groups {
        if group.split('^').count() > 5 {
            return Err("A person name group has at most 5 components separated by ^".to_string());
        }
        if group.chars().count() > 64 {
            return Err("Each person name group must not exceed 64 characters".to_string());
        }
    }
    Ok(())
}

fn validate_ur(text: &str) -> Result<(), String> {
    if text.starts_with(' ') {
        Err("URI must not start with a space".to_string())
    } else {
        Ok(())
    }
}

/// Parses backslash-separated values; empty input yields an empty value.
fn parse_values<T>(text: &str, parse: impl Fn(&str) -> Result<T, String>) -> Result<C<T>, String> {
    if text.trim().is_empty() {
        return Ok(C::new());
    }
    let parts: Vec<&str> = text.split(VALUE_SEPARATOR).map(str::trim).collect();
    let is_multi = parts.len() > 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, part)| parse(part).map_err(|msg| if is_multi { format!("Value {}: {msg}", i + 1) } else { msg }))
        .collect()
}

fn parse_unsigned(text: &str, max: u64) -> Result<u64, String> {
    match text.parse::<u64>() {
        Ok(v) if v <= max => Ok(v),
        _ if !text.is_empty() && text.trim_start_matches('+').bytes().all(|b| b.is_ascii_digit()) => {
            Err(format!("Value must be in [0, {max}]"))
        }
        _ => Err(format!("Enter a non-negative integer in [0, {max}]")),
    }
}

fn parse_signed(text: &str, min: i64, max: i64) -> Result<i64, String> {
    match text.parse::<i64>() {
        Ok(v) if v >= min && v <= max => Ok(v),
        _ if !text.is_empty() && text.trim_start_matches(['+', '-']).bytes().all(|b| b.is_ascii_digit()) => {
            Err(format!("Value must be in [{min}, {max}]"))
        }
        _ => Err(format!("Enter an integer in [{min}, {max}]")),
    }
}

fn parse_f32(text: &str) -> Result<f32, String> {
    text.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| "Enter a finite 32-bit floating-point number".to_string())
}

fn parse_f64(text: &str) -> Result<f64, String> {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| "Enter a finite floating-point number".to_string())
}

fn validate_is(text: &str) -> Result<(), String> {
    parse_signed(text, IS_MIN, IS_MAX)?;
    if text.len() > IS_MAX_LEN {
        return Err(format!("Integer string must not exceed {IS_MAX_LEN} characters"));
    }
    Ok(())
}

fn validate_ds(text: &str) -> Result<(), String> {
    let is_ds_char = |c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E');
    if !text.chars().all(is_ds_char) {
        return Err("Enter a decimal number".to_string());
    }
    parse_f64(text)?;
    if text.len() > DS_MAX_LEN {
        return Err(format!("Decimal string must not exceed {DS_MAX_LEN} characters"));
    }
    Ok(())
}

/// Accepts `(gggg,eeee)` as shown by the editor, `gggg,eeee` and `ggggeeee`, all in hex.
pub(crate) fn parse_tag(text: &str) -> Result<Tag, String> {
    let invalid = || "Enter a tag as (gggg,eeee), gggg,eeee or ggggeeee in hex".to_string();
    let inner = match text.strip_prefix('(') {
        Some(rest) => rest.strip_suffix(')').ok_or_else(invalid)?,
        None => text,
    };
    let (group, element) = match inner.split_once(',') {
        Some((group, element)) => (group.trim(), element.trim()),
        None if inner.len() == 8 && inner.is_ascii() => inner.split_at(4),
        None => return Err(invalid()),
    };
    let parse_hex = |part: &str| {
        (part.len() == 4 && part.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u16::from_str_radix(part, 16).ok())
            .flatten()
            .ok_or_else(invalid)
    };
    Ok(Tag(parse_hex(group)?, parse_hex(element)?))
}

/// Returns the backslash-separated value around `cursor_col` and the cursor position within it.
fn component_at(line: &str, cursor_col: usize) -> (String, usize) {
    let chars: Vec<char> = line.chars().collect();
    let col = cursor_col.min(chars.len());
    let start = chars[..col].iter().rposition(|&c| c == VALUE_SEPARATOR).map_or(0, |i| i + 1);
    let end = chars[col..]
        .iter()
        .position(|&c| c == VALUE_SEPARATOR)
        .map_or(chars.len(), |i| col + i);
    (chars[start..end].iter().collect(), col - start)
}

/// Is `c` admissible at the cursor position of `text_area` in `edit_mode`?
fn accepts_char(edit_mode: &EditMode, rule: Option<&StringRule>, text_area: &TextArea, c: char) -> bool {
    let DataCursor(row, col) = text_area.cursor();
    let (component, col_in_component) = component_at(&text_area.lines()[row], col);
    let is_numeric = matches!(
        edit_mode,
        EditMode::UnsignedInt { .. } | EditMode::SignedInt { .. } | EditMode::Float { .. }
    );
    match edit_mode {
        _ if is_numeric && c == VALUE_SEPARATOR => true,
        EditMode::UnsignedInt { .. } => is_unsigned_char(c),
        EditMode::SignedInt { .. } => is_signed_char(c, &component, col_in_component),
        EditMode::Float { .. } => is_float_char(c, &component),
        EditMode::AttributeTag => is_tag_char(c),
        EditMode::Multiline | EditMode::SingleLine => match rule {
            Some(rule) => (rule.multi_valued && c == VALUE_SEPARATOR) || (rule.allowed)(c),
            None => !c.is_control(),
        },
        EditMode::Hex { .. } => c.is_ascii_hexdigit() || c == ' ',
    }
}

/// Is this character admissible while typing an unsigned integer?
fn is_unsigned_char(c: char) -> bool {
    c.is_ascii_digit()
}

/// Is this character admissible while typing a signed integer?
fn is_signed_char(c: char, current_text: &str, cursor_col: usize) -> bool {
    if c == '-' {
        // Only allow '-' at the very beginning and only one of them
        cursor_col == 0 && !current_text.contains('-')
    } else {
        c.is_ascii_digit()
    }
}

/// Is this character admissible while typing a float?
fn is_float_char(c: char, current_text: &str) -> bool {
    match c {
        '0'..='9' => true,
        '-' => !current_text.contains('-'),
        '+' => !current_text.contains('+') && !current_text.contains('-'),
        '.' => !current_text.contains('.'),
        'e' | 'E' => !current_text.to_lowercase().contains('e'),
        _ => false,
    }
}

/// Is this character admissible while typing an attribute tag?
fn is_tag_char(c: char) -> bool {
    c.is_ascii_hexdigit() || matches!(c, '(' | ')' | ',' | ' ' | VALUE_SEPARATOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn alt_enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)
    }

    fn updated_value(state: State) -> String {
        match state {
            State::Updated(elem) => elem.to_str().unwrap().into_owned(),
            other => panic!("expected State::Updated, got {other:?}"),
        }
    }

    #[test]
    fn test_initial_text_long_single_value_untruncated() {
        let value = "A".repeat(200);
        let elem = DataElement::new(tags::STUDY_DESCRIPTION, VR::LO, PrimitiveValue::from(value.as_str()));
        assert_eq!(initial_text(&elem), vec![value]);
    }

    #[test]
    fn test_initial_text_long_multi_value_untruncated() {
        let parts: Vec<String> = (0..20).map(|i| format!("TYPE{i:02}")).collect();
        let elem = DataElement::new(tags::IMAGE_TYPE, VR::CS, PrimitiveValue::Strs(parts.iter().cloned().collect()));
        assert_eq!(initial_text(&elem), vec![parts.join("\\")]);
    }

    #[test]
    fn test_initial_text_long_multiline_untruncated() {
        let line1 = "x".repeat(100);
        let line2 = "y".repeat(100);
        let elem = DataElement::new(tags::IMAGE_COMMENTS, VR::LT, PrimitiveValue::from(format!("{line1}\r\n{line2}")));
        assert_eq!(initial_text(&elem), vec![line1, line2]);
    }

    #[test]
    fn test_new_places_cursor_at_end_of_multiline_text() {
        let elem = DataElement::new(tags::IMAGE_COMMENTS, VR::LT, PrimitiveValue::from("first line\r\nlast"));
        let edit = TagEdit::new(&elem);
        assert_eq!(edit.text_area.cursor(), (1, 4));
    }

    #[test]
    fn test_new_places_cursor_at_end_of_single_line_text() {
        let elem = DataElement::new(tags::STUDY_DESCRIPTION, VR::LO, PrimitiveValue::from("ABC"));
        let edit = TagEdit::new(&elem);
        assert_eq!(edit.text_area.cursor(), (0, 3));
    }

    #[test]
    fn test_confirm_unchanged_long_value_is_no_change() {
        let elem = DataElement::new(tags::STUDY_DESCRIPTION, VR::LO, PrimitiveValue::from("B".repeat(120)));
        let mut edit = TagEdit::new(&elem);
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Canceled));
    }

    #[test]
    fn test_confirm_unchanged_multi_value_is_no_change() {
        let elem = DataElement::new(
            tags::IMAGE_TYPE,
            VR::CS,
            PrimitiveValue::Strs(["ORIGINAL", "PRIMARY"].into_iter().map(String::from).collect()),
        );
        let mut edit = TagEdit::new(&elem);
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Canceled));
    }

    #[test]
    fn test_confirm_unchanged_multiline_is_no_change() {
        let elem = DataElement::new(
            tags::IMAGE_COMMENTS,
            VR::LT,
            PrimitiveValue::from(format!("{}\n{}", "x".repeat(90), "y".repeat(90))),
        );
        let mut edit = TagEdit::new(&elem);
        assert!(matches!(edit.handle_key_event(alt_enter()), State::Canceled));
    }

    #[test]
    fn test_edit_long_value_keeps_full_content() {
        let value = "C".repeat(150);
        let elem = DataElement::new(tags::LONG_CODE_VALUE, VR::UC, PrimitiveValue::from(value.as_str()));
        let mut edit = TagEdit::new(&elem);
        edit.handle_key_event(key(KeyCode::Char('Z')));
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), format!("{value}Z"));
    }

    #[test]
    fn test_edit_long_multiline_keeps_full_content() {
        let line1 = "x".repeat(100);
        let line2 = "y".repeat(100);
        let elem = DataElement::new(tags::IMAGE_COMMENTS, VR::LT, PrimitiveValue::from(format!("{line1}\r\n{line2}")));
        let mut edit = TagEdit::new(&elem);
        edit.handle_key_event(key(KeyCode::Char('Z')));
        assert_eq!(updated_value(edit.handle_key_event(alt_enter())), format!("{line1}\r\n{line2}Z"));
    }

    fn lines(text: &str) -> Vec<String> {
        vec![text.to_string()]
    }

    fn build(vr: VR, text: &str) -> Result<PrimitiveValue, String> {
        build_value(vr, &lines(text))
    }

    fn type_text(edit: &mut TagEdit, text: &str) {
        for c in text.chars() {
            edit.handle_key_event(key(KeyCode::Char(c)));
        }
    }

    fn clear(edit: &mut TagEdit) {
        edit.text_area.select_all();
        edit.text_area.cut();
    }

    fn updated_element(state: State) -> TagElement {
        match state {
            State::Updated(elem) => elem,
            other => panic!("expected State::Updated, got {other:?}"),
        }
    }

    #[test]
    fn test_build_unsigned_boundaries() {
        assert_eq!(build(VR::US, "0"), Ok(PrimitiveValue::from(0u16)));
        assert_eq!(build(VR::US, "65535"), Ok(PrimitiveValue::from(u16::MAX)));
        assert!(build(VR::US, "65536").is_err());
        assert!(build(VR::US, "-1").is_err());
        assert_eq!(build(VR::UL, "4294967295"), Ok(PrimitiveValue::from(u32::MAX)));
        assert!(build(VR::UL, "4294967296").is_err());
        assert_eq!(build(VR::UV, "18446744073709551615"), Ok(PrimitiveValue::from(u64::MAX)));
        assert!(build(VR::UV, "18446744073709551616").is_err());
        assert!(build(VR::UV, "1.5").is_err());
    }

    #[test]
    fn test_build_signed_boundaries() {
        assert_eq!(build(VR::SS, "-32768"), Ok(PrimitiveValue::from(i16::MIN)));
        assert_eq!(build(VR::SS, "32767"), Ok(PrimitiveValue::from(i16::MAX)));
        assert!(build(VR::SS, "32768").is_err());
        assert!(build(VR::SS, "-32769").is_err());
        assert_eq!(build(VR::SL, "-2147483648"), Ok(PrimitiveValue::from(i32::MIN)));
        assert_eq!(build(VR::SL, "2147483647"), Ok(PrimitiveValue::from(i32::MAX)));
        assert!(build(VR::SL, "2147483648").is_err());
        assert_eq!(build(VR::SV, "-9223372036854775808"), Ok(PrimitiveValue::from(i64::MIN)));
        assert_eq!(build(VR::SV, "9223372036854775807"), Ok(PrimitiveValue::from(i64::MAX)));
        assert!(build(VR::SV, "9223372036854775808").is_err());
        assert!(build(VR::SV, "abc").is_err());
    }

    #[test]
    fn test_build_float_boundaries() {
        assert_eq!(build(VR::FL, "3.4028235e38"), Ok(PrimitiveValue::from(f32::MAX)));
        assert_eq!(build(VR::FL, "-1.5"), Ok(PrimitiveValue::from(-1.5f32)));
        assert!(build(VR::FL, "1e39").is_err());
        assert!(build(VR::FL, "inf").is_err());
        assert_eq!(build(VR::FD, "1.7976931348623157e308"), Ok(PrimitiveValue::from(f64::MAX)));
        assert_eq!(build(VR::FD, "0.556980311870575"), Ok(PrimitiveValue::from(0.556980311870575f64)));
        assert!(build(VR::FD, "1e309").is_err());
        assert!(build(VR::FD, "NaN").is_err());
    }

    #[test]
    fn test_build_integer_string() {
        assert_eq!(build(VR::IS, "2147483647"), Ok(PrimitiveValue::from("2147483647")));
        assert_eq!(build(VR::IS, "-2147483648"), Ok(PrimitiveValue::from("-2147483648")));
        assert_eq!(build(VR::IS, "+7"), Ok(PrimitiveValue::from("+7")));
        assert!(build(VR::IS, "2147483648").is_err());
        assert!(build(VR::IS, "-2147483649").is_err());
        assert!(build(VR::IS, "1.5").is_err());
        assert!(build(VR::IS, "+00000000001").is_ok());
        assert!(build(VR::IS, "+000000000001").is_err());
    }

    #[test]
    fn test_build_decimal_string() {
        assert_eq!(build(VR::DS, "-66.6"), Ok(PrimitiveValue::from("-66.6")));
        assert_eq!(build(VR::DS, "1e5"), Ok(PrimitiveValue::from("1e5")));
        assert!(build(VR::DS, "-1.2345678901234").is_ok());
        assert!(build(VR::DS, "-1.23456789012345").is_err());
        assert!(build(VR::DS, "inf").is_err());
        assert!(build(VR::DS, "1e400").is_err());
        assert!(build(VR::DS, "abc").is_err());
    }

    #[test]
    fn test_build_multi_values() {
        assert_eq!(
            build(VR::US, "1\\2\\65535"),
            Ok(PrimitiveValue::U16([1, 2, u16::MAX].into_iter().collect()))
        );
        assert_eq!(build(VR::SS, " -1 \\ 2 "), Ok(PrimitiveValue::I16([-1, 2].into_iter().collect())));
        assert_eq!(build(VR::FD, "0.5\\-2"), Ok(PrimitiveValue::F64([0.5, -2.0].into_iter().collect())));
        assert_eq!(
            build(VR::DS, "-66.6\\-66.6\\-54.9"),
            Ok(PrimitiveValue::Strs(
                ["-66.6", "-66.6", "-54.9"].into_iter().map(String::from).collect()
            ))
        );
        assert_eq!(build(VR::US, "1\\70000"), Err("Value 2: Value must be in [0, 65535]".to_string()));
        assert!(build(VR::UL, "1\\\\2").is_err());
        assert!(build(VR::IS, "1\\").is_err());
    }

    #[test]
    fn test_build_empty_numeric_is_empty_value() {
        for vr in [
            VR::US,
            VR::UL,
            VR::UV,
            VR::SS,
            VR::SL,
            VR::SV,
            VR::FL,
            VR::FD,
            VR::IS,
            VR::DS,
            VR::AT,
        ] {
            assert_eq!(build(vr, " ").unwrap().multiplicity(), 0, "{vr}");
        }
    }

    fn at_value(tags: &[(u16, u16)]) -> PrimitiveValue {
        PrimitiveValue::Tags(tags.iter().map(|&(g, e)| Tag(g, e)).collect())
    }

    #[test]
    fn test_build_attribute_tag_formats() {
        assert_eq!(build(VR::AT, "(0008,0020)"), Ok(at_value(&[(0x0008, 0x0020)])));
        assert_eq!(build(VR::AT, "7fe0,0010"), Ok(at_value(&[(0x7FE0, 0x0010)])));
        assert_eq!(build(VR::AT, "0028 , 0009"), Ok(at_value(&[(0x0028, 0x0009)])));
        assert_eq!(build(VR::AT, "FFFFFFFF"), Ok(at_value(&[(0xFFFF, 0xFFFF)])));
        assert_eq!(
            build(VR::AT, "(0008,0020)\\00100010\\0018,1063"),
            Ok(at_value(&[(0x0008, 0x0020), (0x0010, 0x0010), (0x0018, 0x1063)]))
        );
        assert_eq!(build(VR::AT, " ").unwrap().multiplicity(), 0);
    }

    #[test]
    fn test_build_attribute_tag_rejects_invalid() {
        for text in [
            "8,20",
            "(0008,0020",
            "0008,0020)",
            "0008002",
            "000800200",
            "00G8,0020",
            "(0008,0020,0030)",
            "+008,0020",
            "0008,",
        ] {
            assert!(build(VR::AT, text).is_err(), "{text}");
        }
        assert_eq!(
            build(VR::AT, "(0008,0020)\\xyz"),
            Err("Value 2: Enter a tag as (gggg,eeee), gggg,eeee or ggggeeee in hex".to_string())
        );
    }

    #[test]
    fn test_edit_attribute_tag_initial_text_is_accepted_unchanged() {
        let elem = DataElement::new(
            tags::FRAME_INCREMENT_POINTER,
            VR::AT,
            at_value(&[(0x0018, 0x1063), (0x0018, 0x1065)]),
        );
        let mut edit = TagEdit::new(&elem);
        assert_eq!(edit.text_area.lines(), ["(0018,1063)\\(0018,1065)"]);
        type_text(&mut edit, "x\\(0054,0080)");
        assert_eq!(edit.text_area.lines(), ["(0018,1063)\\(0018,1065)\\(0054,0080)"]);
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(
            updated.value().primitive(),
            Some(&at_value(&[(0x0018, 0x1063), (0x0018, 0x1065), (0x0054, 0x0080)]))
        );
    }

    #[test]
    fn test_component_at() {
        assert_eq!(component_at("12\\-34\\5", 0), ("12".to_string(), 0));
        assert_eq!(component_at("12\\-34\\5", 3), ("-34".to_string(), 0));
        assert_eq!(component_at("12\\-34\\5", 6), ("-34".to_string(), 3));
        assert_eq!(component_at("12\\-34\\5", 99), ("5".to_string(), 1));
    }

    #[test]
    fn test_edit_us_produces_binary_value() {
        let elem = DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(148u16));
        let mut edit = TagEdit::new(&elem);
        type_text(&mut edit, "1");
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(updated.value().primitive(), Some(&PrimitiveValue::from(1481u16)));
    }

    #[test]
    fn test_edit_us_out_of_range_shows_error() {
        let elem = DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(6553u16));
        let mut edit = TagEdit::new(&elem);
        type_text(&mut edit, "6");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Editing));
        assert!(edit.error_msg.is_some());
    }

    #[test]
    fn test_edit_multi_valued_signed_keeps_all_values() {
        let elem = DataElement::new(tags::SELECTOR_SS_VALUE, VR::SS, PrimitiveValue::I16([-1, 2].into_iter().collect()));
        let mut edit = TagEdit::new(&elem);
        assert_eq!(edit.text_area.lines(), ["-1\\2"]);
        type_text(&mut edit, "\\-3-");
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(
            updated.value().primitive(),
            Some(&PrimitiveValue::I16([-1, 2, -3].into_iter().collect()))
        );
    }

    #[test]
    fn test_edit_multi_valued_decimal_string_keeps_all_values() {
        let elem = DataElement::new(tags::IMAGE_POSITION_PATIENT, VR::DS, PrimitiveValue::from("-66.6\\-66.6\\-54.9"));
        let mut edit = TagEdit::new(&elem);
        type_text(&mut edit, "x5");
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(updated.to_multi_str().unwrap().as_ref(), ["-66.6", "-66.6", "-54.95"]);
    }

    #[test]
    fn test_edit_float_filters_per_value() {
        let elem = DataElement::new(tags::SELECTOR_FD_VALUE, VR::FD, PrimitiveValue::from(1.5f64));
        let mut edit = TagEdit::new(&elem);
        clear(&mut edit);
        type_text(&mut edit, "-1.5.\\-2.5e3e");
        assert_eq!(edit.text_area.lines(), ["-1.5\\-2.5e3"]);
    }

    fn edit_with_text(tag: Tag, vr: VR, text: &str) -> TagEdit {
        let mut edit = TagEdit::new(&DataElement::new(tag, vr, PrimitiveValue::from(text)));
        clear(&mut edit);
        edit
    }

    #[test]
    fn test_paste_valid_numeric_text_is_inserted() {
        let mut edit = edit_with_text(tags::SELECTOR_FD_VALUE, VR::FD, "");
        edit.handle_paste("-1.5\\2e3\r\n");
        assert_eq!(edit.text_area.lines(), ["-1.5\\2e3"]);
        assert_eq!(edit.error_msg, None);
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(
            updated.value().primitive(),
            Some(&PrimitiveValue::F64([-1.5, 2e3].into_iter().collect()))
        );
    }

    #[test]
    fn test_paste_with_invalid_chars_is_rejected_unchanged() {
        let mut edit = edit_with_text(tags::ROWS, VR::US, "");
        type_text(&mut edit, "12");
        edit.handle_paste("3a4");
        assert_eq!(edit.text_area.lines(), ["12"]);
        assert_eq!(
            edit.error_msg.as_deref(),
            Some("Pasted text contains 'a', which is not allowed for VR US")
        );

        type_text(&mut edit, "3");
        assert_eq!(edit.error_msg, None);
        assert_eq!(edit.text_area.lines(), ["123"]);
    }

    #[test]
    fn test_paste_respects_position_dependent_filters() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "5");
        edit.handle_paste("-3");
        assert_eq!(edit.text_area.lines(), ["5"]);
        assert!(edit.error_msg.is_some());

        edit.handle_paste("\\-3");
        assert_eq!(edit.text_area.lines(), ["5\\-3"]);

        let mut edit = edit_with_text(tags::SELECTOR_FD_VALUE, VR::FD, "");
        type_text(&mut edit, "1.5");
        edit.handle_paste(".5");
        assert_eq!(edit.text_area.lines(), ["1.5"]);
    }

    #[test]
    fn test_paste_replaces_selection_before_filtering() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "-7");
        edit.text_area.select_all();
        edit.handle_paste("-9");
        assert_eq!(edit.text_area.lines(), ["-9"]);
    }

    fn select_last_chars(edit: &mut TagEdit, count: usize) {
        edit.text_area.move_cursor(ratatui_textarea::CursorMove::End);
        edit.text_area.start_selection();
        for _ in 0..count {
            edit.text_area.move_cursor(ratatui_textarea::CursorMove::Back);
        }
    }

    #[test]
    fn test_typing_replaces_selection_before_filtering() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "1\\-5");
        select_last_chars(&mut edit, 2);
        type_text(&mut edit, "-7");
        assert_eq!(edit.text_area.lines(), ["1\\-7"]);

        let mut edit = edit_with_text(tags::SELECTOR_FD_VALUE, VR::FD, "");
        type_text(&mut edit, "1.5");
        select_last_chars(&mut edit, 2);
        type_text(&mut edit, ".25");
        assert_eq!(edit.text_area.lines(), ["1.25"]);
    }

    #[test]
    fn test_typing_over_selection_still_filters_remaining_text() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "-12");
        select_last_chars(&mut edit, 1);
        type_text(&mut edit, "-");
        assert_eq!(edit.text_area.lines(), ["-12"]);
        assert!(edit.text_area.is_selecting());
    }

    #[test]
    fn test_paste_multiple_lines_into_single_line_mode_is_rejected() {
        let mut edit = edit_with_text(tags::STUDY_DESCRIPTION, VR::LO, "ABC");
        edit.handle_paste("first\nsecond");
        edit.handle_paste("first\rsecond");
        assert_eq!(edit.text_area.lines(), [""]);
        assert_eq!(edit.error_msg.as_deref(), Some("Pasted text must be a single line"));

        edit.handle_paste("tab\there");
        assert_eq!(edit.text_area.lines(), [""]);
    }

    #[test]
    fn test_paste_into_attribute_tag_mode() {
        let mut edit = edit_with_text(tags::SELECTOR_AT_VALUE, VR::AT, "");
        edit.handle_paste("(0008,0020)\n");
        assert_eq!(edit.text_area.lines(), ["(0008,0020)"]);
        edit.handle_paste("\\(0010,0010x)");
        assert_eq!(edit.text_area.lines(), ["(0008,0020)"]);
        assert!(edit.error_msg.is_some());
    }

    #[test]
    fn test_paste_multiline_keeps_line_breaks() {
        let mut edit = edit_with_text(tags::IMAGE_COMMENTS, VR::LT, "");
        edit.handle_paste("first\r\nsecond\rthird");
        assert_eq!(edit.text_area.lines(), ["first", "second", "third"]);
        assert_eq!(updated_value(edit.handle_key_event(alt_enter())), "first\r\nsecond\r\nthird");
    }

    #[test]
    fn test_newline_keys_confirm_in_single_line_mode() {
        for event in [
            key(KeyCode::Char('\n')),
            key(KeyCode::Char('\r')),
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL),
        ] {
            let mut edit = edit_with_text(tags::STUDY_DESCRIPTION, VR::LO, "");
            type_text(&mut edit, "AB");
            assert_eq!(updated_value(edit.handle_key_event(event)), "AB");
        }

        let mut edit = edit_with_text(tags::ROWS, VR::US, "");
        type_text(&mut edit, "1x");
        let state = edit.handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL));
        assert_eq!(updated_element(state).value().primitive(), Some(&PrimitiveValue::from(1u16)));
    }

    #[test]
    fn test_newline_keys_insert_line_in_multiline_mode() {
        let mut edit = edit_with_text(tags::IMAGE_COMMENTS, VR::LT, "");
        type_text(&mut edit, "a");
        edit.handle_key_event(key(KeyCode::Char('\n')));
        edit.handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL));
        type_text(&mut edit, "b");
        assert_eq!(edit.text_area.lines(), ["a", "", "b"]);
    }

    #[test]
    fn test_tab_is_ignored_in_single_line_modes() {
        for (tag, vr) in [
            (tags::STUDY_DESCRIPTION, VR::LO),
            (tags::ROWS, VR::US),
            (tags::SELECTOR_AT_VALUE, VR::AT),
        ] {
            let mut edit = edit_with_text(tag, vr, "");
            edit.handle_key_event(key(KeyCode::Tab));
            assert_eq!(edit.text_area.lines(), [""], "{vr}");
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    #[test]
    fn test_ctrl_and_alt_shortcuts_work_in_filtered_modes() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "12\\34");
        edit.handle_key_event(ctrl('a'));
        assert_eq!(edit.text_area.cursor(), (0, 0));
        type_text(&mut edit, "-");
        edit.handle_key_event(ctrl('e'));
        assert_eq!(edit.text_area.cursor(), (0, 6));
        edit.handle_key_event(ctrl('h'));
        assert_eq!(edit.text_area.lines(), ["-12\\3"]);
        edit.handle_key_event(ctrl('u'));
        assert_eq!(edit.text_area.lines(), ["-12\\34"]);
        edit.handle_key_event(alt('b'));
        assert_eq!(edit.text_area.cursor(), (0, 4));
        edit.handle_key_event(ctrl('k'));
        assert_eq!(edit.text_area.lines(), ["-12\\"]);

        let mut edit = edit_with_text(tags::SELECTOR_AT_VALUE, VR::AT, "");
        type_text(&mut edit, "0008,0020");
        edit.handle_key_event(ctrl('w'));
        assert_eq!(edit.text_area.lines(), ["0008,"]);
        edit.handle_key_event(ctrl('a'));
        edit.handle_key_event(ctrl('d'));
        assert_eq!(edit.text_area.lines(), ["008,"]);
    }

    #[test]
    fn test_modifier_chars_are_not_inserted_in_filtered_modes() {
        let mut edit = edit_with_text(tags::ROWS, VR::US, "");
        type_text(&mut edit, "12");
        for event in [
            ctrl('z'),
            alt('x'),
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL | KeyModifiers::ALT),
        ] {
            edit.handle_key_event(event);
        }
        assert_eq!(edit.text_area.lines(), ["12"]);
    }

    #[test]
    fn test_yank_in_filtered_mode_is_filtered_like_paste() {
        let mut edit = edit_with_text(tags::SELECTOR_SS_VALUE, VR::SS, "");
        type_text(&mut edit, "-12");
        edit.handle_key_event(ctrl('a'));
        edit.handle_key_event(ctrl('k'));
        assert_eq!(edit.text_area.lines(), [""]);
        type_text(&mut edit, "5");
        edit.handle_key_event(ctrl('y'));
        assert_eq!(edit.text_area.lines(), ["5"]);
        assert!(edit.error_msg.is_some());

        type_text(&mut edit, "\\");
        edit.handle_key_event(ctrl('y'));
        assert_eq!(edit.text_area.lines(), ["5\\-12"]);
        assert_eq!(edit.error_msg, None);
    }

    #[test]
    fn test_ctrl_shift_m_confirms_in_single_line_mode() {
        let mut edit = edit_with_text(tags::STUDY_DESCRIPTION, VR::LO, "");
        type_text(&mut edit, "AB");
        let state = edit.handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL | KeyModifiers::SHIFT));
        assert_eq!(updated_value(state), "AB");
    }

    #[test]
    fn test_yank_in_multiline_mode_keeps_line_breaks() {
        let mut edit = edit_with_text(tags::IMAGE_COMMENTS, VR::LT, "");
        edit.handle_paste("a\nb");
        edit.text_area.select_all();
        edit.text_area.cut();
        edit.handle_key_event(ctrl('y'));
        edit.handle_key_event(ctrl('y'));
        assert_eq!(edit.text_area.lines(), ["a", "ba", "b"]);
    }

    fn write_and_read_back(test_name: &str, elements: Vec<TagElement>) -> dicom_object::DefaultDicomObject {
        let mut obj = crate::file_open::open_file("testdata/test.dcm").expect("testdata/test.dcm must be a real DICOM file (git lfs pull)");
        for elem in elements {
            obj.put_element(elem);
        }
        let path = std::env::temp_dir().join(format!("dcmtagger_{test_name}_{}.dcm", std::process::id()));
        obj.write_to_file(&path).unwrap();
        let read_back = crate::file_open::open_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        read_back
    }

    #[test]
    fn test_edited_us_write_read_round_trip() {
        let obj = crate::file_open::open_file("testdata/test.dcm").expect("testdata/test.dcm must be a real DICOM file (git lfs pull)");
        let mut edit = TagEdit::new(obj.element(tags::ROWS).unwrap());
        clear(&mut edit);
        type_text(&mut edit, "1481");
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));

        let read_back = write_and_read_back("edited_us_round_trip", vec![updated]);
        let rows = read_back.element(tags::ROWS).unwrap();
        assert_eq!(rows.value().primitive(), Some(&PrimitiveValue::from(1481u16)));
        assert_eq!(rows.header().len.0, 2);
    }

    #[test]
    fn test_all_binary_and_numeric_vrs_write_read_round_trip() {
        let cases = [
            (tags::SELECTOR_US_VALUE, VR::US, "0\\65535"),
            (tags::SELECTOR_UL_VALUE, VR::UL, "0\\4294967295"),
            (tags::SELECTOR_UV_VALUE, VR::UV, "0\\18446744073709551615"),
            (tags::SELECTOR_SS_VALUE, VR::SS, "-32768\\32767"),
            (tags::SELECTOR_SL_VALUE, VR::SL, "-2147483648\\2147483647"),
            (tags::SELECTOR_SV_VALUE, VR::SV, "-9223372036854775808\\9223372036854775807"),
            (tags::SELECTOR_FL_VALUE, VR::FL, "-1.5\\3.4028235e38"),
            (tags::SELECTOR_FD_VALUE, VR::FD, "0.556980311870575\\-1.7976931348623157e308"),
            (tags::SELECTOR_IS_VALUE, VR::IS, "-2147483648\\2147483647"),
            (tags::SELECTOR_DS_VALUE, VR::DS, "-66.6\\1e5"),
            (tags::SELECTOR_AT_VALUE, VR::AT, "(0008,0020)\\7FE00010"),
        ];
        let elements: Vec<TagElement> = cases
            .iter()
            .map(|&(tag, vr, text)| DataElement::new(tag, vr, build(vr, text).unwrap()))
            .collect();

        let read_back = write_and_read_back("all_binary_and_numeric_vrs_round_trip", elements.clone());
        for expected in &elements {
            let actual = read_back.element(expected.tag()).unwrap();
            assert_eq!(actual.vr(), expected.vr());
            assert_eq!(actual.value().multiplicity(), 2, "{}", expected.vr());
            assert_eq!(actual.to_multi_str().unwrap(), expected.to_multi_str().unwrap(), "{}", expected.vr());
            assert_eq!(actual.value().primitive(), expected.value().primitive(), "{}", expected.vr());
        }
    }

    fn strs(values: &[&str]) -> PrimitiveValue {
        PrimitiveValue::Strs(values.iter().map(|v| v.to_string()).collect())
    }

    #[test]
    fn test_build_date() {
        assert_eq!(build(VR::DA, "20240229"), Ok(strs(&["20240229"])));
        for text in ["20230229", "2024.01.01", "20241301", "20240431", "2024010", "202401011"] {
            assert!(build(VR::DA, text).is_err(), "{text}");
        }
    }

    #[test]
    fn test_build_time() {
        for text in ["23", "2359", "235960.123456", "000000.1"] {
            assert!(build(VR::TM, text).is_ok(), "{text}");
        }
        for text in ["24", "12:00", "1260", "126061", "123", "12.5", "120000.", "120000.1234567"] {
            assert!(build(VR::TM, text).is_err(), "{text}");
        }
    }

    #[test]
    fn test_build_date_time() {
        for text in [
            "2024",
            "202402",
            "20240229",
            "2024022912",
            "20240229123059.123456",
            "20240229123059+0100",
            "2024-1200",
            "2024+1400",
        ] {
            assert!(build(VR::DT, text).is_ok(), "{text}");
        }
        for text in [
            "2024+1500",
            "2024-1201",
            "2024+0160",
            "2024+01",
            "20230229",
            "20240229240000",
            "202402291230.5",
            "20240229123059.123456+01000",
            "20240229123059.1234567+0100",
        ] {
            assert!(build(VR::DT, text).is_err(), "{text}");
        }
    }

    #[test]
    fn test_build_age_code_string_and_application_entity() {
        assert!(build(VR::AS, "042Y").is_ok());
        for text in ["42Y", "042", "042y", "042X", "0042Y"] {
            assert!(build(VR::AS, text).is_err(), "{text}");
        }
        assert_eq!(build(VR::CS, " ORIGINAL "), Ok(strs(&["ORIGINAL"])));
        assert!(build(VR::CS, "lower").is_err());
        assert!(build(VR::CS, &"A".repeat(17)).is_err());
        assert!(build(VR::AE, "STORESCP").is_ok());
        assert!(build(VR::AE, &"A".repeat(17)).is_err());
    }

    #[test]
    fn test_build_uid() {
        for text in ["0.1", "1.2.840.10008.1.2.1", "2.25.0"] {
            assert!(build(VR::UI, text).is_ok(), "{text}");
        }
        let long = format!("1.{}", "2".repeat(63));
        for text in ["1.2.03", "1..2", ".1.2", "1.2.", "1.2a", long.as_str()] {
            assert!(build(VR::UI, text).is_err(), "{text}");
        }
    }

    #[test]
    fn test_build_person_name() {
        assert!(build(VR::PN, "Doe^John^M^Dr^Jr=Ideographic=Phonetic").is_ok());
        assert!(build(VR::PN, "a=b=c=d").is_err());
        assert!(build(VR::PN, "a^b^c^d^e^f").is_err());
        assert!(build(VR::PN, &"x".repeat(65)).is_err());
        assert!(build(VR::PN, &format!("{}={}", "x".repeat(64), "y".repeat(64))).is_ok());
    }

    #[test]
    fn test_build_text_lengths_and_uri() {
        assert!(build(VR::LO, &"x".repeat(64)).is_ok());
        assert_eq!(
            build(VR::LO, &"x".repeat(65)),
            Err("Value must not exceed 64 characters".to_string())
        );
        assert!(build(VR::SH, &"x".repeat(17)).is_err());
        assert!(build(VR::UC, &"x".repeat(1000)).is_ok());
        assert!(build_value(VR::ST, &[String::from("a\\b"), "c".repeat(1019)]).is_ok());
        assert!(build_value(VR::ST, &[String::from("a\\b"), "c".repeat(1020)]).is_err());
        assert_eq!(
            build(VR::UR, "http://host/a\\b").map(|v| v.multiplicity()),
            Err("'\\\\' is not allowed for this VR".to_string())
        );
        assert!(build(VR::UR, " http://host").is_err());
        assert_eq!(build(VR::UR, "http://host"), Ok(PrimitiveValue::from("http://host")));
    }

    #[test]
    fn test_build_string_multi_values() {
        let value = build(VR::CS, "A\\B").unwrap();
        assert_eq!(value, strs(&["A", "B"]));
        assert_eq!(value.multiplicity(), 2);
        assert_eq!(build(VR::LO, " x\\y "), Ok(strs(&[" x", "y "])));
        assert_eq!(build(VR::DA, "20240101\\"), Ok(strs(&["20240101", ""])));
        assert_eq!(build(VR::LO, ""), Ok(strs(&[""])));
        assert_eq!(
            build(VR::DA, "20240101\\20240230"),
            Err("Value 2: 20240230 is not a valid calendar date".to_string())
        );
    }

    #[test]
    fn test_typing_filters_and_uppercases_restricted_vrs() {
        let mut edit = edit_with_text(tags::MODALITY, VR::CS, "");
        type_text(&mut edit, "mr-_ 1\\ct");
        assert_eq!(edit.text_area.lines(), ["MR_ 1\\CT"]);

        let mut edit = edit_with_text(tags::STUDY_DATE, VR::DA, "");
        type_text(&mut edit, "2024-01.01\\x2");
        assert_eq!(edit.text_area.lines(), ["20240101\\2"]);

        let mut edit = edit_with_text(tags::PATIENT_AGE, VR::AS, "");
        edit.handle_paste("042y");
        assert_eq!(edit.text_area.lines(), ["042Y"]);
    }

    #[test]
    fn test_invalid_string_value_keeps_popup_open() {
        let mut edit = edit_with_text(tags::STUDY_DATE, VR::DA, "");
        type_text(&mut edit, "20230229");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Editing));
        assert_eq!(edit.error_msg.as_deref(), Some("20230229 is not a valid calendar date"));
    }

    #[test]
    fn test_confirm_unchanged_non_conforming_value_is_no_change() {
        let elem = DataElement::new(tags::STUDY_DATE, VR::DA, PrimitiveValue::from("2024.01.01"));
        let mut edit = TagEdit::new(&elem);
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Canceled));
    }

    fn commit_with_charset(charset: Option<&str>, vr: VR, text: &str) -> State {
        let elem = DataElement::new(tags::PATIENT_NAME, vr, PrimitiveValue::from(""));
        let mut edit = TagEdit::with_context(&elem, EditContext::with_specific_character_set(charset));
        clear(&mut edit);
        edit.handle_paste(text);
        edit.handle_key_event(key(KeyCode::Enter))
    }

    #[test]
    fn test_charset_check() {
        for charset in [None, Some(""), Some("ISO_IR 6")] {
            assert!(
                matches!(commit_with_charset(charset, VR::PN, "Müller"), State::Editing),
                "{charset:?}"
            );
        }
        for charset in [Some("ISO_IR 100"), Some("ISO_IR 192"), Some("UNKNOWN")] {
            assert_eq!(
                updated_value(commit_with_charset(charset, VR::PN, "Müller")),
                "Müller",
                "{charset:?}"
            );
        }
        assert!(matches!(commit_with_charset(Some("ISO_IR 100"), VR::LO, "Ω"), State::Editing));
        assert_eq!(updated_value(commit_with_charset(Some("ISO_IR 126"), VR::LO, "Ω")), "Ω");
    }

    #[test]
    fn test_charset_error_names_the_character_and_the_fix() {
        let elem = DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from("M"));
        let mut edit = TagEdit::with_context(&elem, EditContext::with_specific_character_set(None));
        type_text(&mut edit, "ü");
        edit.handle_key_event(key(KeyCode::Enter));
        assert_eq!(
            edit.error_msg.as_deref(),
            Some("'ü' is not representable in ISO_IR 6; set Specific Character Set (0008,0005), e.g. ISO_IR 192")
        );
    }

    #[test]
    fn test_context_from_dataset_uses_first_charset_value() {
        let dataset = InMemDicomObject::from_element_iter([DataElement::new(
            tags::SPECIFIC_CHARACTER_SET,
            VR::CS,
            strs(&["ISO_IR 192", "ISO 2022 IR 87"]),
        )]);
        assert_eq!(EditContext::for_dataset(&dataset).charset, Some(SpecificCharacterSet::ISO_IR_192));
        assert_eq!(
            EditContext::for_dataset(&InMemDicomObject::new_empty()).charset,
            Some(SpecificCharacterSet::ISO_IR_6)
        );
    }

    #[test]
    fn test_specific_character_set_terms_are_checked() {
        let elem = DataElement::new(tags::SPECIFIC_CHARACTER_SET, VR::CS, PrimitiveValue::from(""));
        let mut edit = TagEdit::new(&elem);
        type_text(&mut edit, "ISO_IR 999");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Editing));
        clear(&mut edit);
        type_text(&mut edit, "\\ISO 2022 IR 100");
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), "\\ISO 2022 IR 100");
    }

    #[test]
    fn test_hex_initial_text_lines() {
        let bytes: Vec<u8> = (0..18).collect();
        let elem = DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::U8(bytes.into()));
        assert_eq!(initial_text(&elem), ["00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F", "10 11"]);
        let elem = DataElement::new(tags::LUT_DATA, VR::OW, PrimitiveValue::U16((0..9).map(|w| w * 0x1111).collect()));
        assert_eq!(initial_text(&elem), ["0000 1111 2222 3333 4444 5555 6666 7777", "8888"]);
        let elem = DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::Empty);
        assert_eq!(initial_text(&elem), [""]);
    }

    #[test]
    fn test_parse_hex() {
        assert_eq!(
            build(VR::OB, "0A1BFF 00"),
            Ok(PrimitiveValue::U8([0x0A, 0x1B, 0xFF, 0x00][..].into()))
        );
        assert_eq!(
            build(VR::OB, "0a 1b ff"),
            Ok(PrimitiveValue::U8([0x0A, 0x1B, 0xFF, 0x00][..].into()))
        );
        assert_eq!(build(VR::UN, ""), Ok(PrimitiveValue::U8(C::new())));
        assert_eq!(
            build_value(VR::OB, &lines("01").into_iter().chain(lines(" 02  ")).collect::<Vec<_>>()),
            Ok(PrimitiveValue::U8([1, 2][..].into()))
        );
        assert_eq!(build(VR::OW, "1 ABCD ffff"), Ok(PrimitiveValue::U16([1, 0xABCD, 0xFFFF][..].into())));
        assert_eq!(build(VR::OB, "0A1"), Err("0A1: enter bytes as pairs of hex digits".to_string()));
        assert!(build(VR::OB, "zz").is_err());
        assert_eq!(
            build(VR::OW, "12345"),
            Err("12345: enter 16-bit words as 1 to 4 hex digits".to_string())
        );
        assert!(build(VR::OB, &"00".repeat(4096)).is_ok());
        assert_eq!(
            build(VR::OB, &"00".repeat(4097)),
            Err("Binary value too large (4098 bytes, max 4096)".to_string())
        );
        assert!(build(VR::OW, &"1 ".repeat(2049)).is_err());
    }

    #[test]
    fn test_hex_round_trip_through_editor() {
        for (vr, value) in [
            (VR::OB, PrimitiveValue::U8((0..40).collect())),
            (VR::OW, PrimitiveValue::U16([0, 1, 0x8000, 0xFFFF, 0x1234, 5, 6, 7, 8][..].into())),
        ] {
            let elem = DataElement::new(tags::ICC_PROFILE, vr, value.clone());
            assert_eq!(build_value(vr, &initial_text(&elem)), Ok(value), "{vr}");
        }
    }

    #[test]
    fn test_hex_editing_keys() {
        let elem = DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::U8([1, 2][..].into()));
        let mut edit = TagEdit::new(&elem);
        type_text(&mut edit, " 0g3x");
        assert_eq!(edit.text_area.lines(), ["01 02 03"]);
        edit.handle_paste("\r\n04\t05\n");
        assert_eq!(edit.text_area.lines(), ["01 02 03", "04 05", ""]);
        edit.handle_paste("06 xy");
        assert!(edit.error_msg.is_some());
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(updated.value().primitive(), Some(&PrimitiveValue::U8([1, 2, 3, 4, 5, 0][..].into())));
    }

    #[test]
    fn test_other_numeric_binary_vrs_use_numeric_lists() {
        assert_eq!(build(VR::OF, "1.5\\-2"), Ok(PrimitiveValue::F32([1.5, -2.0][..].into())));
        assert_eq!(build(VR::OD, "0.25"), Ok(PrimitiveValue::F64([0.25][..].into())));
        assert_eq!(build(VR::OL, "4294967295"), Ok(PrimitiveValue::U32([u32::MAX][..].into())));
        assert!(build(VR::OL, "-1").is_err());
        assert_eq!(build(VR::OV, "1\\2"), Ok(PrimitiveValue::U64([1, 2][..].into())));
        assert!(build(VR::OD, &vec!["1"; 512].join("\\")).is_ok());
        assert!(build(VR::OD, &vec!["1"; 513].join("\\")).is_err());

        let elem = DataElement::new(tags::ICC_PROFILE, VR::OF, PrimitiveValue::F32([0.1, 2.5][..].into()));
        let mut edit = TagEdit::new(&elem);
        assert_eq!(edit.text_area.lines(), ["0.1\\2.5"]);
        type_text(&mut edit, "x\\3");
        let updated = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        assert_eq!(updated.value().primitive(), Some(&PrimitiveValue::F32([0.1, 2.5, 3.0][..].into())));
    }

    #[test]
    fn test_editability() {
        use dicom_core::value::{DataSetSequence, PixelFragmentSequence};
        let ok = |elem: TagElement| editability(&elem);
        assert!(ok(DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::U8(vec![0; 4096].into()))).is_ok());
        assert!(ok(DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from("x"))).is_ok());
        assert_eq!(
            ok(DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::U8(vec![0; 4098].into()))),
            Err("binary value too large to edit (4098 bytes, max 4096)".to_string())
        );
        assert_eq!(
            ok(DataElement::new(tags::LUT_DATA, VR::OW, PrimitiveValue::U16(vec![0; 2049].into()))),
            Err("binary value too large to edit (4098 bytes, max 4096)".to_string())
        );
        assert_eq!(
            ok(DataElement::new(
                tags::EXTENDED_OFFSET_TABLE,
                VR::OV,
                PrimitiveValue::U64([0][..].into())
            )),
            Err("pixel data elements cannot be edited".to_string())
        );
        let fragments = PixelFragmentSequence::new_fragments(vec![vec![0u8; 4]]);
        assert_eq!(
            ok(DataElement::new(Tag(0x0009, 0x1010), VR::OB, fragments)),
            Err("pixel data cannot be edited".to_string())
        );
        let seq: DataSetSequence<InMemDicomObject> = DataSetSequence::from(vec![InMemDicomObject::new_empty()]);
        assert_eq!(
            ok(DataElement::new(tags::REQUEST_ATTRIBUTES_SEQUENCE, VR::SQ, seq)),
            Err("open the sequence and edit its elements".to_string())
        );
    }

    #[test]
    fn test_string_and_binary_vrs_write_read_round_trip() {
        let cases = [
            (tags::IMAGE_TYPE, VR::CS, "ORIGINAL\\PRIMARY", 2),
            (tags::CALIBRATION_DATE, VR::DA, "20240229\\20231231", 2),
            (tags::NAMES_OF_INTENDED_RECIPIENTS_OF_RESULTS, VR::PN, "Doe^John\\Roe^Jane", 2),
            (tags::ADMITTING_DIAGNOSES_DESCRIPTION, VR::LO, " x\\y", 2),
            (tags::ICC_PROFILE, VR::OB, "00 01 FE FF", 4),
            (tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA, VR::OW, "0001 FFFF 8000", 3),
            (tags::FLOAT_PIXEL_DATA, VR::OF, "1.5\\-2", 2),
            (tags::SELECTOR_OD_VALUE, VR::OD, "0.25\\1e100", 2),
            (tags::SELECTOR_OL_VALUE, VR::OL, "0\\4294967295", 2),
            (tags::SELECTOR_OV_VALUE, VR::OV, "0\\18446744073709551615", 2),
            (Tag(0x0009, 0x1010), VR::UN, "0A 0B", 2),
        ];
        let elements: Vec<TagElement> = cases
            .iter()
            .map(|&(tag, vr, text, _)| DataElement::new(tag, vr, build(vr, text).unwrap()))
            .collect();

        let read_back = write_and_read_back("string_and_binary_vrs_round_trip", elements.clone());
        for (expected, &(.., multiplicity)) in elements.iter().zip(&cases) {
            let actual = read_back.element(expected.tag()).unwrap();
            assert_eq!(actual.vr(), expected.vr());
            assert_eq!(actual.value().multiplicity(), multiplicity, "{}", expected.vr());
            if is_binary_vr(expected.vr()) {
                assert_eq!(actual.value().primitive(), expected.value().primitive(), "{}", expected.vr());
            }
            assert_eq!(actual.to_multi_str().unwrap(), expected.to_multi_str().unwrap(), "{}", expected.vr());
        }
    }

    fn name_edit(value: &str) -> TagEdit {
        TagEdit::new(&DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from(value)))
    }

    fn components(edit: &TagEdit) -> [String; person_name::COMPONENTS] {
        edit.person_name.as_ref().expect("component fields").components()
    }

    #[test]
    fn test_person_name_component_fields_keys_and_trimming() {
        let mut edit = name_edit("Doe^John");
        assert_eq!(components(&edit), ["Doe", "John", "", "", ""]);
        type_text(&mut edit, "^=\\s");
        edit.handle_key_event(key(KeyCode::Tab));
        edit.handle_key_event(key(KeyCode::Down));
        type_text(&mut edit, "Q");
        edit.handle_key_event(key(KeyCode::Up));
        type_text(&mut edit, "ny");
        edit.handle_key_event(key(KeyCode::BackTab));
        edit.handle_key_event(key(KeyCode::BackTab));
        type_text(&mut edit, "Jr");
        assert_eq!(components(&edit), ["Does", "Johnny", "Q", "", "Jr"]);
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), "Does^Johnny^Q^^Jr");

        let mut edit = name_edit("Doe^John");
        edit.handle_key_event(key(KeyCode::Tab));
        for _ in 0..4 {
            edit.handle_key_event(key(KeyCode::Backspace));
        }
        assert_eq!(updated_value(edit.handle_key_event(ctrl('m'))), "Doe");
    }

    #[test]
    fn test_person_name_unchanged_is_no_change_even_with_trailing_separators() {
        let mut edit = name_edit("Doe^John^^ ");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Canceled));
        let mut edit = name_edit("Doe^John");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Esc)), State::Canceled));
    }

    #[test]
    fn test_person_name_fields_reuse_pn_validation() {
        let mut edit = name_edit("");
        edit.handle_paste(&"x".repeat(60));
        edit.handle_key_event(key(KeyCode::Tab));
        type_text(&mut edit, "abcd");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Editing));
        assert!(edit.error_msg.as_ref().unwrap().contains("64"), "{:?}", edit.error_msg);

        let mut edit = TagEdit::with_context(
            &DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from("M")),
            EditContext::with_specific_character_set(None),
        );
        type_text(&mut edit, "üller");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Enter)), State::Editing));
        assert!(edit.error_msg.as_ref().unwrap().contains("not representable"));
    }

    #[test]
    fn test_person_name_paste() {
        let mut edit = name_edit("");
        edit.handle_paste("Doe^John^^Dr\r\nsecond line");
        assert_eq!(components(&edit), ["Doe", "John", "", "Dr", ""]);
        assert!(edit.error_msg.is_none());
        edit.handle_key_event(key(KeyCode::Tab));
        edit.handle_paste("A^B");
        assert!(edit.error_msg.as_ref().unwrap().contains("'^'"));
        edit.handle_paste("ny");
        assert!(edit.error_msg.is_none());
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), "Doe^Johnny^^Dr");
    }

    #[test]
    fn test_person_name_with_groups_or_several_values_is_raw_text() {
        for value in ["Doe^John=山田^太郎", "Doe\\Roe"] {
            let mut edit = name_edit(value);
            assert!(edit.person_name.is_none(), "{value}");
            assert_eq!(edit.text_area.lines(), [value]);
            assert!(edit.vr_hint().contains("raw text"), "{}", edit.vr_hint());
            type_text(&mut edit, "^X");
            assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), format!("{value}^X"));
        }
    }

    #[test]
    fn test_person_name_render_shows_component_labels() {
        let edit = name_edit("Doe^John");
        let area = Rect::new(0, 0, 100, 20);
        let mut buf = Buffer::empty(area);
        edit.render(area, &mut buf);
        let text: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        for label in person_name::LABELS {
            assert!(text.contains(label), "{label}: {text}");
        }
        assert!(text.contains("Doe") && text.contains("John"), "{text}");
    }

    #[test]
    fn test_adding_person_name_uses_component_fields() {
        let mut edit = name_edit("").adding();
        assert!(edit.person_name.is_some());
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), "");
    }

    #[test]
    fn test_edited_person_name_write_read_round_trip() {
        let mut edit = name_edit("Doe^John");
        edit.handle_key_event(key(KeyCode::Tab));
        edit.handle_key_event(key(KeyCode::Tab));
        type_text(&mut edit, "Q");
        edit.handle_key_event(key(KeyCode::Tab));
        type_text(&mut edit, "Dr");
        let element = updated_element(edit.handle_key_event(key(KeyCode::Enter)));
        let read_back = write_and_read_back("person_name", vec![element]);
        let value = read_back.element(tags::PATIENT_NAME).unwrap().to_str().unwrap().into_owned();
        assert_eq!(value.trim_end(), "Doe^John^Q^Dr");
        assert_eq!(components(&name_edit(&value)), ["Doe", "John", "Q", "Dr", ""]);
    }

    fn scoped(elem: &TagElement) -> TagEdit {
        TagEdit::new(elem).with_scopes(vec![
            "This file".to_string(),
            "Series (3 files)".to_string(),
            "Study (5 files)".to_string(),
        ])
    }

    #[test]
    fn test_scope_row_hands_the_typed_value_to_a_wider_scope() {
        let elem = DataElement::new(tags::MANUFACTURER, VR::LO, PrimitiveValue::from("Acme"));
        let mut edit = scoped(&elem);
        type_text(&mut edit, "X");
        assert!(matches!(edit.handle_key_event(key(KeyCode::Right)), State::Editing));
        edit.handle_key_event(key(KeyCode::Tab));
        assert!(matches!(edit.handle_key_event(key(KeyCode::Char('q'))), State::Editing));
        assert!(matches!(edit.handle_key_event(key(KeyCode::Left)), State::ChangeScope(2, value) if value == "AcmeX"));
        assert!(matches!(edit.handle_key_event(key(KeyCode::Char('l'))), State::ChangeScope(1, _)));
        edit.handle_key_event(key(KeyCode::BackTab));
        type_text(&mut edit, "Y");
        assert_eq!(updated_value(edit.handle_key_event(key(KeyCode::Enter))), "AcmeXY");

        assert!(TagEdit::new(&elem).with_scopes(vec!["This file".to_string()]).scopes.is_empty());
    }

    #[test]
    fn test_scope_row_with_person_name_components() {
        let elem = DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from("Doe^John"));
        let mut edit = scoped(&elem);
        edit.handle_key_event(key(KeyCode::BackTab));
        assert!(edit.scope_focused);
        edit.handle_key_event(key(KeyCode::BackTab));
        assert_eq!((edit.scope_focused, edit.person_name.as_ref().unwrap().focus()), (false, 4));
        edit.handle_key_event(key(KeyCode::Tab));
        assert!(edit.scope_focused);
        edit.handle_key_event(key(KeyCode::Tab));
        edit.handle_key_event(key(KeyCode::Down));
        type_text(&mut edit, "ny");
        edit.handle_key_event(key(KeyCode::BackTab));
        edit.handle_key_event(key(KeyCode::BackTab));
        assert!(matches!(edit.handle_key_event(key(KeyCode::Right)), State::ChangeScope(1, value) if value == "Doe^Johnny"));

        let edit = scoped(&elem).with_value("Roe^Jane^^Dr");
        assert_eq!(edit.person_name.as_ref().unwrap().value(), "Roe^Jane^^Dr");
    }

    #[test]
    fn test_multi_line_values_stay_in_this_file() {
        let elem = DataElement::new(tags::IMAGE_COMMENTS, VR::LT, PrimitiveValue::from("one"));
        let mut edit = scoped(&elem);
        edit.handle_key_event(key(KeyCode::Enter));
        type_text(&mut edit, "two");
        edit.handle_key_event(key(KeyCode::Tab));
        assert!(matches!(edit.handle_key_event(key(KeyCode::Right)), State::Editing));
        assert_eq!(edit.error_msg.as_deref(), Some("multi-line values can only be set in this file"));
        let edit = scoped(&elem).with_value("a\nb");
        assert_eq!(edit.text_area.lines(), ["a", "b"]);
    }
}
