use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::Style,
    widgets::Widget,
};
use ratatui_textarea::{CursorMove, Input, TextArea};

use crate::theme;

/// Components of the alphabetic group of a person name (PS3.5 6.2).
pub const COMPONENTS: usize = 5;
pub const LABELS: [&str; COMPONENTS] = ["Family", "Given", "Middle", "Prefix", "Suffix"];
const COMPONENT_SEPARATOR: char = '^';
const FORBIDDEN: [char; 3] = [COMPONENT_SEPARATOR, '=', '\\'];

/// Splits `value` into its five components, or explains why it has to be edited as raw text.
pub fn split(value: &str) -> Result<[String; COMPONENTS], &'static str> {
    let value = value.trim_end_matches([' ', '\0']);
    if value.contains('\\') {
        return Err("several values");
    }
    if value.contains('=') {
        return Err("ideographic/phonetic groups");
    }
    if value.chars().any(char::is_control) {
        return Err("control characters");
    }
    let parts: Vec<&str> = value.split(COMPONENT_SEPARATOR).collect();
    if parts.len() > COMPONENTS {
        return Err("more than 5 components");
    }
    Ok(std::array::from_fn(|i| parts.get(i).copied().unwrap_or_default().to_string()))
}

/// Joins components with `^`, without trailing empty components.
pub fn join<S: AsRef<str>>(parts: &[S]) -> String {
    let len = parts.iter().rposition(|part| !part.as_ref().is_empty()).map_or(0, |i| i + 1);
    parts[..len].iter().map(AsRef::as_ref).collect::<Vec<_>>().join("^")
}

fn is_component_char(c: char) -> bool {
    !c.is_control() && !FORBIDDEN.contains(&c)
}

fn text_area(text: &str) -> TextArea<'static> {
    let mut text_area = TextArea::new(vec![text.to_string()]);
    text_area.move_cursor(CursorMove::End);
    text_area.set_cursor_line_style(Style::default());
    text_area
}

/// Five single-line fields for the components of a person name.
#[derive(Debug, Clone)]
pub struct PersonNameFields {
    fields: [TextArea<'static>; COMPONENTS],
    focus: usize,
}

impl PersonNameFields {
    pub fn new(value: &str) -> Result<Self, &'static str> {
        let parts = split(value)?;
        Ok(Self {
            fields: std::array::from_fn(|i| text_area(&parts[i])),
            focus: 0,
        })
    }

    pub fn components(&self) -> [String; COMPONENTS] {
        std::array::from_fn(|i| self.fields[i].lines().first().cloned().unwrap_or_default())
    }

    pub fn value(&self) -> String {
        join(&self.components())
    }

    pub fn focus(&self) -> usize {
        self.focus
    }

    pub fn set_focus(&mut self, index: usize) {
        self.focus = index.min(COMPONENTS - 1);
    }

    /// Moves the focus by `delta` fields, wrapping around.
    pub fn move_focus(&mut self, delta: isize) {
        self.focus = (self.focus as isize + delta).rem_euclid(COMPONENTS as isize) as usize;
    }

    /// Forwards the key to the focused field; `^`, `=`, `\` and control characters are not inserted. Returns whether
    /// the text changed.
    pub fn handle_key(&mut self, key_event: KeyEvent) -> bool {
        if let KeyCode::Char(c) = key_event.code
            && !key_event.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && !is_component_char(c)
        {
            return false;
        }
        if matches!(key_event.code, KeyCode::Enter | KeyCode::Tab) {
            return false;
        }
        self.fields[self.focus].input(Input::from(key_event))
    }

