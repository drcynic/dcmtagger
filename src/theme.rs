use crate::dicom::LINE_BREAK_MARKER;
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

pub fn visual_selection() -> Style {
    Style::default().bg(Color::Rgb(72, 58, 52))
}

pub fn visual_selection_cursor() -> Style {
    Style::default().bg(Color::Rgb(104, 82, 70))
}

/// Text of tree nodes changed since load or last save and the "● n modified" chip; not orange, which "Item n" nodes use.
pub fn modified() -> Style {
    Style::default().fg(YELLOW)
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

const KEY_HINT_SEPARATOR_WIDTH: usize = 2;

/// Visible width of `key_hints` output, without the separator after the last hint.
pub fn key_hints_width(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(Span::width)
        .sum::<usize>()
        .saturating_sub(KEY_HINT_SEPARATOR_WIDTH)
}

/// Like `key_hints`, but drops whole hints before the last `pinned_tail` ones until the result fits into `max_width`.
/// The separator after the last hint is not counted.
pub fn key_hints_fitting<'a>(hints: &[(&'a str, &'a str)], max_width: usize, pinned_tail: usize) -> Vec<Span<'a>> {
    let hint_width = |(key, desc): &(&str, &str)| key.chars().count() + desc.chars().count() + 1 + KEY_HINT_SEPARATOR_WIDTH;
    let mut kept = hints.to_vec();
    let mut width: usize = kept.iter().map(hint_width).sum::<usize>().saturating_sub(KEY_HINT_SEPARATOR_WIDTH);
    while width > max_width && kept.len() > pinned_tail {
        let removed = kept.remove(kept.len() - pinned_tail - 1);
        width -= hint_width(&removed);
    }
    key_hints(&kept)
}

/// Shortens `text` to at most `max_chars` characters, ending with `…` if anything was cut.
pub fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    if max_chars > 0 {
        truncated.push('…');
    }
    truncated
}

fn value_spans(value: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (idx, part) in value.split(LINE_BREAK_MARKER).enumerate() {
        if idx > 0 {
            spans.push(Span::styled(LINE_BREAK_MARKER.to_string(), muted()));
        }
        if !part.is_empty() {
            spans.push(Span::styled(part.to_string(), Style::default().fg(VALUE)));
        }
    }
    spans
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
                spans.extend(value_spans(value));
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
        let mut spans = value_spans(value);
        spans.push(owned(meta, muted()));
        return spans;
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
    fn key_hints_fitting_drops_hints_before_pinned_tail() {
        let hints = [("a", "one"), ("b", "two"), ("c", "three"), ("q", "quit")];
        let all = key_hints_width(&key_hints(&hints));
        assert_eq!(key_hints_fitting(&hints, all, 1), key_hints(&hints));

        let spans = key_hints_fitting(&hints, all - 1, 1);
        assert_eq!(texts(&spans), vec!["a", " one  ", "b", " two  ", "q", " quit  "]);

        let spans = key_hints_fitting(&hints, 0, 1);
        assert_eq!(texts(&spans), vec!["q", " quit  "]);
    }

    #[test]
    fn key_hints_fitting_ignores_trailing_separator() {
        let hints = [("a", "one"), ("q", "quit")];
        let visible = key_hints_width(&key_hints(&hints));
        assert_eq!(visible, "a one  q quit".len());
        assert_eq!(key_hints_fitting(&hints, visible, 1), key_hints(&hints));
        assert_eq!(texts(&key_hints_fitting(&hints, visible - 1, 1)), vec!["q", " quit  "]);
    }

    #[test]
    fn truncates_char_safe_with_ellipsis() {
        assert_eq!(truncate_with_ellipsis("short", 5), "short");
        assert_eq!(truncate_with_ellipsis("longer", 5), "long…");
        assert_eq!(truncate_with_ellipsis("äöüßé", 3), "äö…");
        assert_eq!(truncate_with_ellipsis("abc", 1), "…");
        assert_eq!(truncate_with_ellipsis("abc", 0), "");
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
    fn line_break_markers_are_muted_in_values() {
        let spans = node_spans("0081 InstitutionAddress (ST, 12): a↵b↵", 2);
        assert_eq!(texts(&spans), vec!["0081", " InstitutionAddress", " (ST, 12): ", "a", "↵", "b", "↵"]);
        assert_eq!(spans[3].style.fg, Some(VALUE));
        assert_eq!(spans[4].style.fg, Some(MUTED));
        assert_eq!(spans[6].style.fg, Some(MUTED));

        let spans = node_spans("a↵b[4] - a.dcm", 3);
        assert_eq!(texts(&spans), vec!["a", "↵", "b", "[4] - a.dcm"]);
        assert_eq!(spans[1].style.fg, Some(MUTED));
    }

    #[test]
    fn multibyte_text_does_not_panic() {
        node_spans("äöüß", 2);
        node_spans("ä [x] - ü", 3);
    }
}
