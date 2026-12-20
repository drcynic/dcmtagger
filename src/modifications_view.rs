use std::collections::HashSet;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget},
};

use crate::dicom::{self, ElementPath};
use crate::diff::{self, Counts, DiffKind, FileDiff, Member, TagGroup};
use crate::theme;

/// Computes the diff of one modified file from its saved state.
pub type DiffFn<'a> = &'a dyn Fn(&str) -> FileDiff;

/// Files up to this count start expanded.
const EXPAND_ALL_MAX_FILES: usize = 20;
const LABEL_WIDTH: usize = 44;
const DETAIL_HEIGHT: u16 = 6;
const MIN_HEIGHT_FOR_DETAIL: u16 = 14;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Grouping {
    #[default]
    File,
    Tag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    File(usize),
    Entry(usize, Member),
    Group(usize),
    /// Group index and index into its members.
    GroupMember(usize, usize),
}

/// Where `Enter` on a change jumps to: the element (`path`), or the file node for meta and tail changes.
#[derive(Debug, Clone, PartialEq)]
pub struct JumpTarget {
    pub file: String,
    pub path: Option<ElementPath>,
    pub removed: bool,
    pub label: String,
}

#[derive(Debug, PartialEq)]
pub enum ViewAction {
    None,
    Close,
    Jump(JumpTarget),
}

/// Read-only list of all unsaved changes (saved state versus current data), by file or by tag. Diffs are computed
/// lazily per file: for visible and expanded rows, by `advance` in the UI loop, and all at once for the tag grouping
/// and the filter.
#[derive(Debug)]
pub struct ModificationsView {
    files: Vec<String>,
    diffs: Vec<Option<FileDiff>>,
    computed: usize,
    next_pending: usize,
    totals: Counts,
    grouping: Grouping,
    expanded_files: HashSet<usize>,
    groups: Option<Vec<TagGroup>>,
    expanded_groups: HashSet<usize>,
    rows: Vec<Row>,
    selected: usize,
    offset: usize,
    page_size: usize,
    filter: String,
    filter_editing: bool,
}

impl ModificationsView {
    pub fn new(files: Vec<String>, diff: DiffFn) -> Self {
        let expanded_files = if files.len() <= EXPAND_ALL_MAX_FILES {
            (0..files.len()).collect()
        } else {
            HashSet::new()
        };
        let mut view = ModificationsView {
            diffs: vec![None; files.len()],
            files,
            computed: 0,
            next_pending: 0,
            totals: Counts::default(),
            grouping: Grouping::File,
            expanded_files,
            groups: None,
            expanded_groups: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
            offset: 0,
            page_size: 1,
            filter: String::new(),
            filter_editing: false,
        };
        view.rebuild_rows(diff);
        view
    }

    pub fn has_pending(&self) -> bool {
        self.computed < self.files.len()
    }

    pub fn is_editing_filter(&self) -> bool {
        self.filter_editing
    }

    #[cfg(test)]
    pub fn computed(&self) -> usize {
        self.computed
    }

    /// Computes missing diffs until `budget` is used up; returns whether some are still missing.
    pub fn advance(&mut self, diff: DiffFn, budget: Duration) -> bool {
        let start = Instant::now();
        while self.next_pending < self.files.len() && start.elapsed() < budget {
            self.ensure_diff(self.next_pending, diff);
            self.next_pending += 1;
        }
        self.has_pending()
    }

    fn ensure_diff(&mut self, index: usize, diff: DiffFn) {
        if self.diffs[index].is_none() {
            let file_diff = diff(&self.files[index]);
            self.totals.merge(file_diff.counts());
            self.diffs[index] = Some(file_diff);
            self.computed += 1;
        }
    }

    fn compute_all(&mut self, diff: DiffFn) {
        for index in 0..self.files.len() {
            self.ensure_diff(index, diff);
        }
        self.next_pending = self.files.len();
    }

    fn diff_of(&self, index: usize) -> Option<&FileDiff> {
        self.diffs.get(index)?.as_ref()
    }

    fn groups(&self) -> &[TagGroup] {
        self.groups.as_deref().unwrap_or_default()
    }

