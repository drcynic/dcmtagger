use dicom_core::{DataElement, PrimitiveValue, Tag, VR, header::Header, value::C};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use tui_textarea::{Input, TextArea};

use crate::dicom::{self, TagElement};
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
}

#[derive(Debug)]
pub enum State {
    Editing,
    Canceled,
    Updated(TagElement),
}

#[derive(Debug)]
pub struct TagEdit {
    element: TagElement,
    text_area: TextArea<'static>,
    initial_lines: Vec<String>,
    edit_mode: EditMode,
    error_msg: Option<String>,
}

impl TagEdit {
    pub fn new(element: &TagElement) -> Self {
        let element = element.clone();
        let edit_mode = edit_mode_for_vr(element.vr());
        let lines = initial_text(&element);

        let mut text_area = TextArea::new(lines.clone());
        text_area.move_cursor(tui_textarea::CursorMove::Bottom);
        text_area.move_cursor(tui_textarea::CursorMove::End);
        text_area.set_cursor_line_style(Style::default());
        text_area.set_style(Style::default().fg(theme::FG).bg(theme::SURFACE));

        Self {
            element,
            text_area,
            initial_lines: lines,
            edit_mode,
            error_msg: None,
        }
    }

    /// Returns the editing [`State`] after processing the key:
    /// - [`State::Canceled`] on Esc – discard changes, or on (Alt+)Enter without changes
    /// - [`State::Updated`]  on (Alt+)Enter – carries the rebuilt [`TagElement`]
    /// - [`State::Editing`]  otherwise – key was forwarded to the text area
    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> State {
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
                if self.accepts_typed_char(c) {
                    self.text_area.input(Input::from(key_event));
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
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if self.edit_mode == EditMode::Multiline {
            self.text_area.insert_str(&text);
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
            if !accepts_char(&self.edit_mode, &preview, c) {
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
            return accepts_char(&self.edit_mode, &self.text_area, c);
        }
        let mut preview = self.text_area.clone();
        preview.cut();
        accepts_char(&self.edit_mode, &preview, c)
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
        // For multiline we allow up to 8 lines of text input
        let text_lines = if is_multiline {
            (self.text_area.lines().len() as u16).clamp(3, 8)
        } else {
            1u16
        };

        let error_rows = if self.error_msg.is_some() { 1u16 } else { 0 };
        let popup_height = 2 + 4 + error_rows + text_lines;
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
        let outer_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip("Edit Tag")))
            .title_bottom(Line::from(theme::key_hints(&[(confirm_key, "confirm"), ("esc", "cancel")])).right_aligned());

        let inner_area = outer_block.inner(popup_area);
        outer_block.render(popup_area, buf);

        // Build vertical layout inside the popup
        let mut constraints = vec![
            Constraint::Length(1), // group
            Constraint::Length(1), // element
            Constraint::Length(1), // name
            Constraint::Length(1), // vr
        ];
        if self.error_msg.is_some() {
            constraints.push(Constraint::Length(1)); // error
        }
        constraints.push(Constraint::Length(text_lines)); // input

        let rows = Layout::vertical(constraints).split(inner_area);

        let label = |text: &'static str| Span::styled(text, theme::muted());
        let value = |text: String| Span::styled(text, Style::default().fg(theme::FG));
        let tag = self.element.header().tag();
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

        // Optional error msg row
        let input_row_idx = if let Some(err) = &self.error_msg {
            Line::from(Span::styled(format!("✗ {err}"), Style::default().fg(theme::RED))).render(rows[4], buf);
            5
        } else {
            4
        };

        // Value label + textarea
        let [label_col, input_col] = Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(rows[input_row_idx]);
        label("Value    ").render(label_col, buf);
        self.text_area.render(input_col, buf);
    }

