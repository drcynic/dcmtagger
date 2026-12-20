use dicom_core::Tag;
use dicom_core::dictionary::{DataDictionary, DataDictionaryEntry};
use dicom_dictionary_std::{StandardDataDictionary, tags};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent},
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use ratatui_textarea::{Input, TextArea};

use crate::deid::{DateMode, DeidOptions};
use crate::dicom::{self, DicomData};
use crate::theme;

const LABEL_WIDTH: usize = 13;
const MAX_PSEUDONYM_CHARS: usize = 64;
const MIN_RANDOM_OFFSET_DAYS: u128 = 365;
const RANDOM_OFFSET_RANGE: u128 = 3650 - 365 + 1;
const MAX_OFFSET_DAYS: i32 = 365 * 200;
const UNSUPPORTED: [&str; 3] = ["Clean Structured Content", "Clean Graphics", "Clean Pixel Data"];

/// The files the anonymization applies to.
#[derive(Debug, Clone)]
pub struct Target {
    pub label: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opt {
    SafePrivate,
    Uids,
    DeviceIdentity,
    InstitutionIdentity,
    PatientCharacteristics,
    FullDates,
    ModifiedDates,
    CleanDescriptors,
}

impl Opt {
    const ALL: [Opt; 8] = [
        Opt::SafePrivate,
        Opt::Uids,
        Opt::DeviceIdentity,
        Opt::InstitutionIdentity,
        Opt::PatientCharacteristics,
        Opt::FullDates,
        Opt::ModifiedDates,
        Opt::CleanDescriptors,
    ];

    fn label(self) -> &'static str {
        match self {
            Opt::SafePrivate => "Retain Safe Private",
            Opt::Uids => "Retain UIDs",
            Opt::DeviceIdentity => "Retain Device Identity",
            Opt::InstitutionIdentity => "Retain Institution Identity",
            Opt::PatientCharacteristics => "Retain Patient Characteristics",
            Opt::FullDates => "Retain Long. Full Dates",
            Opt::ModifiedDates => "Retain Long. Modified Dates (shift by offset)",
            Opt::CleanDescriptors => "Clean Descriptors (kept, listed for review)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Target,
    Option(Opt),
    Pseudonym,
    Offset,
}

#[derive(Debug)]
pub enum State {
    Editing,
    Canceled,
    Apply { files: Vec<String>, options: DeidOptions },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Warnings {
    burned_in: usize,
    burned_in_missing: usize,
    recognizable: usize,
}

impl Warnings {
    fn of(files: &[String], data: &DicomData) -> Self {
        let mut warnings = Warnings::default();
        for dataset in files.iter().filter_map(|file| data.dataset(file)) {
            let value = |tag| dicom::trimmed_string(dataset, tag).map(|value| value.to_ascii_uppercase());
            match value(tags::BURNED_IN_ANNOTATION).as_deref() {
                Some("YES") => warnings.burned_in += 1,
                Some(_) => {}
                None if matches!(value(tags::MODALITY).as_deref(), Some("US" | "SC" | "XC" | "ES" | "OT")) => {
                    warnings.burned_in_missing += 1
                }
                None => {}
            }
            if value(tags::RECOGNIZABLE_VISUAL_FEATURES).as_deref() == Some("YES") {
                warnings.recognizable += 1;
            }
        }
        warnings
    }
}

#[derive(Debug)]
pub struct AnonymizeDialog {
    selection: Target,
    selection_warnings: Warnings,
    all: Target,
    all_warnings: Warnings,
    use_all: bool,
    enabled: Vec<Opt>,
    pseudonym: TextArea<'static>,
    offset: TextArea<'static>,
    focus: Row,
    message: Option<String>,
    /// After applying: tags kept for manual review with the number of files containing them.
    review: Option<Vec<(Tag, usize)>>,
}

fn text_area(text: &str) -> TextArea<'static> {
    let mut text_area = TextArea::new(vec![text.to_string()]);
    text_area.move_cursor(ratatui_textarea::CursorMove::End);
    text_area
}

fn text_of(text_area: &TextArea) -> String {
    text_area.lines().first().cloned().unwrap_or_default()
}

fn random_offset_days() -> i32 {
    -((MIN_RANDOM_OFFSET_DAYS + uuid::Uuid::new_v4().as_u128() % RANDOM_OFFSET_RANGE) as i32)
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

pub fn tag_name(tag: Tag) -> &'static str {
    StandardDataDictionary.by_tag(tag).map_or("", |entry| entry.alias())
}

impl AnonymizeDialog {
    pub fn new(selection: Target, all: Target, data: &DicomData) -> Self {
        Self {
            selection_warnings: Warnings::of(&selection.files, data),
            all_warnings: Warnings::of(&all.files, data),
            use_all: selection.files.len() == all.files.len(),
            selection,
            all,
            enabled: Vec::new(),
            pseudonym: text_area(""),
            offset: text_area(&random_offset_days().to_string()),
            focus: Row::Target,
            message: None,
            review: None,
        }
    }