    fn rebuild_rows(&mut self, diff: DiffFn) {
        let keep = self.rows.get(self.selected).copied();
        let query = self.filter.to_lowercase();
        if !query.is_empty() || self.grouping == Grouping::Tag {
            self.compute_all(diff);
        }
        if self.grouping == Grouping::Tag && self.groups.is_none() {
            self.groups = Some(diff::group_by_tag(&self.diffs));
        }
        let mut rows = Vec::new();
        match self.grouping {
            Grouping::File => {
                for index in 0..self.files.len() {
                    let expanded = self.expanded_files.contains(&index);
                    if query.is_empty() {
                        rows.push(Row::File(index));
                        if expanded {
                            self.ensure_diff(index, diff);
                            let file_diff = self.diff_of(index).expect("computed above");
                            rows.extend(diff::members(file_diff).map(|member| Row::Entry(index, member)));
                        }
                        continue;
                    }
                    let file_matches = self.files[index].to_lowercase().contains(&query);
                    let file_diff = self.diff_of(index).expect("all computed for the filter");
                    let entries: Vec<Row> = diff::members(file_diff)
                        .filter(|&member| file_matches || entry_text(file_diff, member).to_lowercase().contains(&query))
                        .map(|member| Row::Entry(index, member))
                        .collect();
                    if !file_matches && entries.is_empty() {
                        continue;
                    }
                    rows.push(Row::File(index));
                    if expanded || !file_matches {
                        rows.extend(entries);
                    }
                }
            }
            Grouping::Tag => {
                for (group_index, group) in self.groups().iter().enumerate() {
                    let expanded = self.expanded_groups.contains(&group_index);
                    let group_matches = query.is_empty() || group_text(group).to_lowercase().contains(&query);
                    let members: Vec<Row> = (0..group.members.len())
                        .filter(|&member_index| group_matches || self.member_text(group, member_index).to_lowercase().contains(&query))
                        .map(|member_index| Row::GroupMember(group_index, member_index))
                        .collect();
                    if !group_matches && members.is_empty() {
                        continue;
                    }
                    rows.push(Row::Group(group_index));
                    if expanded || !group_matches {
                        rows.extend(members);
                    }
                }
            }
        }
        self.rows = rows;
        self.selected = keep
            .and_then(|row| self.rows.iter().position(|&r| r == row))
            .unwrap_or(self.selected.min(self.rows.len().saturating_sub(1)));
    }

    fn member_text(&self, group: &TagGroup, member_index: usize) -> String {
        let (file_index, member) = group.members[member_index];
        let values = self
            .diff_of(file_index)
            .map(|file_diff| entry_values_text(file_diff, member))
            .unwrap_or_default();
        format!("{} {values}", self.files[file_index])
    }

    pub fn handle_paste(&mut self, text: &str, diff: DiffFn) {
        if self.filter_editing {
            self.filter.push_str(text.lines().next().unwrap_or_default());
            self.rebuild_rows(diff);
        }
    }

    pub fn handle_key_event(&mut self, key: KeyEvent, diff: DiffFn) -> ViewAction {
        if self.filter_editing {
            return self.handle_filter_key(key, diff);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half_page = (self.page_size / 2).max(1) as isize;
        let page = self.page_size.max(1) as isize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('D') | KeyCode::Char('q') => return ViewAction::Close,
            KeyCode::Char('n') if ctrl => self.move_by(1),
            KeyCode::Char('p') if ctrl => self.move_by(-1),
            KeyCode::Char('d') if ctrl => self.move_by(half_page),
            KeyCode::Char('u') if ctrl => self.move_by(-half_page),
            KeyCode::Char('f') if ctrl => self.move_by(page),
            KeyCode::Char('b') if ctrl => self.move_by(-page),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown => self.move_by(page),
            KeyCode::PageUp => self.move_by(-page),
            KeyCode::Home | KeyCode::Char('g') => self.selected = 0,
            KeyCode::End | KeyCode::Char('G') => self.selected = self.rows.len().saturating_sub(1),
            KeyCode::Char('t') => self.toggle_grouping(diff),
            KeyCode::Char('/') => self.filter_editing = true,
            KeyCode::Enter => return self.activate(diff),
            KeyCode::Char(' ') => self.toggle_selected(diff, None),
            KeyCode::Right | KeyCode::Char('l') => self.toggle_selected(diff, Some(true)),
            KeyCode::Left | KeyCode::Char('h') => self.collapse_or_parent(diff),
            _ => {}
        }
        ViewAction::None
    }

