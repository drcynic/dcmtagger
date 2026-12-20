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
    num_rows: usize,
}

impl HelpOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        let popup_area = popup_area(area);
        let rows = wrapped_help_rows(content_width(popup_area));
        self.visible_height = popup_area.height.saturating_sub(2) as usize;
        self.num_rows = rows.len();
        self.scroll_offset = self.scroll_offset.min(self.max_scroll_offset());
        render_help_overlay(popup_area, buf, rows, self.scroll_offset);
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
        self.num_rows.saturating_sub(self.visible_height)
    }
}

const HORIZONTAL_PADDING: u16 = 1;
const KEY_DESC_SEPARATOR: &str = " - ";
const KEY_DESC_GAP: &str = "  ";
const MIN_DESC_WIDTH: usize = 12;
const NARROW_DESC_INDENT: usize = 4;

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

fn content_width(popup_area: Rect) -> usize {
    popup_area.width.saturating_sub(2 + 2 * HORIZONTAL_PADDING) as usize
}

fn render_help_overlay(popup_area: Rect, buf: &mut Buffer, rows: Vec<Line<'static>>, scroll_offset: usize) {
    Clear.render(popup_area, buf);

    let visible_height = popup_area.height.saturating_sub(2) as usize;
    let help_text = rows.into_iter().skip(scroll_offset).take(visible_height).collect::<Vec<_>>();

    let help_block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .style(theme::base())
        .padding(Padding::horizontal(HORIZONTAL_PADDING))
        .title(Line::from(theme::chip("Help")))
        .title_bottom(Line::from(theme::key_hints(&[("j/k", "scroll"), ("?/esc", "close")])).right_aligned());

    Paragraph::new(help_text).block(help_block).render(popup_area, buf);
}

fn wrapped_help_rows(width: usize) -> Vec<Line<'static>> {
    HELP_TEXT.iter().flat_map(|line| wrap_help_line(line, width.max(1))).collect()
}