    /// Inserts the first line of `text` into the focused field. A whole name (`Family^Given^…`) pasted into the
    /// family field replaces all fields.
    pub fn handle_paste(&mut self, text: &str) -> Result<(), String> {
        let line = text.lines().next().unwrap_or_default();
        if self.focus == 0 && line.contains(COMPONENT_SEPARATOR) {
            let parts = split(line).map_err(|reason| format!("Pasted name has {reason}"))?;
            self.fields = std::array::from_fn(|i| text_area(&parts[i]));
            return Ok(());
        }
        if let Some(c) = line.chars().find(|&c| !is_component_char(c)) {
            return Err(format!("Pasted text contains {c:?}, which a name component cannot contain"));
        }
        self.fields[self.focus].insert_str(line);
        Ok(())
    }

    pub fn render_field(&self, index: usize, area: Rect, buf: &mut Buffer, focused: bool) {
        let mut text_area = self.fields[index].clone();
        let style = if focused {
            Style::default().fg(theme::FG).bg(theme::SURFACE)
        } else {
            Style::default().fg(theme::FG)
        };
        text_area.set_style(style);
        if !focused {
            text_area.set_cursor_style(style);
        }
        text_area.render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn type_text(fields: &mut PersonNameFields, text: &str) {
        for c in text.chars() {
            fields.handle_key(key(c));
        }
    }

    #[test]
    fn split_and_join() {
        assert_eq!(split("Doe^John").unwrap(), ["Doe", "John", "", "", ""]);
        assert_eq!(split("Doe^John^M^Dr^Jr ").unwrap(), ["Doe", "John", "M", "Dr", "Jr"]);
        assert_eq!(split("").unwrap(), ["", "", "", "", ""]);
        assert_eq!(split("^John").unwrap(), ["", "John", "", "", ""]);
        assert_eq!(split("A\\B"), Err("several values"));
        assert_eq!(split("Doe=山田"), Err("ideographic/phonetic groups"));
        assert_eq!(split("a^b^c^d^e^f"), Err("more than 5 components"));
        assert_eq!(split("a\nb"), Err("control characters"));

        assert_eq!(join(&["Doe", "John", "", "", ""]), "Doe^John");
        assert_eq!(join(&["Doe", "", "", "", "Jr"]), "Doe^^^^Jr");
        assert_eq!(join(&["", "John", "", "", ""]), "^John");
        assert_eq!(join(&["", "", "", "", ""]), "");
    }

    #[test]
    fn typing_skips_separators_and_value_trims_trailing_components() {
        let mut fields = PersonNameFields::new("Doe^John^^^").unwrap();
        assert_eq!(fields.value(), "Doe^John");
        type_text(&mut fields, "^=\\s");
        assert_eq!(fields.value(), "Does^John");
        fields.move_focus(4);
        assert_eq!(fields.focus(), 4);
        type_text(&mut fields, "Jr");
        assert_eq!(fields.value(), "Does^John^^^Jr");
        fields.move_focus(1);
        assert_eq!(fields.focus(), 0);
        fields.move_focus(-1);
        assert_eq!(fields.focus(), 4);
        for _ in 0..2 {
            fields.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        assert_eq!(fields.value(), "Does^John");
        assert!(!fields.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    }

    #[test]
    fn paste_takes_the_first_line_and_splits_whole_names_in_the_family_field() {
        let mut fields = PersonNameFields::new("").unwrap();
        fields.handle_paste("Doe^John^^Dr\nignored").unwrap();
        assert_eq!(fields.components(), ["Doe", "John", "", "Dr", ""]);

        fields.set_focus(1);
        fields.handle_paste("ny\r\n").unwrap();
        assert_eq!(fields.value(), "Doe^Johnny^^Dr");
        assert!(fields.handle_paste("A^B").unwrap_err().contains("'^'"));
        assert!(fields.handle_paste("A=B").unwrap_err().contains("'='"));
        assert_eq!(fields.value(), "Doe^Johnny^^Dr");

        fields.set_focus(0);
        assert!(fields.handle_paste("a^b=c").unwrap_err().contains("ideographic"));
        assert!(fields.handle_paste("a^b^c^d^e^f").unwrap_err().contains("more than 5"));
        assert_eq!(fields.value(), "Doe^Johnny^^Dr");
    }
}