    fn handle_filter_key(&mut self, key: KeyEvent, diff: DiffFn) -> ViewAction {
        match key.code {
            KeyCode::Esc => {
                self.filter.clear();
                self.filter_editing = false;
            }
            KeyCode::Enter => self.filter_editing = false,
            KeyCode::Backspace => {
                if self.filter.pop().is_none() {
                    self.filter_editing = false;
                }
            }
            KeyCode::Down => self.move_by(1),
            KeyCode::Up => self.move_by(-1),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => self.filter.push(c),
            _ => return ViewAction::None,
        }
        self.rebuild_rows(diff);
        ViewAction::None
    }

    fn move_by(&mut self, delta: isize) {
        let last = self.rows.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    fn toggle_grouping(&mut self, diff: DiffFn) {
        self.grouping = match self.grouping {
            Grouping::File => Grouping::Tag,
            Grouping::Tag => Grouping::File,
        };
        self.selected = 0;
        self.offset = 0;
        self.rows.clear();
        self.rebuild_rows(diff);
    }

    /// Toggles (`None`) or sets the expansion of the selected file or tag row.
    fn toggle_selected(&mut self, diff: DiffFn, expand: Option<bool>) {
        let (set, index) = match self.rows.get(self.selected) {
            Some(&Row::File(index)) => (&mut self.expanded_files, index),
            Some(&Row::Group(index)) => (&mut self.expanded_groups, index),
            _ => return,
        };
        let expand = expand.unwrap_or(!set.contains(&index));
        if expand {
            set.insert(index);
        } else {
            set.remove(&index);
        }
        self.rebuild_rows(diff);
    }

    fn collapse_or_parent(&mut self, diff: DiffFn) {
        let parent = match self.rows.get(self.selected) {
            Some(Row::File(_) | Row::Group(_)) => return self.toggle_selected(diff, Some(false)),
            Some(&Row::Entry(index, _)) => Row::File(index),
            Some(&Row::GroupMember(index, _)) => Row::Group(index),
            None => return,
        };
        if let Some(position) = self.rows.iter().position(|&row| row == parent) {
            self.selected = position;
        }
    }

    fn activate(&mut self, diff: DiffFn) -> ViewAction {
        let (file_index, member) = match self.rows.get(self.selected) {
            Some(Row::File(_) | Row::Group(_)) => {
                self.toggle_selected(diff, None);
                return ViewAction::None;
            }
            Some(&Row::Entry(file_index, member)) => (file_index, member),
            Some(&Row::GroupMember(group, member_index)) => self.groups()[group].members[member_index],
            None => return ViewAction::None,
        };
        let Some(file_diff) = self.diff_of(file_index) else {
            return ViewAction::None;
        };
        let (path, removed) = match member {
            Member::Element(index) => (
                Some(file_diff.elements[index].path.clone()),
                file_diff.elements[index].kind == DiffKind::Removed,
            ),
            Member::Meta(_) | Member::Tail => (None, false),
        };
        ViewAction::Jump(JumpTarget {
            file: self.files[file_index].clone(),
            path,
            removed,
            label: diff::member_label(file_diff, member),
        })
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer, diff: DiffFn) {
        let width = ((area.width as f32 * 0.9) as u16).max(area.width.min(60));
        let height = ((area.height as f32 * 0.8) as u16).max(area.height.min(20));
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        Clear.render(popup_area, buf);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(self.title())
            .title_bottom(Line::from(theme::key_hints(&self.hints())).right_aligned());
        let inner = block.inner(popup_area);
        block.render(popup_area, buf);

        let show_filter = self.filter_editing || !self.filter.is_empty();
        let detail_height = if inner.height >= MIN_HEIGHT_FOR_DETAIL { DETAIL_HEIGHT } else { 0 };
        let [filter_area, list_area, detail_area] = Layout::vertical([
            Constraint::Length(u16::from(show_filter)),
            Constraint::Fill(1),
            Constraint::Length(detail_height),
        ])
        .areas(inner);
        if show_filter {
            let cursor = if self.filter_editing { "▏" } else { "" };
            Line::from(vec![
                Span::styled("/", theme::accent()),
                Span::styled(format!("{}{cursor}", self.filter), Style::default().fg(theme::FG)),
            ])
            .render(filter_area, buf);
        }

        self.page_size = usize::from(list_area.height).max(1);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + self.page_size {
            self.offset = self.selected + 1 - self.page_size;
        }
        self.offset = self.offset.min(self.rows.len().saturating_sub(1));
        let visible: Vec<(usize, Row)> = self
            .rows
            .iter()
            .copied()
            .enumerate()
            .skip(self.offset)
            .take(self.page_size)
            .collect();
        for &(_, row) in &visible {
            if let Row::File(index) = row {
                self.ensure_diff(index, diff);
            }
        }
        if self.rows.is_empty() {
            Line::from(Span::styled("No rows match the filter", theme::muted())).render(list_area, buf);
        }
        for ((position, row), y) in visible.into_iter().zip(list_area.top()..list_area.bottom()) {
            let row_area = Rect { y, height: 1, ..list_area };
            let mut line = self.row_line(position, row);
            if position == self.selected {
                line = line.patch_style(theme::selection());
                buf.set_style(row_area, theme::selection());
            }
            line.render(row_area, buf);
        }

        if detail_height > 0 {
            self.render_detail(detail_area, buf);
        }
    }

    fn title(&self) -> Line<'static> {
        let mut text = format!("{} ", files_text(self.files.len()));
        if self.has_pending() {
            text += &format!("· diffing {}/{}… ", self.computed, self.files.len());
        } else {
            text += &format!("· {} ", self.totals.text());
        }
        let grouping = match self.grouping {
            Grouping::File => "by file",
            Grouping::Tag => "by tag",
        };
        Line::from(vec![
            theme::chip("Modifications"),
            Span::styled(text, Style::default().fg(theme::FG)),
            Span::styled(format!("· {grouping} "), theme::muted()),
        ])
    }

