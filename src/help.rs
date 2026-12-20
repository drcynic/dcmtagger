use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget},
};

use crate::theme;

use std::sync::LazyLock;

static HELP_TEXT: LazyLock<Vec<&str>> = LazyLock::new(help_text);

#[derive(Debug, Default, PartialEq)]
pub struct HelpOverlay {
    scroll_offset: usize,
    visible_height: usize,
}

impl HelpOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        let popup_area = popup_area(area);
        self.visible_height = popup_area.height.saturating_sub(2) as usize;
        self.scroll_offset = self.scroll_offset.min(self.max_scroll_offset());
        render_help_overlay(popup_area, buf, self.scroll_offset);
    }

    pub fn scroll_up(&mut self) {
        if self.scroll_offset > 0 {
            self.scroll_offset -= 1;
        }
    }

    pub fn scroll_down(&mut self) {
        if self.scroll_offset < self.max_scroll_offset() {
            self.scroll_offset += 1;
        }
    }

    fn max_scroll_offset(&self) -> usize {
        num_help_text_lines().saturating_sub(self.visible_height)
    }
}

fn popup_area(area: Rect) -> Rect {
    let popup_width = (area.width as f32 * 0.6) as u16;
    let popup_height = (area.height as f32 * 0.7) as u16;
    Rect {
        x: area.x + area.width.saturating_sub(popup_width) / 2,
        y: area.y + area.height.saturating_sub(popup_height) / 2,
        width: popup_width,
        height: popup_height,
    }
}

fn render_help_overlay(popup_area: Rect, buf: &mut Buffer, scroll_offset: usize) {
    Clear.render(popup_area, buf);

    let visible_height = popup_area.height.saturating_sub(2) as usize;
    let help_text = HELP_TEXT
        .iter()
        .skip(scroll_offset)
        .take(visible_height)
        .map(|line| styled_help_line(line))
        .collect::<Vec<_>>();

    let help_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .style(theme::base())
        .padding(Padding::horizontal(1))
        .title(Line::from(theme::chip("Help")))
        .title_bottom(Line::from(theme::key_hints(&[("j/k", "scroll"), ("?/esc", "close")])).right_aligned());

    Paragraph::new(help_text).block(help_block).render(popup_area, buf);
}

fn styled_help_line(line: &str) -> Line<'_> {
    if let Some((keys, desc)) = line.split_once(" - ") {
        Line::from(vec![
            Span::styled(keys, theme::accent().add_modifier(Modifier::BOLD)),
            Span::styled("  ", theme::muted()),
            Span::styled(desc, Style::default().fg(theme::FG)),
        ])
    } else {
        Line::from(Span::styled(
            line,
            theme::accent().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ))
    }
}

fn num_help_text_lines() -> usize {
    HELP_TEXT.len()
}

fn help_text<'a>() -> Vec<&'a str> {
    raw_help_text().lines().collect::<Vec<&'a str>>()
}

const fn raw_help_text() -> &'static str {
    r#"Global:
  q/Esc                - Quit when no modified files exist
  Q                    - Quit discarding modified files
  1                    - Sort tree by filename
  2                    - Sort tree by tags
  3                    - Sort tree by tags, only showing tags with different values
  i                    - Edit selected tag (filename sort order only, no binary VRs or sequences)
  w                    - Save modified files
  u                    - Undo last edit
  r                    - Redo last edit
  I                    - Toggle image display (Kitty graphics protocol)
  /                    - Enter search mode
  ?                    - Show help

Tree view browsing:
  Enter/Space          - Toggle expand/collapse
  j/↓/ctrl+n           - Move down visible tree structure over all hierarchy levels
  k/↑/ctrl+p           - Move up visible tree structure over all hierarchy levels
  h/←                  - Collapse node or move to parent
  l/→                  - Expand node or move to first child
  H/shift+←            - Move to parent
  L/shift+→            - Move to first child (expand if collapsed)
  J/shift+↓            - Move to next sibling (same level)
  K/shift+↑            - Move to previous sibling (same level)
  g                    - Move to first element
  G                    - Move to last element
  0/^                  - Move to first sibling
  $                    - Move to last sibling
  c                    - Collapse current node and siblings
  e                    - Expand current node and siblings
  E                    - Expand current node recursively
  C                    - Collapse current node recursively

  ctrl+u               - Move half page up
  ctrl+d               - Move half page down
  ctrl+f/page-down     - Move page down
  ctrl+b/page-up       - Move page up

  n                    - Search for next occurrence if search text present
  N                    - Search for previous occurrence if search text present

