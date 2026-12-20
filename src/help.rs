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
}

impl HelpOverlay {
    pub fn new() -> Self {
        Self { scroll_offset: 0 }
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        render_help_overlay(area, buf, self.scroll_offset);
    }

    pub fn scroll_up(&mut self) {
        if self.scroll_offset > 0 {
            self.scroll_offset -= 1;
        }
    }

    pub fn scroll_down(&mut self) {
        let max_scroll = num_help_text_lines().saturating_sub(3);
        if self.scroll_offset < max_scroll {
            self.scroll_offset += 1;
        }
    }
}

fn render_help_overlay(area: Rect, buf: &mut Buffer, scroll_offset: usize) {
    // Calculate centered popup area (roughly 60% width, 70% height)
    let popup_width = (area.width as f32 * 0.6) as u16;
    let popup_height = (area.height as f32 * 0.7) as u16;
    let popup_x = (area.width.saturating_sub(popup_width)) / 2;
    let popup_y = (area.height.saturating_sub(popup_height)) / 2;

    let popup_area = Rect {
        x: area.x + popup_x,
        y: area.y + popup_y,
        width: popup_width,
        height: popup_height,
    };

    Clear.render(popup_area, buf);

    let visible_height = popup_height.saturating_sub(2) as usize;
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
    r#"Navigation:
  q/Esc                - Quit when no modified files exist
  Q                    - Quit discarding modified files
  1                    - Sort tree by filename
  2                    - Sort tree by tags
  3                    - Sort tree by tags, only showing tags with different values
  i                    - Enter edit mode for selected tag
  w                    - Save modified files
  u                    - Undo last edit
  r                    - Redo last edit
  /                    - Enter search mode
  ?                    - Show help

  Enter/Space          - Toggle expand/collapse
  j/↓/ctrl+n           - Move down visible tree structure over all hierarchy levels
  k/↑/ctrl+p           - Move up visible tree structure over all hierarchy levels
  h/←                  - Move to parent or close node
  l/→                  - Expand node or move to first child
  H/shift+←            - Move to parent
  L/shift+→            - Move to next child (expand if collapsed)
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

Search:
  n                    - Search for next occurence if search text present
  N                    - Search for prev occurence if search text present

Edit:
  Esc                 - Leave and discard changes
  Enter               - Leave and apply changes
"#
}
