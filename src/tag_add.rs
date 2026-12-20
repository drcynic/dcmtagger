use std::str::FromStr;

use dicom_core::dictionary::DataDictionary;
use dicom_core::{Tag, VR};
use dicom_dictionary_std::StandardDataDictionary;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use ratatui_textarea::{Input, TextArea};

use crate::{tag_edit, tag_search, theme};

#[derive(Debug, PartialEq)]
pub enum State {
    Editing,
    Canceled,
    Confirmed(Tag, VR),
}

/// First step of adding an element: asks for the tag (and the VR if the dictionary does not know it).
#[derive(Debug)]
pub struct TagAdd {
    /// Where the element is added, e.g. `file.dcm › RequestAttributesSequence[1]`.
    location: String,
    text_area: TextArea<'static>,
    error_msg: Option<String>,
    hint: Option<String>,
}

impl TagAdd {
    pub fn new(location: String) -> Self {
        let mut text_area = TextArea::default();
        text_area.set_cursor_line_style(Style::default());
        text_area.set_style(Style::default().fg(theme::FG).bg(theme::SURFACE));
        Self {
            location,
            text_area,
            error_msg: None,
            hint: None,
        }
    }

    pub fn set_error(&mut self, msg: String) {
        self.error_msg = Some(msg);
    }

    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> State {
        match key_event.code {
            KeyCode::Esc => State::Canceled,
            KeyCode::Enter | KeyCode::Char('\n' | '\r') => self.confirm(),
            KeyCode::Char('m') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.confirm(),
            KeyCode::Tab => State::Editing,
            _ => {
                if self.text_area.input(Input::from(key_event)) {
                    self.error_msg = None;
                    self.update_hint();
                }
                State::Editing
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        self.text_area.insert_str(text.lines().next().unwrap_or_default());
        self.error_msg = None;
        self.update_hint();
    }

    fn update_hint(&mut self) {
        self.hint = resolution_hint(&self.text_area.lines().join(" "));
    }

    fn confirm(&mut self) -> State {
        match parse_tag_and_vr(&self.text_area.lines().join(" ")) {
            Ok((tag, vr)) => State::Confirmed(tag, vr),
            Err(msg) => {
                self.error_msg = Some(msg);
                State::Editing
            }
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let error_rows = u16::from(self.error_msg.is_some());
        let popup_height = 2 + 4 + error_rows;
        let popup_width = (area.width as f32 * 0.65) as u16;
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(popup_width) / 2,
            y: area.y + area.height.saturating_sub(popup_height) / 2,
            width: popup_width,
            height: popup_height.min(area.height),
        };
        Clear.render(popup_area, buf);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip("Add Tag")))
            .title_bottom(Line::from(theme::key_hints(&[("enter", "next"), ("esc", "cancel")])).right_aligned());
        let inner_area = block.inner(popup_area);
        block.render(popup_area, buf);

        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(error_rows),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner_area);
        let label = |text: &'static str| Span::styled(text, theme::muted());
        Line::from(vec![
            label("Into     "),
            Span::styled(self.location.clone(), Style::default().fg(theme::FG)),
        ])
        .render(rows[0], buf);
        Line::from(label("Tag as (gggg,eeee) or keyword, then the VR if it is not in the dictionary")).render(rows[1], buf);
        if let Some(err) = &self.error_msg {
            Line::from(Span::styled(format!("✗ {err}"), Style::default().fg(theme::RED))).render(rows[2], buf);
        }
        let [label_col, input_col] = Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(rows[3]);
        label("Tag      ").render(label_col, buf);
        self.text_area.render(input_col, buf);
        if let Some(hint) = &self.hint {
            let [_, hint_col] = Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(rows[4]);
            Span::styled(hint.clone(), theme::muted()).render(hint_col, buf);
        }
    }
}

/// Splits a trailing VR off; a last word of two uppercase letters that is no VR (e.g. `pat ID`) stays part of the
/// keyword text unless a hex tag precedes it.
fn split_vr(text: &str) -> Result<(&str, Option<VR>), String> {
    match text.rsplit_once(char::is_whitespace) {
        Some((rest, last)) if last.len() == 2 && last.bytes().all(|b| b.is_ascii_uppercase()) => match VR::from_str(last) {
            Ok(vr) => Ok((rest.trim(), Some(vr))),
            Err(_) if tag_edit::parse_tag(rest.trim()).is_err() => Ok((text, None)),
            Err(_) => Err(format!("unknown VR {last:?}")),
        },
        _ => Ok((text, None)),
    }
}

fn is_addable_entry(entry: tag_search::Entry, explicit_vr: Option<VR>) -> bool {
    let tag = entry.tag.inner();
    !matches!(tag.group(), 0x0002 | 0x7FE0 | 0xFFFE) && tag.element() != 0 && (explicit_vr.is_some() || entry.vr.exact().is_some())
}