    fn try_commit(&mut self) -> State {
        let lines = self.text_area.lines();
        if lines == self.initial_lines.as_slice() {
            return State::Canceled;
        }

        match build_value(self.element.vr(), lines) {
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

    /// Short human-readable hint describing the VR constraints.
    fn vr_hint(&self) -> String {
        match &self.edit_mode {
            EditMode::Multiline => "(multiline text — Alt+Enter to confirm)".to_string(),
            EditMode::SingleLine => "(text)".to_string(),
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
pub fn is_binary_vr(vr: VR) -> bool {
    matches!(vr, VR::OB | VR::OD | VR::OF | VR::OL | VR::OV | VR::OW | VR::UN)
}

fn edit_mode_for_vr(vr: VR) -> EditMode {
    match vr {
        // Multiline text
        VR::LT | VR::ST | VR::UT => EditMode::Multiline,

        // Unsigned integers
        VR::UL => EditMode::UnsignedInt { max: u32::MAX as u64 },
        VR::US => EditMode::UnsignedInt { max: u16::MAX as u64 },
        VR::UV => EditMode::UnsignedInt { max: u64::MAX },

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
        VR::FL => EditMode::Float { is_f32: true },
        VR::FD => EditMode::Float { is_f32: false },
        VR::DS => EditMode::Float { is_f32: false },

        VR::AT => EditMode::AttributeTag,

        // Everything else is treated as single-line text
        _ => EditMode::SingleLine,
    }
}

/// Initial text to show in the editor for a given element.
fn initial_text(element: &TagElement) -> Vec<String> {
    let raw = dicom::get_editable_value_string(element);
    // Normalize line endings (\r\n or \r → \n) then split.
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|s| s.to_string())
        .collect()
}

const VALUE_SEPARATOR: char = '\\';

// DICOM PS3.5 6.2: IS is limited to 12 bytes and [-2^31, 2^31 - 1], DS to 16 bytes.
const IS_MIN: i64 = i32::MIN as i64;
const IS_MAX: i64 = i32::MAX as i64;
const IS_MAX_LEN: usize = 12;
const DS_MAX_LEN: usize = 16;

/// Builds the value to store for `vr` from the editor lines. Numeric binary VRs and AT get their native
/// representation, since writing a string value for them produces a corrupt file.
fn build_value(vr: VR, lines: &[String]) -> Result<PrimitiveValue, String> {
    let text = lines.first().map_or("", String::as_str);
    let value = match vr {
        VR::LT | VR::ST | VR::UT => PrimitiveValue::from(lines.join("\r\n")),
        VR::US => PrimitiveValue::U16(parse_values(text, |s| parse_unsigned(s, u16::MAX.into()).map(|v| v as u16))?),
        VR::UL => PrimitiveValue::U32(parse_values(text, |s| parse_unsigned(s, u32::MAX.into()).map(|v| v as u32))?),
        VR::UV => PrimitiveValue::U64(parse_values(text, |s| parse_unsigned(s, u64::MAX))?),
        VR::SS => PrimitiveValue::I16(parse_values(text, |s| {
            parse_signed(s, i16::MIN.into(), i16::MAX.into()).map(|v| v as i16)
        })?),
        VR::SL => PrimitiveValue::I32(parse_values(text, |s| {
            parse_signed(s, i32::MIN.into(), i32::MAX.into()).map(|v| v as i32)
        })?),
        VR::SV => PrimitiveValue::I64(parse_values(text, |s| parse_signed(s, i64::MIN, i64::MAX))?),
        VR::FL => PrimitiveValue::F32(parse_values(text, parse_f32)?),
        VR::FD => PrimitiveValue::F64(parse_values(text, parse_f64)?),
        VR::IS => PrimitiveValue::Strs(parse_values(text, |s| validate_is(s).map(|()| s.to_string()))?),
        VR::DS => PrimitiveValue::Strs(parse_values(text, |s| validate_ds(s).map(|()| s.to_string()))?),
        VR::AT => PrimitiveValue::Tags(parse_values(text, parse_tag)?),
        _ => PrimitiveValue::from(text),
    };
    Ok(value)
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
fn parse_tag(text: &str) -> Result<Tag, String> {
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
fn accepts_char(edit_mode: &EditMode, text_area: &TextArea, c: char) -> bool {
    let (row, col) = text_area.cursor();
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
        EditMode::Multiline | EditMode::SingleLine => !c.is_control(),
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
    use dicom_dictionary_std::tags;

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
        let elem = DataElement::new(tags::STUDY_DESCRIPTION, VR::LO, PrimitiveValue::from(value.as_str()));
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
        edit.text_area.move_cursor(tui_textarea::CursorMove::End);
        edit.text_area.start_selection();
        for _ in 0..count {
            edit.text_area.move_cursor(tui_textarea::CursorMove::Back);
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
        let mut obj = dicom_object::open_file("testdata/test.dcm").expect("testdata/test.dcm must be a real DICOM file (git lfs pull)");
        for elem in elements {
            obj.put_element(elem);
        }
        let path = std::env::temp_dir().join(format!("dcmtagger_{test_name}_{}.dcm", std::process::id()));
        obj.write_to_file(&path).unwrap();
        let read_back = dicom_object::open_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        read_back
    }

    #[test]
    fn test_edited_us_write_read_round_trip() {
        let obj = dicom_object::open_file("testdata/test.dcm").expect("testdata/test.dcm must be a real DICOM file (git lfs pull)");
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
}