    /// Switches to the list of elements kept for manual review, closed with any key.
    pub fn show_review(&mut self, review: Vec<(Tag, usize)>) {
        self.review = Some(review);
    }

    fn target(&self) -> &Target {
        if self.use_all { &self.all } else { &self.selection }
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = vec![Row::Target];
        rows.extend(Opt::ALL.iter().map(|&opt| Row::Option(opt)));
        rows.push(Row::Pseudonym);
        if self.enabled.contains(&Opt::ModifiedDates) {
            rows.push(Row::Offset);
        }
        rows
    }

    fn is_text_focused(&self) -> bool {
        matches!(self.focus, Row::Pseudonym | Row::Offset)
    }

    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> State {
        if self.review.is_some() {
            return State::Canceled;
        }
        let text_focused = self.is_text_focused();
        match key_event.code {
            KeyCode::Esc => return State::Canceled,
            KeyCode::Enter | KeyCode::Char('\n' | '\r') => return self.try_apply(),
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::Char('j') if !text_focused => self.move_focus(1),
            KeyCode::Char('k') if !text_focused => self.move_focus(-1),
            KeyCode::Char('a') if !text_focused => self.use_all = !self.use_all,
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if !text_focused => self.toggle_focused(),
            _ => {
                if let Some(text_area) = self.focused_text_area() {
                    text_area.input(Input::from(key_event));
                }
            }
        }
        self.message = None;
        State::Editing
    }

    pub fn handle_paste(&mut self, text: &str) {
        let first_line = text.lines().next().unwrap_or_default().to_string();
        if let Some(text_area) = self.focused_text_area() {
            text_area.insert_str(first_line);
        }
    }

    fn focused_text_area(&mut self) -> Option<&mut TextArea<'static>> {
        match self.focus {
            Row::Pseudonym => Some(&mut self.pseudonym),
            Row::Offset => Some(&mut self.offset),
            _ => None,
        }
    }

    fn move_focus(&mut self, delta: isize) {
        let rows = self.rows();
        let index = rows.iter().position(|&row| row == self.focus).unwrap_or(0);
        self.focus = rows[(index as isize + delta).rem_euclid(rows.len() as isize) as usize];
    }

    fn toggle_focused(&mut self) {
        match self.focus {
            Row::Target => self.use_all = !self.use_all,
            Row::Option(opt) => {
                if let Some(index) = self.enabled.iter().position(|&enabled| enabled == opt) {
                    self.enabled.remove(index);
                } else {
                    let exclusive = match opt {
                        Opt::FullDates => Some(Opt::ModifiedDates),
                        Opt::ModifiedDates => Some(Opt::FullDates),
                        _ => None,
                    };
                    self.enabled.retain(|&enabled| Some(enabled) != exclusive);
                    self.enabled.push(opt);
                }
            }
            Row::Pseudonym | Row::Offset => {}
        }
    }