    fn hints(&self) -> Vec<(&'static str, &'static str)> {
        if self.filter_editing {
            vec![("enter", "keep filter"), ("esc", "clear filter")]
        } else {
            vec![("enter", "jump/expand"), ("t", "by file/tag"), ("/", "filter"), ("esc", "close")]
        }
    }

    fn row_line(&self, position: usize, row: Row) -> Line<'static> {
        let fg = Style::default().fg(theme::FG);
        let arrow = match (row, self.rows.get(position + 1)) {
            (Row::File(index), Some(&Row::Entry(child, _))) | (Row::Group(index), Some(&Row::GroupMember(child, _))) if child == index => {
                "▾ "
            }
            _ => "▸ ",
        };
        match row {
            Row::File(index) => {
                let summary = match self.diff_of(index) {
                    None => "…".to_string(),
                    Some(file_diff) if file_diff.no_saved_state => "(no saved state)".to_string(),
                    Some(file_diff) => file_summary(file_diff),
                };
                Line::from(vec![
                    Span::styled(arrow, theme::muted()),
                    Span::styled(self.files[index].clone(), theme::accent().add_modifier(Modifier::BOLD)),
                    Span::styled(format!("  {summary}"), theme::muted()),
                ])
            }
            Row::Entry(index, member) => {
                let Some(file_diff) = self.diff_of(index) else {
                    return Line::default();
                };
                let mut spans = vec![Span::raw("  ")];
                spans.extend(entry_spans(file_diff, member));
                Line::from(spans)
            }
            Row::Group(index) => {
                let group = &self.groups()[index];
                let kind = group.kinds.single_kind().unwrap_or(DiffKind::Changed);
                let mut summary = format!(" · {}", files_text(group.members.len()));
                if group.key == diff::GroupKey::Tail {
                    summary += &format!(" · {}", diff::TAIL_TEXT);
                } else if let Some(pair) = group.pairs.first() {
                    summary += &format!(" · {}", single_line(&diff::change_text(pair.old.as_deref(), pair.new.as_deref())));
                    if group.distinct_pairs > 1 {
                        summary += &format!(" (+{} more)", group.distinct_pairs - 1);
                    }
                }
                Line::from(vec![
                    Span::styled(arrow, theme::muted()),
                    Span::styled(format!("{} ", kind.marker()), kind_style(kind)),
                    Span::styled(group.label.clone(), fg),
                    Span::styled(summary, theme::muted()),
                ])
            }
            Row::GroupMember(group_index, member_index) => {
                let (file_index, member) = self.groups()[group_index].members[member_index];
                let Some(file_diff) = self.diff_of(file_index) else {
                    return Line::default();
                };
                let kind = diff::member_kind(file_diff, member);
                let value = if member == Member::Tail {
                    diff::TAIL_TEXT.to_string()
                } else {
                    entry_values_text(file_diff, member)
                };
                Line::from(vec![
                    Span::raw("    "),
                    Span::styled(format!("{} ", kind.marker()), kind_style(kind)),
                    Span::styled(format!("{:LABEL_WIDTH$}", self.files[file_index]), theme::accent()),
                    Span::styled(format!("  {}", single_line(&value)), value_style(kind)),
                ])
            }
        }
    }

    fn render_detail(&self, area: Rect, buf: &mut Buffer) {
        let [separator, header, values] = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        Line::from(Span::styled("─".repeat(usize::from(area.width)), theme::border())).render(separator, buf);
        let Some(&row) = self.rows.get(self.selected) else { return };
        let (file_index, member) = match row {
            Row::File(index) => {
                let text = match self.diff_of(index) {
                    None => "…".to_string(),
                    Some(file_diff) if file_diff.no_saved_state => "no saved state to compare with".to_string(),
                    Some(file_diff) => file_diff.counts().text(),
                };
                Line::from(Span::styled(self.files[index].clone(), theme::accent())).render(header, buf);
                Line::from(Span::styled(text, theme::muted())).render(values, buf);
                return;
            }
            Row::Group(index) => {
                let group = &self.groups()[index];
                Line::from(Span::styled(group.label.clone(), theme::accent())).render(header, buf);
                let mut lines: Vec<Line> = group
                    .pairs
                    .iter()
                    .map(|pair| {
                        let text = single_line(&diff::change_text(pair.old.as_deref(), pair.new.as_deref()));
                        Line::from(Span::styled(
                            format!("{} · {text}", files_text(pair.count)),
                            Style::default().fg(theme::FG),
                        ))
                    })
                    .collect();
                if group.key == diff::GroupKey::Tail {
                    lines.push(Line::from(Span::styled(diff::TAIL_TEXT, theme::muted())));
                }
                let shown = usize::from(values.height).min(lines.len());
                if group.distinct_pairs > shown && shown > 0 {
                    lines.truncate(shown - 1);
                    let more = group.distinct_pairs - lines.len();
                    lines.push(Line::from(Span::styled(format!("+{more} more distinct values"), theme::muted())));
                }
                Paragraph::new(lines).render(values, buf);
                return;
            }
            Row::Entry(file_index, member) => (file_index, member),
            Row::GroupMember(group, member_index) => self.groups()[group].members[member_index],
        };
        let Some(file_diff) = self.diff_of(file_index) else { return };
        Line::from(vec![
            Span::styled(self.files[file_index].clone(), theme::accent()),
            Span::styled(
                format!(" › {}", diff::member_label(file_diff, member)),
                Style::default().fg(theme::FG),
            ),
        ])
        .render(header, buf);
        if member == Member::Tail {
            Line::from(Span::styled(diff::TAIL_TEXT, theme::muted())).render(values, buf);
            return;
        }
        let (old, new) = diff::member_values(file_diff, member);
        let width = usize::from(values.width).max(1);
        let old_rows = old.map_or_else(Vec::new, |old| wrap_chars(&format!("- {old}"), width));
        let new_rows = new.map_or_else(Vec::new, |new| wrap_chars(&format!("+ {new}"), width));
        let (old_count, new_count) = split_rows(usize::from(values.height), old_rows.len(), new_rows.len());
        let lines: Vec<Line> = shortened(old_rows, old_count)
            .into_iter()
            .map(|row| Line::from(Span::styled(row, Style::default().fg(theme::RED))))
            .chain(
                shortened(new_rows, new_count)
                    .into_iter()
                    .map(|row| Line::from(Span::styled(row, Style::default().fg(theme::VALUE)))),
            )
            .collect();
        Paragraph::new(lines).render(values, buf);
    }
}

