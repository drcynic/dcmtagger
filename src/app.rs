use std::collections::BTreeSet;
use std::fmt::Debug;

use std::{io, path::Path};

use clap::Parser;
use dicom_core::VR;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    DefaultTerminal, Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Padding, Paragraph, StatefulWidget, Widget},
};
use tui_textarea::{Input, TextArea};

use crate::app_cmd::{AppCmd, TagEditCmd};
use crate::dicom::DicomData;
use crate::help::HelpOverlay;

use crate::kitty_image::KittyImage;
use crate::tag_edit::{self, TagEdit};
use crate::theme;
use crate::tree_widget;

#[derive(Clone, Debug, Parser)]
#[clap(name = "DICOM Tagger", version = format!("v{}", env!("CARGO_PKG_VERSION")))]
#[clap(about = "Copyright (c) 2026 Daniel Szymanski")]
pub struct AppParameter {
    #[clap(value_parser)]
    pub input_path: String,

    #[clap(default_value_t = false, long, short, help = "Enable debug mode")]
    pub debug: bool,

    #[clap(default_value_t = false, long, short, help = "Skip reading pixel data during parsing")]
    pub skip_pixel_data: bool,
}

#[derive(Debug, Default)]
enum Mode {
    #[default]
    Browse,
    Help(HelpOverlay),
    Search,
    Edit(Box<TagEdit>),
}

#[derive(Debug, Default, PartialEq)]
enum SortOrder {
    #[default]
    Filename,
    Tag,
    TagWithDiffs,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum SearchDirection {
    Forward,
    Backward,
}

#[derive(Debug, Default)]
pub struct App<'a> {
    input_path: String,
    pub dicom_data: DicomData,
    pub tree_widget: tree_widget::TreeWidget,
    text_area: TextArea<'a>,
    mode: Mode,
    sort_order: SortOrder,
    page_size: usize,
    input_text: Option<String>,
    search_start_node_id: tree_widget::Id,
    pub handler_text: String,
    exit: bool,
    show_debug_info: bool,
    show_image: bool,
    shown_image_id: Option<tree_widget::Id>,
    image: KittyImage,
    pub modified_files: BTreeSet<String>,
    undo_stack: Vec<Box<dyn AppCmd + Send + Sync>>,
    redo_stack: Vec<Box<dyn AppCmd + Send + Sync>>,
}

impl<'a> App<'a> {
    pub fn new(param: AppParameter) -> anyhow::Result<Self> {
        let dicom_data = DicomData::new(Path::new(&param.input_path), param.skip_pixel_data)?;
        let mut text_area = TextArea::new(Vec::new());
        text_area.set_cursor_style(Style::default());

        let image = KittyImage::new_dummy(100, 100);
        image.upload(&mut std::io::stdout())?;

        let mut tree_widget = dicom_data.tree_sorted_by_filename();
        tree_widget.open(tree_widget.root_id);
        let handler_text = dicom_data.skipped_files_message().unwrap_or_default();

        Ok(App {
            input_path: param.input_path,
            dicom_data,
            tree_widget,
            text_area,
            show_debug_info: param.debug,
            image,
            handler_text,
            ..Default::default()
        })
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.exit {
            terminal.draw(|frame| self.draw(frame))?;
            self.handle_events()?;
        }
        self.image.delete(&mut std::io::stdout())?;

        Ok(())
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let [list_area, _] = self.layouted_areas(frame.area());
        self.page_size = list_area.height.saturating_sub(2) as usize;

        frame.render_widget(self, frame.area());
    }

