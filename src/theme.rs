use ratatui::{
    style::{Color, Modifier, Style},
    text::Span,
};

pub const BG: Color = Color::Rgb(30, 32, 48);
pub const SURFACE: Color = Color::Rgb(54, 58, 89);
pub const FG: Color = Color::Rgb(202, 206, 230);
pub const MUTED: Color = Color::Rgb(110, 115, 150);
pub const BORDER: Color = Color::Rgb(80, 85, 120);
pub const ACCENT: Color = Color::Rgb(165, 175, 250);
pub const VALUE: Color = Color::Rgb(166, 209, 137);
pub const ORANGE: Color = Color::Rgb(239, 159, 118);
pub const YELLOW: Color = Color::Rgb(229, 200, 144);
pub const RED: Color = Color::Rgb(231, 130, 132);

pub fn base() -> Style {
    Style::default().fg(FG).bg(BG)
}

pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn border() -> Style {
    Style::default().fg(BORDER)
}

pub fn selection() -> Style {
    Style::default().bg(SURFACE)
}

pub fn chip<'a>(text: impl Into<String>) -> Span<'a> {
    Span::styled(
        format!(" {} ", text.into()),
        Style::default().fg(BG).bg(ACCENT).add_modifier(Modifier::BOLD),
    )
}

pub fn key_hints<'a>(hints: &[(&'a str, &'a str)]) -> Vec<Span<'a>> {
    hints
        .iter()
        .flat_map(|(key, desc)| {
            [
                Span::styled(*key, accent().add_modifier(Modifier::BOLD)),
                Span::styled(format!(" {desc}  "), muted()),
            ]
        })
        .collect()
}

/// Splits a preformatted node text (see `dicom.rs`) into colored spans.
pub fn node_spans(text: &str, depth: usize) -> Vec<Span<'static>> {
    let owned = |s: &str, style: Style| Span::styled(s.to_string(), style);

    if depth == 0 {
        return vec![owned(text, accent().add_modifier(Modifier::BOLD))];
    }
    if text.len() == 4 && text.chars().all(|c| c.is_ascii_hexdigit()) {
        return vec![owned(text, accent().add_modifier(Modifier::BOLD))];
    }
    if text.starts_with("Item ") && text[5..].chars().all(|c| c.is_ascii_digit()) {
        return vec![owned(text, Style::default().fg(ORANGE))];
    }

    let bytes = text.as_bytes();
    let is_tag_text = bytes.len() > 5 && bytes[4] == b' ' && text[..4].chars().all(|c| c.is_ascii_hexdigit());
    if is_tag_text && let Some(open) = text.find(" (") {
        let (hex, rest) = text.split_at(4);
        let (name, rest) = rest.split_at(open - 4);
        let mut spans = vec![owned(hex, muted()), owned(name, Style::default().fg(FG))];
        match rest.find("): ") {
            Some(close) => {
                let (vr, value) = rest.split_at(close + 3);
                spans.push(owned(vr, muted()));
                spans.push(owned(value, Style::default().fg(VALUE)));
            }
            None => spans.push(owned(rest, muted())),
        }
        return spans;
    }

    // element of a tag-sorted tree: "<value>[<len>] - <filename>"
    if let Some(pos) = text.rfind('[')
        && text[pos..].contains("] - ")
    {
        let (value, meta) = text.split_at(pos);
        return vec![owned(value, Style::default().fg(VALUE)), owned(meta, muted())];
    }

    if depth == 1 {
        return vec![owned(text, Style::default().fg(FG).add_modifier(Modifier::BOLD))];
    }
    vec![owned(text, Style::default().fg(FG))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(spans: &[Span]) -> Vec<String> {
        spans.iter().map(|s| s.content.to_string()).collect()
    }

    #[test]
    fn splits_tag_text_into_parts() {
        let spans = node_spans("0010 Patient's Name (PN, 8): Doe^John", 2);
        assert_eq!(texts(&spans), vec!["0010", " Patient's Name", " (PN, 8): ", "Doe^John"]);
        assert_eq!(spans[3].style.fg, Some(VALUE));
    }

    #[test]
    fn splits_tag_text_without_value() {
        let spans = node_spans("0010 Patient's Name (PN)", 2);
        assert_eq!(texts(&spans), vec!["0010", " Patient's Name", " (PN)"]);
    }

    #[test]
    fn splits_diff_element_text() {
        let spans = node_spans("Doe^John  [8] - a.dcm", 3);
        assert_eq!(texts(&spans), vec!["Doe^John  ", "[8] - a.dcm"]);
    }

    #[test]
    fn groups_and_items_are_single_spans() {
        assert_eq!(node_spans("0008", 2)[0].style.fg, Some(ACCENT));
        assert_eq!(node_spans("Item 3", 3)[0].style.fg, Some(ORANGE));
        assert_eq!(texts(&node_spans("file.dcm", 1)), vec!["file.dcm"]);
    }

    #[test]
    fn multibyte_text_does_not_panic() {
        node_spans("äöüß", 2);
        node_spans("ä [x] - ü", 3);
    }
}
