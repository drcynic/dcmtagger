use dicom_core::{DataElement, PrimitiveValue, VR, header::Header};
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
            KeyCode::Enter => {
                // Alt+Enter in multiline mode confirms; plain Enter inserts a newline.
                // Single-line/numeric: plain Enter always confirms.
                match &self.edit_mode {
                    EditMode::Multiline => {
                        if key_event.modifiers.contains(KeyModifiers::ALT) {
                            self.try_commit()
                        } else {
                            self.text_area.input(Input::from(key_event));
                            State::Editing
                        }
                    }
                    _ => self.try_commit(),
                }
            }
            KeyCode::Char(c) => {
                // For numeric VRs, filter characters before forwarding to textarea
                let current_line = self.text_area.lines()[self.text_area.cursor().0].clone();
                let cursor_col = self.text_area.cursor().1;

                let accepted = match &self.edit_mode {
                    EditMode::UnsignedInt { .. } => is_unsigned_char(c),
                    EditMode::SignedInt { .. } => is_signed_char(c, &current_line, cursor_col),
                    EditMode::Float { .. } => is_float_char(c, &current_line),
                    _ => true,
                };

                if accepted {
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

        // Validate numeric VRs before accepting
        match &self.edit_mode {
            EditMode::UnsignedInt { max } => {
                let text = lines[0].trim().to_string();
                if let Err(msg) = validate_unsigned(&text, *max) {
                    self.error_msg = Some(msg);
                    return State::Editing;
                }
            }
            EditMode::SignedInt { min, max } => {
                let text = lines[0].trim().to_string();
                if let Err(msg) = validate_signed(&text, *min, *max) {
                    self.error_msg = Some(msg);
                    return State::Editing;
                }
            }
            EditMode::Float { is_f32 } => {
                let text = lines[0].trim().to_string();
                if let Err(msg) = validate_float(&text, *is_f32) {
                    self.error_msg = Some(msg);
                    return State::Editing;
                }
            }
            _ => {}
        }

        self.error_msg = None;

        // Reconstruct the new value from the textarea lines.
        // Multiline VRs join with the DICOM text continuation character "\r\n".
        let new_value: String = if self.edit_mode == EditMode::Multiline {
            lines.join("\r\n")
        } else {
            lines[0].clone()
        };

        let updated = DataElement::new(
            self.element.header().tag(),
            self.element.vr(),
            PrimitiveValue::from(new_value.as_str()),
        );
        State::Updated(updated)
    }

    /// Short human-readable hint describing the VR constraints.
    fn vr_hint(&self) -> String {
        match &self.edit_mode {
            EditMode::Multiline => "(multiline text — Alt+Enter to confirm)".to_string(),
            EditMode::SingleLine => "(text)".to_string(),
            EditMode::UnsignedInt { max } => format!("(unsigned integer, 0 – {})", max),
            EditMode::SignedInt { min, max } => format!("(signed integer, {} – {})", min, max),
            EditMode::Float { is_f32: true } => "(32-bit float)".to_string(),
            EditMode::Float { is_f32: false } => "(64-bit float / decimal string)".to_string(),
        }
    }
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

        // Floating point
        VR::FL => EditMode::Float { is_f32: true },
        VR::FD => EditMode::Float { is_f32: false },
        VR::DS => EditMode::Float { is_f32: false },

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

fn validate_unsigned(text: &str, max: u64) -> Result<(), String> {
    match text.trim().parse::<u64>() {
        Ok(v) if v <= max => Ok(()),
        Ok(_) => Err(format!("Value must be in [0, {}]", max)),
        Err(_) => Err("Enter a non-negative integer".to_string()),
    }
}

fn validate_signed(text: &str, min: i64, max: i64) -> Result<(), String> {
    match text.trim().parse::<i64>() {
        Ok(v) if v >= min && v <= max => Ok(()),
        Ok(_) => Err(format!("Value must be in [{}, {}]", min, max)),
        Err(_) => Err(format!("Enter an integer in [{}, {}]", min, max)),
    }
}

fn validate_float(text: &str, is_f32: bool) -> Result<(), String> {
    let trimmed = text.trim();
    if is_f32 {
        trimmed
            .parse::<f32>()
            .map(|_| ())
            .map_err(|_| "Enter a valid 32-bit floating-point number".to_string())
    } else {
        trimmed
            .parse::<f64>()
            .map(|_| ())
            .map_err(|_| "Enter a valid floating-point number".to_string())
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
        assert_eq!(updated_value(edit.handle_key_event(alt_enter())), format!("{line1}Z\r\n{line2}"));
    }
}