    fn layouted_areas(&self, area: Rect) -> [Rect; 2] {
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area)
    }

    fn sort_label(&self) -> &'static str {
        match self.sort_order {
            SortOrder::Filename => "by file",
            SortOrder::Tag => "by tag",
            SortOrder::TagWithDiffs => "by tag · diffs only",
        }
    }

    fn app_title(&self) -> Line<'static> {
        let mut spans = vec![];
        if !self.modified_files.is_empty() {
            spans.push(Span::styled(
                format!(" ● {} modified ", self.modified_files.len()),
                Style::default().fg(theme::ORANGE),
            ));
            spans.push(Span::styled("─", theme::accent()));
        }
        spans.push(Span::styled(" dcmtagger", theme::accent().add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(concat!(" ", env!("CARGO_PKG_VERSION"), " "), theme::muted()));
        Line::from(spans).right_aligned()
    }

    fn render_footer(&mut self, area: Rect, buf: &mut Buffer) {
        let hints: &[(&str, &str)] = match self.mode {
            Mode::Browse => &[
                ("j/k", "move"),
                ("h/l", "fold"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("i", "edit"),
                ("1/2/3", "sort"),
                ("u/r", "undo/redo"),
                ("w", "save"),
                ("I", "image"),
                ("?", "help"),
            ],
            Mode::Search => &[("enter", "confirm"), ("esc", "cancel")],
            Mode::Edit(_) => &[("enter", "confirm"), ("esc", "cancel")],
            Mode::Help(_) => &[("j/k", "scroll"), ("?/esc", "close")],
        };
        let hints = Line::from(theme::key_hints(hints));

        if matches!(self.mode, Mode::Search) {
            let [input_area, hints_area] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(hints.width() as u16)]).areas(area);
            self.text_area.set_block(Block::default().padding(Padding::left(1)));
            self.text_area.set_style(Style::default().fg(theme::FG));
            self.text_area.render(input_area, buf);
            hints.render(hints_area, buf);
            return;
        }

        Line::from([vec![Span::raw(" ")], hints.spans].concat()).render(area, buf);
        if self.show_debug_info {
            Line::from(Span::styled(format!("{} ", self.handler_text), Style::default().fg(theme::YELLOW)))
                .right_aligned()
                .render(area, buf);
        }
    }

    fn handle_events(&mut self) -> io::Result<()> {
        // Add timeout to prevent blocking indefinitely
        if event::poll(std::time::Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key_event) if key_event.kind == KeyEventKind::Press => self.handle_key_event(key_event),
                _ => {}
            };
        }
        Ok(())
    }

    fn handle_key_event(&mut self, key_event: KeyEvent) {
        match self.mode {
            Mode::Browse => match key_event.code {
                KeyCode::Char('1') => self.sort_by_filename(),
                KeyCode::Char('2') => self.sort_by_tag(0),
                KeyCode::Char('3') => self.sort_by_tag(1),
                KeyCode::Char('q') | KeyCode::Esc => self.exit(false),
                KeyCode::Char('Q') => self.exit(true),
                KeyCode::Char('w') => self.save_modified_files(),
                KeyCode::Char('?') => self.show_help(),
                KeyCode::Char('/') => {
                    self.mode = Mode::Search;
                    self.search_start_node_id = self.tree_widget.selected_id;
                    self.setup_input_edit("/");
                }
                KeyCode::Char('i') => {
                    self.switch_to_edit_mode();
                }
                KeyCode::Up if key_event.modifiers.contains(KeyModifiers::SHIFT) => self.move_to_prev_sibling(),
                KeyCode::Char('K') => self.move_to_prev_sibling(),
                KeyCode::Down if key_event.modifiers.contains(KeyModifiers::SHIFT) => self.move_to_next_sibling(),
                KeyCode::Char('J') => self.move_to_next_sibling(),
                KeyCode::Up | KeyCode::Char('k') => self.move_up(),
                KeyCode::Char('p') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_up(),
                KeyCode::Down | KeyCode::Char('j') => self.move_down(),
                KeyCode::Char('n') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_down(),
                KeyCode::Char('d') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_half_page_down(),
                KeyCode::Char('u') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_half_page_up(),
                KeyCode::Char('f') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_page_down(),
                KeyCode::PageDown => self.move_page_down(),
                KeyCode::Char('b') if key_event.modifiers.contains(KeyModifiers::CONTROL) => self.move_page_up(),
                KeyCode::PageUp => self.move_page_up(),
                KeyCode::Char('g') => self.move_to_first(),
                KeyCode::Char('G') => self.move_to_last(),
                KeyCode::Char('0') | KeyCode::Char('^') => self.move_to_first_sibling(),
                KeyCode::Char('$') => self.move_to_last_sibling(),
                KeyCode::Char('c') => self.collapse_siblings(),
                KeyCode::Char('e') => self.expand_siblings(),
                KeyCode::Char('E') => self.expand_current_recursive(),
                KeyCode::Char('C') => self.collapse_current_recursive(),
                KeyCode::Enter | KeyCode::Char(' ') => self.toggle_node(),
                KeyCode::Char('H') => self.move_to_parent(),
                KeyCode::Left if key_event.modifiers.contains(KeyModifiers::SHIFT) => self.move_to_parent(),
                KeyCode::Char('L') => self.move_to_first_child(),
                KeyCode::Right if key_event.modifiers.contains(KeyModifiers::SHIFT) => self.move_to_first_child(),
                KeyCode::Right | KeyCode::Char('l') => self.move_into_tree(),
                KeyCode::Left | KeyCode::Char('h') => self.move_up_tree(),
                KeyCode::Char('N') => {
                    let start_node_id = self.tree_widget.selected_id;
                    self.try_search(SearchDirection::Backward, start_node_id);
                }
                KeyCode::Char('n') => {
                    let start_node_id = self.tree_widget.selected_id;
                    self.try_search(SearchDirection::Forward, start_node_id);
                }
                KeyCode::Char('u') => self.undo_cmd(),
                KeyCode::Char('r') => self.redo_cmd(),
                KeyCode::Char('I') => self.toggle_images(),
                _ => {}
            },
            Mode::Search => match key_event.code {
                KeyCode::Esc => {
                    self.mode = Mode::Browse;
                    self.text_area.move_cursor(tui_textarea::CursorMove::Head);
                    self.text_area.delete_line_by_end();
                    self.text_area.set_cursor_style(Style::default());
                    self.input_text = None;
                }
                KeyCode::Enter => {
                    self.mode = Mode::Browse;
                    self.text_area.set_cursor_style(Style::default());
                }
                _ => {
                    let input = Input::from(key_event);
                    if self.text_area.input(input) {
                        let current_text = &self.text_area.lines()[0];
                        self.input_text = if current_text.is_empty() {
                            self.mode = Mode::Browse;
                            self.text_area.set_cursor_style(Style::default());
                            None
                        } else {
                            Some(current_text.to_string())
                        };
                        self.try_search(SearchDirection::Forward, self.search_start_node_id);
                    }
                }
            },
            Mode::Edit(ref mut tag_edit) => match tag_edit.handle_key_event(key_event) {
                tag_edit::State::Updated(new_element) => {
                    let node_id = self.tree_widget.selected_id;
                    if let Some(node) = self.tree_widget.nodes.get_mut(node_id)
                        && let Some(source) = &node.source
                        && let Some(dataset) = self.dicom_data.dicom_obj_for_source_mut(source)
                        && let Some(old_element) = dataset.element(source.tag).ok().cloned()
                    {
                        let filename = source.filename.clone();
                        self.execute_cmd(Box::new(TagEditCmd::new(node_id, filename, old_element, new_element)));
                    }
                    self.mode = Mode::Browse;
                }
                tag_edit::State::Canceled => {
                    self.mode = Mode::Browse;
                }
                tag_edit::State::Editing => {}
            },
            Mode::Help(ref mut help_overlay) => match key_event.code {
                KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc => self.hide_help(),
                KeyCode::Up | KeyCode::Char('k') => help_overlay.scroll_up(),
                KeyCode::Down | KeyCode::Char('j') => help_overlay.scroll_down(),
                _ => {}
            },
        }
    }

    fn switch_to_edit_mode(&mut self) {
        if self.sort_order != SortOrder::Filename {
            self.handler_text = "editing currently only possible in filename sort order '1'".to_string();
            return;
        }
        if let Some(node) = self.tree_widget.nodes.get(self.tree_widget.selected_id)
            && let Some(source) = &node.source
            && let Some(dataset) = self.dicom_data.dicom_obj_for_source(source)
            && let Ok(element) = dataset.element(source.tag)
            && self.is_editable_vr(element.header().vr)
        {
            self.mode = Mode::Edit(Box::new(TagEdit::new(element)));
        } else {
            self.handler_text = "i -> no editable tag selected".to_string();
        }
    }

    fn is_editable_vr(&self, vr: VR) -> bool {
        !tag_edit::is_binary_vr(vr) && vr != VR::SQ
    }

    fn execute_cmd(&mut self, cmd: Box<dyn AppCmd + Send + Sync>) {
        cmd.execute(self);
        self.undo_stack.push(cmd);
        self.redo_stack.clear();
    }

    fn undo_cmd(&mut self) {
        if let Some(change) = self.undo_stack.pop() {
            change.undo(self);
            self.redo_stack.push(change);
        } else {
            self.handler_text = "Nothing to undo".to_string();
        }
    }

    fn redo_cmd(&mut self) {
        if let Some(change) = self.redo_stack.pop() {
            change.execute(self);
            self.undo_stack.push(change);
        } else {
            self.handler_text = "Nothing to redo".to_string();
        }
    }

    fn toggle_images(&mut self) {
        self.show_image = !self.show_image;
        self.handler_text = format!("Images toggled to: {}", self.shown_image_id.is_some());
    }

    fn exit(&mut self, force_exit_when_modified: bool) {
        if !force_exit_when_modified && !self.modified_files.is_empty() {
            self.handler_text = "Modified files exist. Save before exiting with 'w' or enforce with 'Q'".to_string();
            return;
        }
        self.exit = true;
    }

    fn save_modified_files(&mut self) {
        if self.modified_files.is_empty() {
            self.handler_text = "No modified files to save".to_string();
            return;
        }

        let total = self.modified_files.len();
        let mut failures = Vec::new();
        self.modified_files.retain(|filename| {
            let result = match self.dicom_data.dicom_obj_and_path_for_filename(filename) {
                (Some(dataset), path) => dataset.write_to_file(path).map_err(|e| e.to_string()),
                (None, _) => Err("file not loaded".to_string()),
            };
            match result {
                Ok(()) => false,
                Err(e) => {
                    failures.push(format!("{filename} ({e})"));
                    true
                }
            }
        });

        let saved = total - failures.len();
        self.handler_text = if failures.is_empty() {
            format!("Saved {saved} file(s)")
        } else {
            format!("Saved {saved} of {total} file(s), failed: {}", failures.join("; "))
        };
    }

    fn show_help(&mut self) {
        self.mode = Mode::Help(HelpOverlay::new());
    }

    fn hide_help(&mut self) {
        self.mode = Mode::Browse;
    }

    fn setup_input_edit(&mut self, start_text: &str) {
        let start_text = vec![if let Some(text) = &self.input_text {
            text.to_string()
        } else {
            start_text.to_string()
        }];
        self.text_area = TextArea::new(start_text);
        self.text_area.move_cursor(tui_textarea::CursorMove::End);
        self.text_area.set_cursor_line_style(Style::default());
    }

    fn sort_by_filename(&mut self) {
        self.sort_order = SortOrder::Filename;
        self.tree_widget = self.dicom_data.tree_sorted_by_filename();
        self.tree_widget.open(self.tree_widget.root_id);
        self.handler_text = "sorted by filename".to_string();
    }

    fn sort_by_tag(&mut self, min_diff: usize) {
        self.tree_widget = self.dicom_data.tree_sorted_by_tag(min_diff);
        self.tree_widget.open(self.tree_widget.root_id);
        let root_node = self.tree_widget.nodes.get(self.tree_widget.root_id).unwrap();
        let children = root_node.children.clone();
        for child_id in children {
            self.tree_widget.open(child_id);
        }

        if min_diff == 0 {
            self.sort_order = SortOrder::Tag;
            self.handler_text = "sorted by tag".to_string();
        } else {
            self.sort_order = SortOrder::TagWithDiffs;
            self.handler_text = "sorted by tag, displaying only different tags".to_string();
        }
    }

    fn move_down(&mut self) {
        self.handler_text = "down".to_string();
        self.tree_widget.select_next(1);
    }

    fn move_up(&mut self) {
        self.handler_text = "up".to_string();
        self.tree_widget.select_prev(1);
    }

    fn move_half_page_down(&mut self) {
        self.handler_text = "ctrl + d -> half page down".to_string();
        self.tree_widget.select_next(self.page_size / 2);
    }

    fn move_half_page_up(&mut self) {
        self.handler_text = "ctrl + u -> half page up".to_string();
        self.tree_widget.select_prev(self.page_size / 2);
    }

    fn move_page_down(&mut self) {
        self.handler_text = "ctrl + f/page-down -> one screen down".to_string();
        self.tree_widget.select_next(self.page_size);
    }

    fn move_page_up(&mut self) {
        self.handler_text = "ctrl + b/page-up -> one screen up".to_string();
        self.tree_widget.select_prev(self.page_size);
    }

    fn move_to_first(&mut self) {
        self.handler_text = "g -> move to first".to_string();
        self.tree_widget.selected_id = self.tree_widget.root_id;
    }

    fn move_to_last(&mut self) {
        self.handler_text = "G -> move to last".to_string();
        let vn = self.tree_widget.visible_nodes();
        self.tree_widget.selected_id = *vn.last().unwrap();
    }

    fn toggle_node(&mut self) {
        self.handler_text = "toggled node".to_string();
        self.tree_widget.toggle_selected();
    }

    fn expand_current_recursive(&mut self) {
        self.handler_text = "shift + E -> expand current node recursively".to_string();
        self.tree_widget.expand_recursive(self.tree_widget.selected_id);
    }

    fn collapse_current_recursive(&mut self) {
        self.handler_text = "shift + C -> collapse current node recursively".to_string();
        self.tree_widget.collapse_recursive(self.tree_widget.selected_id);
    }

    fn move_to_prev_sibling(&mut self) {
        self.handler_text = "K/shift+↑ -> move to previous sibling".to_string();
        self.tree_widget.select_prev_sibling();
    }

    fn move_to_next_sibling(&mut self) {
        self.handler_text = "J/shift+↓ -> move to next sibling".to_string();
        self.tree_widget.select_next_sibling();
    }

    fn move_up_tree(&mut self) {
        self.handler_text = "h/← -> move up tree".to_string();
        let cur_id = self.tree_widget.selected_id;
        let cur = self.tree_widget.nodes.get(cur_id).unwrap();
        if !cur.children.is_empty() && self.tree_widget.open_nodes.contains(&cur_id) {
            self.tree_widget.open_nodes.remove(&cur_id);
        } else if let Some(parent_id) = cur.parent_id {
            self.tree_widget.selected_id = parent_id;
        }
    }

    fn move_into_tree(&mut self) {
        self.handler_text = "l/→ -> move into tree".to_string();
        let cur_id = self.tree_widget.selected_id;
        let cur = self.tree_widget.nodes.get(cur_id).unwrap();
        if !cur.children.is_empty() {
            if self.tree_widget.open_nodes.contains(&cur_id) {
                self.tree_widget.selected_id = cur.children[0];
            } else {
                self.tree_widget.open_nodes.insert(cur_id);
            }
        }
    }

    fn move_to_parent(&mut self) {
        self.handler_text = "shift+H/shift+← -> move to parent".to_string();
        let cur = self.tree_widget.nodes.get(self.tree_widget.selected_id).unwrap();
        if let Some(parent_id) = cur.parent_id {
            self.tree_widget.selected_id = parent_id;
        }
    }

    fn move_to_first_child(&mut self) {
        self.handler_text = "shift+L/shift+→ -> move to first child".to_string();
        let cur_id = self.tree_widget.selected_id;
        let cur = self.tree_widget.nodes.get(cur_id).unwrap();
        if !cur.children.is_empty() {
            self.tree_widget.open_nodes.insert(cur_id);
            self.tree_widget.selected_id = cur.children[0];
        }
    }

    fn move_to_first_sibling(&mut self) {
        self.handler_text = "0/^ -> move to first sibling".to_string();
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        if let Some(first_sibling) = siblings.first() {
            self.tree_widget.selected_id = *first_sibling;
        }
    }

    fn move_to_last_sibling(&mut self) {
        self.handler_text = "$ -> move to last sibling".to_string();
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        if let Some(last_sibling) = siblings.last() {
            self.tree_widget.selected_id = *last_sibling;
        }
    }

    fn collapse_siblings(&mut self) {
        self.handler_text = "c -> collapse current node and siblings".to_string();
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        for sibling in siblings {
            self.tree_widget.close(sibling);
        }
    }

    fn expand_siblings(&mut self) {
        self.handler_text = "e -> expand current node and siblings".to_string();
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        for sibling in siblings {
            self.tree_widget.open(sibling);
        }
    }

    fn try_search(&mut self, dir: SearchDirection, start_node_id: tree_widget::Id) {
        if let Some(text) = &self.input_text {
            self.find_node_with_text(text.strip_prefix('/').unwrap_or(text).to_lowercase(), start_node_id, dir);
        } else {
            self.handler_text = "nothing to search for".to_string();
        }
    }

    fn find_node_with_text(&mut self, search_text: String, start_node_id: tree_widget::Id, dir: SearchDirection) {
        let mut cur_id = start_node_id;

        loop {
            let next_result = match dir {
                SearchDirection::Forward => self.tree_widget.next(cur_id, false),
                SearchDirection::Backward => self.tree_widget.prev(cur_id, false),
            };

            if let Some(next_id) = next_result {
                // If we've wrapped around to the starting position, we've searched everything
                if next_id == start_node_id {
                    break;
                }

                if let Some(next_node) = self.tree_widget.nodes.get(next_id)
                    && next_node.text.to_lowercase().contains(&search_text)
                {
                    self.handler_text = format!("searchtext: {}, {:?} -> {}", search_text, next_id, next_node.text);
                    self.tree_widget.selected_id = next_id;
                    self.tree_widget.open(next_id);
                    return;
                }

                cur_id = next_id;
            } else {
                let cur_node = self.tree_widget.nodes.get(cur_id).unwrap();
                self.handler_text = format!("no more nodes, searchtext: {}, {:?} -> {}", search_text, cur_id, cur_node.text);
                return;
            }
        }

        self.handler_text = "No matching node found".to_string();
    }
}