    fn options(&self) -> Result<DeidOptions, String> {
        let on = |opt| self.enabled.contains(&opt);
        let pseudonym = text_of(&self.pseudonym).trim().to_string();
        if pseudonym.chars().count() > MAX_PSEUDONYM_CHARS || pseudonym.chars().any(|c| c == '\\' || c.is_control()) {
            return Err(format!("pseudonym: at most {MAX_PSEUDONYM_CHARS} characters, no backslash"));
        }
        let dates = if on(Opt::FullDates) {
            DateMode::Full
        } else if on(Opt::ModifiedDates) {
            match text_of(&self.offset).trim().parse::<i32>() {
                Ok(days) if days != 0 && days.abs() <= MAX_OFFSET_DAYS => DateMode::Shift(days),
                _ => return Err(format!("date offset: a non-zero number of days up to ±{MAX_OFFSET_DAYS}")),
            }
        } else {
            DateMode::Remove
        };
        Ok(DeidOptions {
            retain_safe_private: on(Opt::SafePrivate),
            retain_uids: on(Opt::Uids),
            retain_device_identity: on(Opt::DeviceIdentity),
            retain_institution_identity: on(Opt::InstitutionIdentity),
            retain_patient_characteristics: on(Opt::PatientCharacteristics),
            dates,
            clean_descriptors: on(Opt::CleanDescriptors),
            pseudonym: (!pseudonym.is_empty()).then_some(pseudonym),
        })
    }

    fn try_apply(&mut self) -> State {
        if self.target().files.is_empty() {
            self.message = Some("no files in target".to_string());
            return State::Editing;
        }
        match self.options() {
            Ok(options) => State::Apply {
                files: self.target().files.clone(),
                options,
            },
            Err(message) => {
                self.message = Some(message);
                State::Editing
            }
        }
    }

    fn warning_lines(&self) -> Vec<String> {
        let warnings = if self.use_all {
            &self.all_warnings
        } else {
            &self.selection_warnings
        };
        let mut lines = Vec::new();
        let mut count_line = |count: usize, text: &str| {
            if count > 0 {
                lines.push(format!("{count} file{} {text}", plural(count)));
            }
        };
        count_line(warnings.burned_in, "with BurnedInAnnotation = YES (pixel data is not cleaned)");
        count_line(warnings.burned_in_missing, "of modality US/SC/XC/ES/OT without BurnedInAnnotation");
        count_line(warnings.recognizable, "with RecognizableVisualFeatures = YES");
        if !self.use_all && self.selection.files.len() < self.all.files.len() {
            lines.push("Files outside the target keep references to the old UIDs".to_string());
        }
        lines.push("Originals are overwritten when saving with w; file and directory names are not changed".to_string());
        lines
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        let width = ((area.width as f32 * 0.75) as u16).max(area.width.min(60));
        let height = ((area.height as f32 * 0.8) as u16).max(area.height.min(24));
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        Clear.render(popup_area, buf);
        let hints: &[(&str, &str)] = if self.review.is_some() {
            &[("any key", "close")]
        } else {
            &[
                ("enter", "apply"),
                ("↑/↓", "move"),
                ("space", "toggle"),
                ("a", "all files"),
                ("esc", "cancel"),
            ]
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip("Anonymize")))
            .title_bottom(Line::from(theme::key_hints(hints)).right_aligned());
        let inner = block.inner(popup_area);
        block.render(popup_area, buf);
        let lines = match &self.review {
            Some(review) => review_lines(review),
            None => self.form_lines(inner.width),
        };
        for (y, line) in (inner.top()..inner.bottom()).zip(lines) {
            line.render(Rect { y, height: 1, ..inner }, buf);
        }
    }