/// Rows of at most `width` characters, broken anywhere (values such as UIDs have no spaces); line breaks are shown as
/// markers.
fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = single_line(text).chars().collect();
    chars.chunks(width).map(|chunk| chunk.iter().collect()).collect()
}

/// Rows for the old and new value within `available` rows: each gets what it needs if both fit, else at least half.
fn split_rows(available: usize, old: usize, new: usize) -> (usize, usize) {
    if old + new <= available {
        return (old, new);
    }
    let half = available / 2;
    let old_count = old.min(half.max(available.saturating_sub(new)));
    (old_count, new.min(available - old_count))
}

/// The first `count` rows; the last one ends with `…` if rows were dropped.
fn shortened(mut rows: Vec<String>, count: usize) -> Vec<String> {
    if rows.len() > count {
        rows.truncate(count);
        if let Some(last) = rows.last_mut() {
            last.pop();
            last.push('…');
        }
    }
    rows
}

fn files_text(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn file_summary(file_diff: &FileDiff) -> String {
    let mut summary = file_diff.counts().text();
    if file_diff.tail_filtered {
        summary += " · tail anonymized";
    }
    summary
}

fn single_line(text: &str) -> String {
    dicom::to_single_line(text)
}

fn kind_style(kind: DiffKind) -> Style {
    match kind {
        DiffKind::Changed => theme::modified(),
        DiffKind::Added => Style::default().fg(theme::VALUE),
        DiffKind::Removed => Style::default().fg(theme::RED),
    }
}

fn value_style(kind: DiffKind) -> Style {
    match kind {
        DiffKind::Removed => Style::default().fg(theme::RED),
        _ => Style::default().fg(theme::VALUE),
    }
}

fn entry_values_text(file_diff: &FileDiff, member: Member) -> String {
    let (old, new) = diff::member_values(file_diff, member);
    diff::change_text(old, new)
}

/// Label and values of an entry, for the filter.
fn entry_text(file_diff: &FileDiff, member: Member) -> String {
    let values = if member == Member::Tail {
        diff::TAIL_TEXT.to_string()
    } else {
        entry_values_text(file_diff, member)
    };
    format!("{} {values}", diff::member_label(file_diff, member))
}

fn group_text(group: &TagGroup) -> String {
    let mut text = group.label.clone();
    for pair in &group.pairs {
        text += " ";
        text += &diff::change_text(pair.old.as_deref(), pair.new.as_deref());
    }
    text
}

fn entry_spans(file_diff: &FileDiff, member: Member) -> Vec<Span<'static>> {
    if member == Member::Tail {
        return vec![
            Span::styled("· ", theme::muted()),
            Span::styled(format!("{:LABEL_WIDTH$}", diff::TAIL_LABEL), Style::default().fg(theme::FG)),
            Span::styled(format!("  {}", diff::TAIL_TEXT), theme::muted()),
        ];
    }
    let kind = diff::member_kind(file_diff, member);
    vec![
        Span::styled(format!("{} ", kind.marker()), kind_style(kind)),
        Span::styled(
            format!("{:LABEL_WIDTH$}", diff::member_label(file_diff, member)),
            Style::default().fg(theme::FG),
        ),
        Span::styled(
            format!("  {}", single_line(&entry_values_text(file_diff, member))),
            value_style(kind),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dicom::SeqStep;
    use dicom_core::Tag;
    use dicom_dictionary_std::tags;
    use std::cell::Cell;
    use std::sync::Arc;

    fn element(file: &str, tag: Tag, kind: DiffKind, old: Option<&str>, new: Option<&str>) -> diff::ElementDiff {
        diff::ElementDiff {
            path: ElementPath {
                filename: Arc::from(file),
                parents: Vec::new(),
                tag,
            },
            kind,
            old: old.map(str::to_string),
            new: new.map(str::to_string),
        }
    }

    /// Each file: PatientName changed to "ANON"; "b" also gets SeriesDescription added and PatientComments removed.
    fn sample_diff(file: &str) -> FileDiff {
        let mut elements = vec![element(
            file,
            tags::PATIENT_NAME,
            DiffKind::Changed,
            Some("\"DOE\""),
            Some("\"ANON\""),
        )];
        if file == "b" {
            elements.insert(0, element(file, tags::SERIES_DESCRIPTION, DiffKind::Added, None, Some("\"Axial\"")));
            elements.push(element(file, tags::PATIENT_COMMENTS, DiffKind::Removed, Some("\"X\""), None));
        }
        FileDiff {
            elements,
            ..Default::default()
        }
    }

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn press(view: &mut ModificationsView, code: KeyCode) -> ViewAction {
        view.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), &sample_diff)
    }

    fn render(view: &mut ModificationsView, width: u16, height: u16) -> (Buffer, Vec<String>) {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf, &sample_diff);
        let lines = (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect();
        (buf, lines)
    }

    fn row_texts(view: &mut ModificationsView) -> Vec<String> {
        let (_, lines) = render(view, 140, 60);
        lines
            .into_iter()
            .map(|line| line.trim_matches(|c: char| c == '│' || c.is_whitespace()).to_string())
            .filter(|line| !line.is_empty())
            .collect()
    }

    #[test]
    fn rows_by_file_list_files_and_their_changes() {
        let mut view = ModificationsView::new(files(&["a", "b"]), &sample_diff);
        assert_eq!(
            view.rows,
            [
                Row::File(0),
                Row::Entry(0, Member::Element(0)),
                Row::File(1),
                Row::Entry(1, Member::Element(0)),
                Row::Entry(1, Member::Element(1)),
                Row::Entry(1, Member::Element(2)),
            ]
        );
        let texts = row_texts(&mut view);
        assert!(
            texts[0].contains("Modifications 2 files · 2 changed · 1 added · 1 removed · by file"),
            "{texts:#?}"
        );
        let joined = texts.join("\n");
        assert!(joined.contains("▾ a  1 changed"), "{joined}");
        assert!(joined.contains("~ (0010,0010) PatientName"), "{joined}");
        assert!(joined.contains("\"DOE\" → \"ANON\""), "{joined}");
        assert!(joined.contains("+ (0008,103E) SeriesDescription"), "{joined}");
        assert!(joined.contains("- (0010,4000) PatientComments"), "{joined}");
    }

    #[test]
    fn markers_are_colored_by_kind() {
        let mut view = ModificationsView::new(files(&["b"]), &sample_diff);
        let (buf, lines) = render(&mut view, 140, 40);
        let color_of = |marker: &str| {
            let y = lines.iter().position(|line| line.contains(&format!("{marker} (00"))).unwrap();
            let x = lines[y].chars().position(|c| c.to_string() == marker).unwrap();
            buf[(x as u16, y as u16)].fg
        };
        assert_eq!(color_of("~"), theme::YELLOW);
        assert_eq!(color_of("+"), theme::VALUE);
        assert_eq!(color_of("-"), theme::RED);
    }

    #[test]
    fn rows_by_tag_group_the_files() {
        let mut view = ModificationsView::new(files(&["a", "b", "c"]), &sample_diff);
        press(&mut view, KeyCode::Char('t'));
        assert_eq!(view.rows, [Row::Group(0), Row::Group(1), Row::Group(2)]);
        let joined = row_texts(&mut view).join("\n");
        assert!(
            joined.contains("~ (0010,0010) PatientName · 3 files · \"DOE\" → \"ANON\""),
            "{joined}"
        );
        assert!(joined.contains("+ (0008,103E) SeriesDescription · 1 file · \"Axial\""), "{joined}");

        press(&mut view, KeyCode::Char('j'));
        press(&mut view, KeyCode::Enter);
        assert_eq!(
            view.rows,
            [
                Row::Group(0),
                Row::Group(1),
                Row::GroupMember(1, 0),
                Row::GroupMember(1, 1),
                Row::GroupMember(1, 2),
                Row::Group(2)
            ]
        );
        press(&mut view, KeyCode::Char('j'));
        press(&mut view, KeyCode::Char('j'));
        let ViewAction::Jump(target) = press(&mut view, KeyCode::Enter) else {
            panic!()
        };
        assert_eq!(target.file, "b");
        assert_eq!(target.path.unwrap().tag, tags::PATIENT_NAME);

        press(&mut view, KeyCode::Char('t'));
        assert_eq!(view.rows[0], Row::File(0));
    }

    #[test]
    fn opening_many_files_diffs_only_the_visible_ones() {
        let names: Vec<String> = (0..1000).map(|i| format!("f{i:04}")).collect();
        let calls = Cell::new(0);
        let counting = |file: &str| {
            calls.set(calls.get() + 1);
            sample_diff(file)
        };
        let mut view = ModificationsView::new(names, &counting);
        assert_eq!(calls.get(), 0);
        assert!(view.rows.iter().all(|row| matches!(row, Row::File(_))));

        let area = Rect::new(0, 0, 120, 40);
        view.render(area, &mut Buffer::empty(area), &counting);
        assert!(calls.get() > 0 && calls.get() <= 40, "{}", calls.get());
        assert_eq!(view.computed(), calls.get());

        while view.advance(&counting, Duration::from_millis(5)) {}
        assert_eq!(calls.get(), 1000);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf, &counting);
        let title: String = (0..120).map(|x| buf[(x, 4)].symbol()).collect();
        assert!(title.contains("1000 files · 1000 changed"), "{title}");
    }

    #[test]
    fn filter_shows_matching_changes_and_their_files() {
        let names: Vec<String> = (0..30).map(|i| if i == 7 { "b".to_string() } else { format!("f{i}") }).collect();
        let mut view = ModificationsView::new(names, &sample_diff);
        press(&mut view, KeyCode::Char('/'));
        for c in "axial".chars() {
            press(&mut view, KeyCode::Char(c));
        }
        assert_eq!(view.rows, [Row::File(7), Row::Entry(7, Member::Element(0))]);
        press(&mut view, KeyCode::Enter);
        assert!(!view.is_editing_filter());
        assert!(row_texts(&mut view).iter().any(|row| row == "/axial"));

        press(&mut view, KeyCode::Char('/'));
        press(&mut view, KeyCode::Esc);
        assert_eq!(view.rows.len(), 30);
    }

    #[test]
    fn detail_area_shows_the_full_values() {
        let long_old = format!("\"{}\"", "A".repeat(150));
        let diff = |file: &str| FileDiff {
            elements: vec![element(
                file,
                tags::STUDY_DESCRIPTION,
                DiffKind::Changed,
                Some(&long_old),
                Some("\"short\""),
            )],
            ..Default::default()
        };
        let mut view = ModificationsView::new(files(&["a"]), &diff);
        press(&mut view, KeyCode::Char('j'));
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        view.render(area, &mut buf, &diff);
        let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
        let detail = &text[text.find("│ ──").unwrap()..];
        assert_eq!(detail.matches('A').count(), 150, "{text}");
        assert!(text.contains("+ \"short\""));
        assert!(text.contains("a › (0008,1030) StudyDescription"));
    }

    #[test]
    fn enter_on_a_nested_change_jumps_to_its_path_and_esc_closes() {
        let diff = |file: &str| FileDiff {
            elements: vec![diff::ElementDiff {
                path: ElementPath {
                    filename: Arc::from(file),
                    parents: vec![SeqStep {
                        tag: tags::REQUEST_ATTRIBUTES_SEQUENCE,
                        item: 1,
                    }],
                    tag: tags::ACCESSION_NUMBER,
                },
                kind: DiffKind::Removed,
                old: Some("\"A1\"".to_string()),
                new: None,
            }],
            tail_filtered: true,
            ..Default::default()
        };
        let mut view = ModificationsView::new(files(&["a"]), &diff);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(view.handle_key_event(key(KeyCode::Enter), &diff), ViewAction::None);
        assert_eq!(view.rows, [Row::File(0)]);
        view.handle_key_event(key(KeyCode::Char('l')), &diff);
        assert_eq!(view.rows.len(), 3);
        view.handle_key_event(key(KeyCode::Char('j')), &diff);
        let ViewAction::Jump(target) = view.handle_key_event(key(KeyCode::Enter), &diff) else {
            panic!()
        };
        assert!(target.removed);
        assert_eq!(target.path.unwrap().parents[0].item, 1);
        view.handle_key_event(key(KeyCode::Char('j')), &diff);
        let ViewAction::Jump(target) = view.handle_key_event(key(KeyCode::Enter), &diff) else {
            panic!()
        };
        assert_eq!((target.path, target.label.as_str()), (None, diff::TAIL_LABEL));
        view.handle_key_event(key(KeyCode::Char('h')), &diff);
        assert_eq!(view.selected, 0);
        assert_eq!(view.handle_key_event(key(KeyCode::Esc), &diff), ViewAction::Close);
    }
}