impl<'a> Widget for &mut App<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if self.show_image {
            let selected_id = self.tree_widget.selected_id;
            if (self.shown_image_id.is_none() || (self.shown_image_id.is_some() && self.shown_image_id.unwrap() != selected_id))
                && let Some(node) = self.tree_widget.nodes.get(selected_id)
                && let Some(source) = &node.source
                && let Some(dataset) = self.dicom_data.dicom_obj_for_source(source)
                && let Some(pixel_data) = dataset.element(dicom_dictionary_std::tags::PIXEL_DATA).ok()
            {
                let columns = dataset
                    .element(dicom_dictionary_std::tags::COLUMNS)
                    .ok()
                    .and_then(|v| v.uint16().ok())
                    .unwrap();
                let rows = dataset
                    .element(dicom_dictionary_std::tags::ROWS)
                    .ok()
                    .and_then(|v| v.uint16().ok())
                    .unwrap();

                // self.handler_text = "got here6".to_string();
                let slice = pixel_data.uint16_slice().unwrap();
                let buffer: Vec<u8> = slice
                    .iter()
                    .flat_map(|&v| {
                        let byte = ((v / 16) & 0xFF) as u8;
                        [byte, byte, byte]
                    })
                    .collect();
                let image = KittyImage::new(columns as u32, rows as u32, &buffer);
                let _ = image.upload(&mut std::io::stdout());
            }
        } else {
            let _ = self.image.delete(&mut std::io::stdout());
        }

        buf.set_style(area, theme::base());
        let [main_area, footer_area] = self.layouted_areas(area);

        let [mut list_area, image_area] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(main_area);
        if !self.show_image {
            list_area = main_area;
        }

        // !todo: check if this is fast enough for very large tree with > 150k nodes all opened
        let visible = self.tree_widget.visible_nodes();
        let start_idx = visible.iter().position(|&id| id == self.tree_widget.visible_start_id).unwrap();
        let sel_idx = visible.iter().position(|&id| id == self.tree_widget.selected_id).unwrap();
        if sel_idx < start_idx {
            self.tree_widget.visible_start_id = self.tree_widget.selected_id;
        } else if sel_idx - start_idx >= self.page_size {
            // selection not visible, move start to ensure
            self.tree_widget.visible_start_id = visible[sel_idx.saturating_sub(self.page_size - 1)];
        }

        let num_files = self.dicom_data.num_files();
        let files_label = format!(" {num_files} file{} ", if num_files == 1 { "" } else { "s" });
        let mut status = vec![];
        if let Some(search) = &self.input_text {
            status.push(Span::styled(search.clone(), theme::accent()));
            status.push(Span::styled(" · ", theme::muted()));
        }
        status.push(Span::styled(
            format!("{} · {}/{} ", self.sort_label(), sel_idx + 1, visible.len()),
            theme::muted(),
        ));

        let tree_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip(self.input_path.clone())).centered())
            .title(self.app_title())
            .title_bottom(Line::from(Span::styled(files_label, theme::muted())))
            .title_bottom(Line::from(status).right_aligned());

        let tree_renderer = tree_widget::TreeWidgetRenderer::new()
            .block(tree_block)
            .selection_style(theme::selection())
            .guide_style(theme::border())
            .highlighter(theme::node_spans);
        StatefulWidget::render(tree_renderer, list_area, buf, &mut self.tree_widget);

        if self.show_image {
            let image_block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .title(Span::styled(" Image ", theme::muted()));
            let handler_text = Line::from(Span::styled(self.handler_text.clone(), Style::default().fg(theme::YELLOW)));
            Paragraph::new(handler_text).centered().block(image_block).render(image_area, buf);
        }

        self.render_footer(footer_area, buf);

        // Render overlay if shown
        match self.mode {
            Mode::Help(ref mut help_overlay) => help_overlay.render(area, buf),
            Mode::Edit(ref mut tag_edit) => tag_edit.render(area, buf),
            _ => {}
        }

        if self.show_image {
            let image_rect = Rect {
                x: image_area.x + 1,
                y: image_area.y + 1,
                width: image_area.width.saturating_sub(3),
                height: image_area.height.saturating_sub(3),
            };
            let _ = self.image.place(&mut io::stdout(), image_rect);
        } else {
            let _ = self.image.hide(&mut io::stdout());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const TEST_FILES: [&str; 2] = ["test.dcm", "test2.dcm"];

    fn temp_copy_of_testdata(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dcmtagger-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for file in TEST_FILES {
            let src = Path::new("testdata").join(file);
            assert!(
                fs::metadata(&src).unwrap().len() > 1024,
                "{} looks like a Git LFS pointer, run `git lfs pull`",
                src.display()
            );
            fs::copy(&src, dir.join(file)).unwrap();
        }
        dir
    }

    fn app_with_all_files_modified(dir: &Path) -> App<'static> {
        App {
            dicom_data: DicomData::new(dir, false).unwrap(),
            modified_files: TEST_FILES.iter().map(|f| f.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn save_clears_modified_files_on_success() {
        let dir = temp_copy_of_testdata("save-ok");
        let mut app = app_with_all_files_modified(&dir);

        app.save_modified_files();

        assert!(app.modified_files.is_empty());
        assert_eq!(app.handler_text, "Saved 2 file(s)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_keeps_failed_files_marked_as_modified() {
        let dir = temp_copy_of_testdata("save-fail");
        let mut app = app_with_all_files_modified(&dir);
        fs::remove_file(dir.join("test.dcm")).unwrap();
        fs::create_dir(dir.join("test.dcm")).unwrap();

        app.save_modified_files();

        assert_eq!(app.modified_files, BTreeSet::from(["test.dcm".to_string()]));
        assert!(
            app.handler_text.starts_with("Saved 1 of 2 file(s), failed: test.dcm ("),
            "{}",
            app.handler_text
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_reports_files_that_are_not_loaded() {
        let dir = temp_copy_of_testdata("save-unknown");
        let mut app = app_with_all_files_modified(&dir);
        app.modified_files.insert("missing.dcm".to_string());

        app.save_modified_files();

        assert_eq!(app.modified_files, BTreeSet::from(["missing.dcm".to_string()]));
        assert_eq!(app.handler_text, "Saved 2 of 3 file(s), failed: missing.dcm (file not loaded)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_without_modified_files_reports_nothing_to_save() {
        let mut app = App::default();

        app.save_modified_files();

        assert_eq!(app.handler_text, "No modified files to save");
    }
}