Search:
  any text             - Search incrementally (case-insensitive) while typing
  Esc                  - Leave and clear search text
  Backspace            - Leave and clear search text if it is empty
  Enter                - Leave and keep search text

Edit:
  Esc                  - Leave and discard changes
  Enter                - Leave and apply changes (inserts a newline for LT/ST/UT)
  alt+Enter            - Leave and apply changes for LT/ST/UT

Help:
  j/↓                  - Scroll down
  k/↑                  - Scroll up
  ?/q/Esc              - Close help
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    const README: &str = include_str!("../README.md");

    fn readme_key_bindings() -> &'static str {
        let start = README.find("## Key bindings").expect("README.md has no '## Key bindings' section");
        let rest = &README[start + 2..];
        rest.find("\n## ").map_or(rest, |end| &rest[..end])
    }

    fn render(overlay: &mut HelpOverlay, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        overlay.render(area, &mut buf);
        buf
    }

    fn scroll_to_end(overlay: &mut HelpOverlay) {
        for _ in 0..num_help_text_lines() * 2 {
            overlay.scroll_down();
        }
    }

    fn popup_content_lines(buf: &Buffer) -> Vec<String> {
        let popup = popup_area(buf.area);
        (popup.top() + 1..popup.bottom() - 1)
            .map(|y| {
                (popup.left() + 2..popup.right() - 2)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn scroll_stops_when_last_line_reaches_bottom_edge() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 30);
        let visible_height = overlay.visible_height;
        assert_eq!(visible_height, 19);

        scroll_to_end(&mut overlay);
        assert_eq!(overlay.scroll_offset, num_help_text_lines() - visible_height);

        let buf = render(&mut overlay, 200, 30);
        let lines = popup_content_lines(&buf);
        let last = lines.last().unwrap();
        assert!(last.trim_start().starts_with("?/q/Esc") && last.ends_with("Close help"), "{last:?}");
    }

    #[test]
    fn no_scrolling_when_everything_fits() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 200);
        assert!(overlay.visible_height >= num_help_text_lines());

        scroll_to_end(&mut overlay);
        assert_eq!(overlay.scroll_offset, 0);
    }

    #[test]
    fn scroll_offset_is_clamped_when_popup_grows() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 30);
        scroll_to_end(&mut overlay);

        render(&mut overlay, 200, 60);
        assert_eq!(overlay.scroll_offset, num_help_text_lines() - overlay.visible_height);

        render(&mut overlay, 200, 200);
        assert_eq!(overlay.scroll_offset, 0);
    }

    #[test]
    fn scroll_up_stops_at_top() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 30);
        overlay.scroll_down();
        overlay.scroll_up();
        overlay.scroll_up();
        assert_eq!(overlay.scroll_offset, 0);
    }

    #[test]
    fn help_sections_match_readme() {
        let help_sections: Vec<&str> = HELP_TEXT.iter().filter_map(|line| line.strip_suffix(':')).collect();
        let readme_sections: Vec<&str> = readme_key_bindings().lines().filter_map(|line| line.strip_prefix("### ")).collect();
        assert_eq!(help_sections, readme_sections);
    }

    #[test]
    fn help_key_lines_match_readme() {
        let help_lines: Vec<&str> = HELP_TEXT
            .iter()
            .filter(|line| line.contains(" - "))
            .map(|line| line.trim())
            .collect();
        let readme_lines: Vec<&str> = readme_key_bindings()
            .lines()
            .filter(|line| line.contains(" - "))
            .map(str::trim)
            .collect();
        assert!(!help_lines.is_empty());
        assert_eq!(help_lines, readme_lines);
    }
}