    fn form_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for row in self.rows() {
            if row == Row::Pseudonym {
                for label in UNSUPPORTED {
                    lines.push(Line::from(Span::styled(format!("  [ ] {label} (not supported)"), theme::muted())));
                }
                lines.push(Line::default());
            }
            lines.push(self.row_line(row, width));
            if row == Row::Target {
                lines.push(Line::default());
                lines.push(Line::from(Span::styled("  [x] Basic Profile (always)", theme::muted())));
            }
        }
        lines.push(Line::default());
        if let Some(message) = &self.message {
            lines.push(Line::from(Span::styled(format!("✗ {message}"), Style::default().fg(theme::RED))));
        }
        for warning in self.warning_lines() {
            lines.push(Line::from(Span::styled(format!("! {warning}"), Style::default().fg(theme::YELLOW))));
        }
        lines
    }

    fn row_line(&self, row: Row, width: u16) -> Line<'static> {
        let focused = self.focus == row;
        let marker = Span::styled(if focused { "› " } else { "  " }, theme::accent());
        let label_style = if focused {
            theme::accent().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::FG)
        };
        let value_style = if focused {
            Style::default().fg(theme::FG).bg(theme::SURFACE)
        } else {
            Style::default().fg(theme::FG)
        };
        let field = |label: &str, value: String| {
            let room = (width as usize).saturating_sub(LABEL_WIDTH + 2);
            Line::from(vec![
                marker.clone(),
                Span::styled(format!("{label:<LABEL_WIDTH$}"), label_style),
                Span::styled(theme::truncate_with_ellipsis(&value, room), value_style),
            ])
        };
        match row {
            Row::Target => {
                let target = self.target();
                let label = if self.use_all { "all loaded files" } else { &target.label };
                field(
                    "Target",
                    format!("{label} – {} file{}", target.files.len(), plural(target.files.len())),
                )
            }
            Row::Option(opt) => {
                let check = if self.enabled.contains(&opt) { "[x]" } else { "[ ]" };
                Line::from(vec![marker, Span::styled(format!("{check} {}", opt.label()), label_style)])
            }
            Row::Pseudonym => field("Pseudonym", text_with_cursor(&self.pseudonym, focused)),
            Row::Offset => field("Offset days", text_with_cursor(&self.offset, focused)),
        }
    }
}

fn text_with_cursor(text_area: &TextArea, focused: bool) -> String {
    let mut text = text_of(text_area);
    if focused {
        let index = text.char_indices().nth(text_area.cursor().1).map_or(text.len(), |(index, _)| index);
        text.insert(index, '▏');
    }
    text
}