/// The keyword, tag and VR `text` resolves to, with other fuzzy matches, for the hint below the input.
pub fn resolution_hint(text: &str) -> Option<String> {
    let (tag, vr) = parse_tag_and_vr(text).ok()?;
    let (tag_text, _) = split_vr(text.trim()).ok()?;
    let alternatives = if tag_edit::parse_tag(tag_text).is_ok() {
        Vec::new()
    } else {
        tag_search::lookup(tag_text, |entry| is_addable_entry(entry, None)).map_or_else(Vec::new, |(_, a)| a)
    };
    let name = StandardDataDictionary.by_tag(tag).map_or("<unknown>", |entry| entry.alias);
    let mut hint = format!("→ {name} {tag} {vr}");
    if !alternatives.is_empty() {
        hint.push_str(&format!("  · also {}", alternatives.join(", ")));
    }
    Some(hint)
}

/// Parses `<tag or keyword> [VR]` (keywords case-insensitive and fuzzy, see `tag_search`); without a VR the
/// dictionary's VR is used.
pub fn parse_tag_and_vr(text: &str) -> Result<(Tag, VR), String> {
    let text = text.trim();
    let (tag_text, explicit_vr) = split_vr(text)?;
    if tag_text.is_empty() {
        return Err("enter a tag".to_string());
    }
    let dict = StandardDataDictionary;
    let (tag, entry) = match tag_edit::parse_tag(tag_text) {
        Ok(tag) => (tag, dict.by_tag(tag)),
        Err(_) => {
            let (entry, _) = tag_search::lookup(tag_text, |entry| is_addable_entry(entry, explicit_vr))
                .ok_or_else(|| format!("unknown tag or keyword {tag_text:?}, enter (gggg,eeee) or a keyword"))?;
            (entry.tag.inner(), Some(entry))
        }
    };
    match tag.group() {
        0x0002 => return Err("file meta elements (group 0002) cannot be added".to_string()),
        0x7FE0 => return Err("pixel data elements cannot be added".to_string()),
        0xFFFE => return Err(format!("{tag} is an item delimiter, not an element")),
        _ if tag.element() == 0 => return Err("group length elements cannot be added".to_string()),
        _ => {}
    }
    match explicit_vr.or_else(|| entry.and_then(|entry| entry.vr.exact())) {
        Some(vr) => Ok((tag, vr)),
        None if entry.is_some() => Err(format!("{tag} has no unambiguous VR, enter it after the tag")),
        None => Err(format!("{tag} is not in the dictionary, enter the VR after the tag (e.g. {tag} LO)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_dictionary_std::tags;

    #[test]
    fn keywords_are_found_case_insensitively_and_fuzzy() {
        assert_eq!(parse_tag_and_vr("pat id"), Ok((tags::PATIENT_ID, VR::LO)));
        assert_eq!(parse_tag_and_vr("pat ID"), Ok((tags::PATIENT_ID, VR::LO)));
        assert_eq!(parse_tag_and_vr("patientname"), Ok((tags::PATIENT_NAME, VR::PN)));
        assert_eq!(parse_tag_and_vr("series desc SH"), Ok((tags::SERIES_DESCRIPTION, VR::SH)));
        assert!(parse_tag_and_vr("0010,0020 XX").unwrap_err().contains("unknown VR"));
        let hint = resolution_hint("pat id").unwrap();
        assert!(hint.starts_with("→ PatientID (0010,0020) LO  · also "), "{hint}");
        assert_eq!(resolution_hint("PatientID").as_deref(), Some("→ PatientID (0010,0020) LO"));
        assert_eq!(resolution_hint("zzzzqqq"), None);
    }

    #[test]
    fn parses_keywords_and_hex_tags_with_optional_vr() {
        assert_eq!(parse_tag_and_vr("PatientComments"), Ok((tags::PATIENT_COMMENTS, VR::LT)));
        assert_eq!(parse_tag_and_vr(" (0010,4000) "), Ok((tags::PATIENT_COMMENTS, VR::LT)));
        assert_eq!(parse_tag_and_vr("0010,4000 LO"), Ok((tags::PATIENT_COMMENTS, VR::LO)));
        assert_eq!(parse_tag_and_vr("(0009, 1001) DS"), Ok((Tag(0x0009, 0x1001), VR::DS)));
        assert_eq!(
            parse_tag_and_vr("ReferencedImageSequence"),
            Ok((tags::REFERENCED_IMAGE_SEQUENCE, VR::SQ))
        );
    }

    #[test]
    fn rejects_unknown_input_and_elements_that_cannot_be_added() {
        let err = |text: &str| parse_tag_and_vr(text).unwrap_err();
        assert!(err("00091001").contains("enter the VR after the tag"));
        assert!(err("NoSuchKeyword").contains("unknown tag or keyword"));
        assert!(err("0010,0010 XX").contains("unknown VR"));
        assert!(err("TransferSyntaxUID").contains("group 0002"));
        assert!(err("PixelData").contains("pixel data"));
        assert!(err("0010,0000 UL").contains("group length"));
        assert!(err("").contains("enter a tag"));
    }

    #[test]
    fn enter_confirms_and_esc_cancels() {
        let mut popup = TagAdd::new("file.dcm".to_string());
        popup.handle_paste("PatientComments\nignored");
        assert_eq!(
            popup.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            State::Confirmed(tags::PATIENT_COMMENTS, VR::LT)
        );
        popup.handle_paste("x");
        assert_eq!(
            popup.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            State::Editing
        );
        assert!(popup.error_msg.is_some());
        assert_eq!(
            popup.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            State::Canceled
        );
    }
}