fn wrap_help_line(line: &'static str, width: usize) -> Vec<Line<'static>> {
    let key_style = theme::accent().add_modifier(Modifier::BOLD);
    let desc_style = Style::default().fg(theme::FG);

    let Some((keys, desc)) = line.split_once(KEY_DESC_SEPARATOR) else {
        let heading_style = theme::accent().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        return indented_rows(line, 0, width, heading_style);
    };

    let desc_column = text_width(keys) + KEY_DESC_GAP.len();
    if width >= desc_column + MIN_DESC_WIDTH {
        let mut desc_rows = wrap_text(desc, width - desc_column).into_iter();
        let first_row = Line::from(vec![
            Span::styled(keys, key_style),
            Span::styled(KEY_DESC_GAP, theme::muted()),
            Span::styled(desc_rows.next().unwrap_or_default(), desc_style),
        ]);
        std::iter::once(first_row)
            .chain(desc_rows.map(|row| Line::from(Span::styled(format!("{:desc_column$}{row}", ""), desc_style))))
            .collect()
    } else {
        let key_indent = keys.len() - keys.trim_start().len();
        let mut rows = indented_rows(keys.trim(), key_indent, width, key_style);
        rows.extend(indented_rows(desc, NARROW_DESC_INDENT, width, desc_style));
        rows
    }
}

fn indented_rows(text: &str, indent: usize, width: usize, style: Style) -> Vec<Line<'static>> {
    let indent = indent.min(width.saturating_sub(1));
    wrap_text(text, width - indent)
        .into_iter()
        .map(|row| Line::from(Span::styled(format!("{:indent$}{row}", ""), style)))
        .collect()
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in text.split(' ').filter(|word| !word.is_empty()) {
        for chunk in split_to_width(word, width) {
            if !row.is_empty() && text_width(&row) + 1 + text_width(chunk) > width {
                rows.push(std::mem::take(&mut row));
            }
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(chunk);
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

fn split_to_width(word: &str, width: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut chunk_width = 0;
    for (index, ch) in word.char_indices() {
        let ch_width = text_width(&word[index..index + ch.len_utf8()]);
        if chunk_width + ch_width > width && index > start {
            chunks.push(&word[start..index]);
            start = index;
            chunk_width = 0;
        }
        chunk_width += ch_width;
    }
    chunks.push(&word[start..]);
    chunks
}

fn text_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn help_text<'a>() -> Vec<&'a str> {
    raw_help_text().lines().collect::<Vec<&'a str>>()
}

const fn raw_help_text() -> &'static str {
    r#"Global:
  Q                    - Quit (press twice to discard unsaved changes)
  1                    - Sort tree by directory and filename
  2                    - Sort tree by tags per series
  3                    - Sort tree by tags per series, only showing tags with different values
  4                    - Sort tree by patient/study/series (compact); press again to toggle all levels
  i                    - Edit selected tag; on a tag header or a node with several files: set a tag in many files
  a                    - Add an element next to the selection (on a sequence: add an empty item)
  d                    - Delete the selected element or sequence item
  A                    - Anonymize the files below the selected node (DICOM PS3.15 Basic Profile and options)
  w                    - Save modified files (nodes changed since loading or saving are shown in yellow)
  D                    - Show all unsaved changes, by file or by tag (Enter jumps to the element)
  s                    - Send files to a DICOM receiver (C-STORE)
  u                    - Undo last edit
  r                    - Redo last edit
  I                    - Toggle image display (Kitty graphics protocol)
  o                    - Toggle DICOM overlays (60xx) on the image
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

  Tab                  - Enter image mode (when an image or a series grid is shown)
  ,/.                  - Previous/next frame of a multi-frame image

Search:
  any text             - Search incrementally (case-insensitive) while typing
  Esc                  - Leave and clear search text
  Backspace            - Leave and clear search text if it is empty
  Enter                - Leave and keep search text

Edit:
  Esc                  - Leave and discard changes
  Enter                - Leave and apply changes (inserts a newline for LT/ST/UT; confirms hex values)
  alt+Enter            - Leave and apply changes for LT/ST/UT
  Tab/shift+Tab        - Next/previous field: scope (if offered) and value (person names: each component)
  ↑/↓                  - Next/previous person name (PN) component field
  ←/→/h/l/Space        - On the scope: series, study or subtree continue in the multi-edit with the value
  \                    - Separates values of multi-valued elements

Multi-edit:
  Tab/shift+Tab        - Next/previous field (a person name has one per component)
  ←/→/h/l/Space        - Change the focused choice (scope, mode, order, add missing); scope This file: back to edit
  ↑/↓/page-up/down     - Scroll the preview
  j/k                  - Scroll the preview (outside text fields)
  ctrl+n/ctrl+p        - Scroll the preview down/up (also in text fields)
  ↑/↓/ctrl+n/ctrl+p    - In the tag field: choose among the matching keywords (also when adding with a)
  Enter/Tab            - In the tag field: take the chosen keyword (selected again when refocused)
  Enter                - Apply to all listed files as one undo step (blocked while a file shows an error)
  Esc                  - Leave and discard changes

Move:
  v                    - Add the node to the selection or remove it (patients, studies, series, directories, files)
  V                    - Start a block selection; moving extends it, V again adds the block to the selection
  x                    - Mark files below the selected nodes, else below the cursor, for moving (again to unmark)
  p                    - Move marked files into the study of the selected node (press twice)
  P                    - Move marked files to the patient of the selected node as a new study (press twice)
  Esc                  - Clear the block, else the selection, else the move mark

Anonymize:
  j/k/↑/↓/Tab          - Move between target, options and fields
  Space/←/→            - Toggle the focused option, or the target between selection and all files
  a                    - Toggle the target between selection and all loaded files
  Enter                - Anonymize the target as one undo step
  Esc                  - Leave without changes (after applying: any key closes the review list)

Modifications:
  j/k/↑/↓              - Move (ctrl+d/u/f/b, page-up/down and g/G as in the tree)
  Enter                - Expand/collapse a file or tag row; on a change: jump to its element in the tree
  Space/h/l            - Toggle/collapse/expand the file or tag row (h on a change: back to its row)
  t                    - Group by file or by tag (one row per tag with its files and old → new values)
  /                    - Filter rows by tag, keyword, file or value (Enter keeps, Esc clears the filter)
  Esc/D/q              - Close (reopening keeps the view until the data changes)

Image:
  h/←/l/→              - Pan left/right (when zoomed in)
  k/↑/j/↓              - Pan up/down (when zoomed in)
  +/=/-                - Zoom in (+/=) or out (-), at most down to fit
  z                    - Reset zoom and pan
  H/L                  - Decrease/increase window width
  J/K                  - Decrease/increase window level (center)
  a                    - Reset window to the dataset window (or min/max)
  o                    - Toggle DICOM overlays (60xx)
  Space                - Play/stop a multi-frame image (loops)
  ,/.                  - Previous/next frame; slower/faster while playing
  Home/End             - First/last frame
  h/j/k/l/arrows       - Grid: move the cursor between the series
  PageUp/PageDown      - Grid: previous/next page
  Enter                - Grid: show the series under the cursor
  Tab/Esc              - Leave image mode

Send:
  j/k/↑/↓              - Select the receiver (the last used one is preselected)
  Tab/shift+Tab        - Next/previous scope: selected file, selected node, modified files, all files
  Enter                - Send the scope to the selected receiver
  t                    - Test the selected receiver (C-ECHO)
  a                    - Add a receiver (form: Tab/shift+Tab field, ←/→ TLS mode, Enter save, Esc cancel)
  e                    - Edit the selected receiver
  d d                  - Delete the selected receiver (press d twice)
  r                    - Show the results of the last send
  x                    - Cancel the running send (progress view)
  Esc/q                - Close (a running send continues, s shows its progress)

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
        loop {
            let before = overlay.scroll_offset;
            overlay.scroll_down();
            if overlay.scroll_offset == before {
                break;
            }
        }
    }

    fn non_whitespace(text: &str) -> String {
        text.chars().filter(|ch| !ch.is_whitespace()).collect()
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
        assert_eq!(overlay.scroll_offset, HELP_TEXT.len() - visible_height);

        let buf = render(&mut overlay, 200, 30);
        let lines = popup_content_lines(&buf);
        let last = lines.last().unwrap();
        assert!(last.trim_start().starts_with("?/q/Esc") && last.ends_with("Close help"), "{last:?}");
    }

    #[test]
    fn no_scrolling_when_everything_fits() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 200);
        assert!(overlay.visible_height >= HELP_TEXT.len());

        scroll_to_end(&mut overlay);
        assert_eq!(overlay.scroll_offset, 0);
    }

    #[test]
    fn scroll_offset_is_clamped_when_popup_grows() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 30);
        scroll_to_end(&mut overlay);

        render(&mut overlay, 200, 60);
        assert_eq!(overlay.scroll_offset, HELP_TEXT.len() - overlay.visible_height);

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

    #[test]
    fn wide_popup_does_not_wrap() {
        let mut overlay = HelpOverlay::new();
        render(&mut overlay, 200, 30);
        assert_eq!(overlay.num_rows, HELP_TEXT.len());
    }

    #[test]
    fn wrapped_rows_never_exceed_width() {
        for width in 1..=120 {
            for row in wrapped_help_rows(width) {
                assert!(row.width() <= width, "width {width}: {row:?}");
            }
        }
    }

    #[test]
    fn narrow_popup_loses_no_text() {
        let mut overlay = HelpOverlay::new();
        let buf = render(&mut overlay, 50, 800);
        assert!(overlay.num_rows > HELP_TEXT.len());
        assert!(overlay.visible_height >= overlay.num_rows);

        let rendered = popup_content_lines(&buf).join("\n");
        assert_eq!(
            non_whitespace(&rendered),
            non_whitespace(&raw_help_text().replace(KEY_DESC_SEPARATOR, KEY_DESC_GAP))
        );
    }

    #[test]
    fn long_descriptions_wrap_with_hanging_indent() {
        let mut overlay = HelpOverlay::new();
        let buf = render(&mut overlay, 120, 400);
        let lines = popup_content_lines(&buf);
        let edit_line = HELP_TEXT.iter().find(|line| line.trim_start().starts_with("i ")).unwrap();
        let desc_column = edit_line.split_once(KEY_DESC_SEPARATOR).unwrap().0.len() + KEY_DESC_GAP.len();

        let start = lines.iter().position(|line| line.trim_start().starts_with("i ")).unwrap();
        assert!(lines[start].ends_with(|ch: char| !ch.is_whitespace()));
        let continuation = &lines[start + 1];
        assert_eq!(continuation.len() - continuation.trim_start().len(), desc_column, "{continuation:?}");
        assert!(
            lines[start + 1..]
                .iter()
                .take_while(|line| !line.trim_start().starts_with("w "))
                .count()
                >= 1
        );
    }

    #[test]
    fn narrow_popup_scrolls_to_last_row_without_over_scrolling() {
        let (width, height) = (50, 30);
        let mut full = HelpOverlay::new();
        let expected = popup_content_lines(&render(&mut full, width, 800));
        let expected = &expected[..full.num_rows];

        let mut overlay = HelpOverlay::new();
        let mut seen = Vec::new();
        loop {
            let lines = popup_content_lines(&render(&mut overlay, width, height));
            let before = overlay.scroll_offset;
            overlay.scroll_down();
            if overlay.scroll_offset == before {
                seen.extend(lines);
                break;
            }
            seen.push(lines[0].clone());
        }

        assert_eq!(overlay.scroll_offset, overlay.num_rows - overlay.visible_height);
        assert_eq!(seen, expected);
        assert!(seen.last().unwrap().ends_with("help"), "{:?}", seen.last());

        overlay.scroll_down();
        render(&mut overlay, width, height);
        assert_eq!(overlay.scroll_offset, overlay.num_rows - overlay.visible_height);
    }
}