fn review_lines(review: &[(Tag, usize)]) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(Span::styled(
            "Kept for manual review, check and edit them before saving:",
            Style::default().fg(theme::YELLOW),
        )),
        Line::default(),
    ];
    lines.extend(review.iter().map(|&(tag, files)| {
        Line::from(vec![
            Span::styled(format!("{tag}  "), Style::default().fg(theme::FG)),
            Span::styled(
                format!("{:<40}", tag_name(tag)),
                Style::default().fg(theme::FG).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{files} file{}", plural(files)), theme::muted()),
        ])
    }));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, VR};

    fn data() -> DicomData {
        let file = |modality: &str, burned_in: Option<&str>| {
            let mut elements = vec![DataElement::new(tags::MODALITY, VR::CS, modality)];
            elements.extend(burned_in.map(|value| DataElement::new(tags::BURNED_IN_ANNOTATION, VR::CS, value)));
            DicomData::test_dataset(elements)
        };
        DicomData::from_datasets(
            true,
            vec![
                ("a.dcm", file("US", None)),
                ("b.dcm", file("CT", Some("YES"))),
                ("c.dcm", file("CT", None)),
            ],
        )
    }

    fn dialog() -> AnonymizeDialog {
        let selection = Target {
            label: "series CT".to_string(),
            files: vec!["b.dcm".to_string(), "c.dcm".to_string()],
        };
        let all = Target {
            label: "all loaded files".to_string(),
            files: vec!["a.dcm".to_string(), "b.dcm".to_string(), "c.dcm".to_string()],
        };
        AnonymizeDialog::new(selection, all, &data())
    }

    fn press(dialog: &mut AnonymizeDialog, code: KeyCode) -> State {
        dialog.handle_key_event(KeyEvent::from(code))
    }

    fn focus_option(dialog: &mut AnonymizeDialog, opt: Opt) {
        while dialog.focus != Row::Option(opt) {
            press(dialog, KeyCode::Down);
        }
    }

    fn render(dialog: &mut AnonymizeDialog) -> String {
        let area = Rect::new(0, 0, 110, 32);
        let mut buf = Buffer::empty(area);
        dialog.render(area, &mut buf);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn default_random_offset_is_one_to_ten_years_back() {
        for _ in 0..100 {
            let days = random_offset_days();
            assert!((-3650..=-365).contains(&days), "{days}");
        }
    }

    #[test]
    fn enter_applies_the_basic_profile_to_the_selection() {
        let mut dialog = dialog();
        let State::Apply { files, options } = press(&mut dialog, KeyCode::Enter) else {
            panic!("not applied")
        };
        assert_eq!(files, ["b.dcm", "c.dcm"]);
        assert_eq!(options, DeidOptions::default());
    }

    #[test]
    fn a_toggles_all_files_and_warnings_follow_the_target() {
        let mut dialog = dialog();
        let screen = render(&mut dialog);
        assert!(screen.contains("series CT – 2 files"), "{screen}");
        assert!(screen.contains("1 file with BurnedInAnnotation = YES"), "{screen}");
        assert!(!screen.contains("US/SC/XC/ES/OT"), "{screen}");
        assert!(
            screen.contains("Files outside the target keep references to the old UIDs"),
            "{screen}"
        );

        press(&mut dialog, KeyCode::Char('a'));
        let screen = render(&mut dialog);
        assert!(screen.contains("all loaded files – 3 files"), "{screen}");
        assert!(
            screen.contains("1 file of modality US/SC/XC/ES/OT without BurnedInAnnotation"),
            "{screen}"
        );
        assert!(!screen.contains("Files outside the target"), "{screen}");
        let State::Apply { files, .. } = press(&mut dialog, KeyCode::Enter) else {
            panic!("not applied")
        };
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn date_options_are_exclusive_and_the_offset_is_validated() {
        let mut dialog = dialog();
        focus_option(&mut dialog, Opt::FullDates);
        press(&mut dialog, KeyCode::Char(' '));
        focus_option(&mut dialog, Opt::ModifiedDates);
        press(&mut dialog, KeyCode::Char(' '));
        assert_eq!(dialog.enabled, [Opt::ModifiedDates]);
        assert!(dialog.rows().contains(&Row::Offset));

        while dialog.focus != Row::Offset {
            press(&mut dialog, KeyCode::Down);
        }
        dialog.offset = text_area("");
        for c in "-30x".chars() {
            press(&mut dialog, KeyCode::Char(c));
        }
        assert!(matches!(press(&mut dialog, KeyCode::Enter), State::Editing));
        assert!(render(&mut dialog).contains("date offset"));
        press(&mut dialog, KeyCode::Backspace);
        let State::Apply { options, .. } = press(&mut dialog, KeyCode::Enter) else {
            panic!("not applied")
        };
        assert_eq!(options.dates, DateMode::Shift(-30));
    }

    #[test]
    fn options_and_pseudonym_are_passed_on() {
        let mut dialog = dialog();
        for opt in [Opt::SafePrivate, Opt::Uids, Opt::InstitutionIdentity, Opt::CleanDescriptors] {
            focus_option(&mut dialog, opt);
            press(&mut dialog, KeyCode::Char(' '));
        }
        while dialog.focus != Row::Pseudonym {
            press(&mut dialog, KeyCode::Down);
        }
        dialog.handle_paste("SUBJ-a\nignored");
        press(&mut dialog, KeyCode::Char('j'));
        let State::Apply { options, .. } = press(&mut dialog, KeyCode::Enter) else {
            panic!("not applied")
        };
        assert!(options.retain_safe_private && options.retain_uids && options.retain_institution_identity && options.clean_descriptors);
        assert!(!options.retain_device_identity && !options.retain_patient_characteristics);
        assert_eq!(options.pseudonym.as_deref(), Some("SUBJ-aj"));

        dialog.handle_paste("a\\b");
        assert!(matches!(press(&mut dialog, KeyCode::Enter), State::Editing));
        assert!(render(&mut dialog).contains("pseudonym"));
    }

    #[test]
    fn review_list_shows_tags_and_closes_with_any_key() {
        let mut dialog = dialog();
        dialog.show_review(vec![(tags::STUDY_DESCRIPTION, 2)]);
        let screen = render(&mut dialog);
        assert!(screen.contains("(0008,1030)  StudyDescription"), "{screen}");
        assert!(screen.contains("2 files"), "{screen}");
        assert!(matches!(press(&mut dialog, KeyCode::Char('q')), State::Canceled));
    }

    #[test]
    fn unsupported_options_are_listed() {
        let screen = render(&mut dialog());
        for label in UNSUPPORTED {
            assert!(screen.contains(&format!("[ ] {label} (not supported)")), "{screen}");
        }
        assert!(screen.contains("[x] Basic Profile (always)"), "{screen}");
    }
}
