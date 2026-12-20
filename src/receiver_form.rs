use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use ratatui_textarea::{CursorMove, Input, TextArea};

use crate::receivers::{DEFAULT_PORT, Receiver, TlsMode};
use crate::theme;

const LABEL_WIDTH: u16 = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    AeTitle,
    Host,
    Port,
    CallingAe,
    Timeout,
    Tls,
    Ca,
    Cert,
    Key,
    ServerName,
}

const TEXT_FIELDS: [Field; 10] = [
    Field::Name,
    Field::AeTitle,
    Field::Host,
    Field::Port,
    Field::CallingAe,
    Field::Timeout,
    Field::Ca,
    Field::Cert,
    Field::Key,
    Field::ServerName,
];

impl Field {
    fn label(self) -> &'static str {
        match self {
            Field::Name => "Name",
            Field::AeTitle => "AE title",
            Field::Host => "Host",
            Field::Port => "Port",
            Field::CallingAe => "Calling AE",
            Field::Timeout => "Timeout (s)",
            Field::Tls => "TLS",
            Field::Ca => "CA file",
            Field::Cert => "Client cert",
            Field::Key => "Client key",
            Field::ServerName => "Server name",
        }
    }

    fn text_index(self) -> Option<usize> {
        TEXT_FIELDS.iter().position(|&field| field == self)
    }

    /// The field a validation message of `Receiver::validate` is about.
    fn of_error(message: &str) -> Option<Field> {
        [
            ("ae_title", Field::AeTitle),
            ("calling_ae_title", Field::CallingAe),
            ("host", Field::Host),
            ("port", Field::Port),
            ("timeout", Field::Timeout),
            ("server name", Field::ServerName),
            ("ca ", Field::Ca),
            ("cert ", Field::Cert),
            ("key ", Field::Key),
        ]
        .into_iter()
        .find(|(prefix, _)| message.starts_with(prefix))
        .map(|(_, field)| field)
    }
}

#[derive(Debug, PartialEq)]
pub enum FormResult {
    Editing,
    Cancel,
    /// The original name (`None` for a new receiver) and the validated receiver.
    Save(Option<String>, Box<Receiver>),
}

/// Form to add or edit one receiver; `max_pdu` and the file-wide defaults are taken over from `template`.
#[derive(Debug)]
pub struct ReceiverForm {
    original: Option<String>,
    template: Receiver,
    taken_names: Vec<String>,
    texts: Vec<TextArea<'static>>,
    tls: TlsMode,
    focus: Field,
    error: Option<String>,
}

fn text_area(text: &str, placeholder: &str) -> TextArea<'static> {
    let mut text_area = TextArea::new(vec![text.to_string()]);
    text_area.move_cursor(CursorMove::End);
    text_area.set_cursor_line_style(Style::default());
    text_area.set_placeholder_text(placeholder);
    text_area.set_placeholder_style(theme::muted());
    text_area
}

impl ReceiverForm {
    /// `original`: the receiver to edit, `None` to add one. `template` carries the file-wide defaults.
    pub fn new(original: Option<&Receiver>, template: Receiver, taken_names: Vec<String>) -> Self {
        let receiver = original.unwrap_or(&template);
        let optional = |value: &Option<String>| value.clone().unwrap_or_default();
        let port = if original.is_some() {
            receiver.port.to_string()
        } else {
            String::new()
        };
        let default_calling = format!("default {}", template.calling_ae_title());
        let texts = TEXT_FIELDS
            .iter()
            .map(|field| match field {
                Field::Name => text_area(&receiver.name, ""),
                Field::AeTitle => text_area(&receiver.ae_title, "called AE title"),
                Field::Host => text_area(&receiver.host, "host name or IP address"),
                Field::Port => text_area(&port, &format!("default {DEFAULT_PORT}")),
                Field::CallingAe => text_area(&optional(&receiver.calling_ae_title), &default_calling),
                Field::Timeout => text_area(&receiver.timeout_secs.map(|t| t.to_string()).unwrap_or_default(), "default 30"),
                Field::Ca => text_area(&optional(&receiver.ca), "PEM file with the trusted CA certificate(s)"),
                Field::Cert => text_area(&optional(&receiver.cert), "PEM file with the client certificate chain"),
                Field::Key => text_area(&optional(&receiver.key), "unencrypted PEM private key"),
                Field::ServerName => text_area(&optional(&receiver.server_name), "default: the host"),
                Field::Tls => unreachable!(),
            })
            .collect();
        let tls = receiver.tls;
        Self {
            original: original.map(|receiver| receiver.name.clone()),
            template: Receiver {
                max_pdu: original.and_then(|receiver| receiver.max_pdu),
                ..template
            },
            taken_names,
            texts,
            tls,
            focus: Field::Name,
            error: None,
        }
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![
            Field::Name,
            Field::AeTitle,
            Field::Host,
            Field::Port,
            Field::CallingAe,
            Field::Timeout,
            Field::Tls,
        ];
        match self.tls {
            TlsMode::Off => {}
            TlsMode::Tls => fields.extend([Field::Ca, Field::ServerName]),
            TlsMode::Mtls => fields.extend([Field::Ca, Field::Cert, Field::Key, Field::ServerName]),
        }
        fields
    }

    fn text(&self, field: Field) -> String {
        field
            .text_index()
            .and_then(|index| self.texts[index].lines().first())
            .map(|line| line.trim().to_string())
            .unwrap_or_default()
    }

    fn optional(&self, field: Field) -> Option<String> {
        Some(self.text(field)).filter(|text| !text.is_empty())
    }

    fn move_focus(&mut self, delta: isize) {
        let fields = self.fields();
        let index = fields.iter().position(|&field| field == self.focus).unwrap_or(0);
        let next = (index as isize + delta).rem_euclid(fields.len() as isize) as usize;
        self.focus = fields[next];
    }

    fn cycle_tls(&mut self, delta: isize) {
        let index = TlsMode::ALL.iter().position(|&mode| mode == self.tls).unwrap_or(0);
        self.tls = TlsMode::ALL[(index as isize + delta).rem_euclid(TlsMode::ALL.len() as isize) as usize];
    }

    /// Hidden TLS fields keep their values, so switching the mode back and forth loses nothing.
    fn build(&self) -> Result<Receiver, (Field, String)> {
        let name = self.text(Field::Name);
        if name.is_empty() {
            return Err((Field::Name, "name is empty".to_string()));
        }
        if self.original.as_deref() != Some(name.as_str()) && self.taken_names.contains(&name) {
            return Err((Field::Name, format!("name '{name}' is already used")));
        }
        let port = match self.optional(Field::Port) {
            Some(port) => port
                .parse::<u32>()
                .map_err(|_| (Field::Port, "port must be a number in 1-65535".to_string()))?,
            None => u32::from(DEFAULT_PORT),
        };
        let timeout_secs = match self.optional(Field::Timeout) {
            Some(timeout) => Some(
                timeout
                    .parse::<u64>()
                    .map_err(|_| (Field::Timeout, "timeout must be a number of seconds".to_string()))?,
            ),
            None => None,
        };
        let receiver = Receiver {
            name,
            ae_title: self.text(Field::AeTitle),
            host: self.text(Field::Host),
            port,
            calling_ae_title: self.optional(Field::CallingAe),
            timeout_secs,
            tls: self.tls,
            ca: self.optional(Field::Ca),
            cert: self.optional(Field::Cert),
            key: self.optional(Field::Key),
            server_name: self.optional(Field::ServerName),
            ..self.template.clone()
        };
        receiver.validate().map_err(|e| (Field::of_error(&e).unwrap_or(self.focus), e))?;
        Ok(receiver)
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> FormResult {
        match key.code {
            KeyCode::Esc => return FormResult::Cancel,
            KeyCode::Enter | KeyCode::Char('\n' | '\r') => return self.submit(),
            KeyCode::Char('m') if key.modifiers.contains(KeyModifiers::CONTROL) => return self.submit(),
            KeyCode::Tab | KeyCode::Down => self.move_focus(1),
            KeyCode::BackTab | KeyCode::Up => self.move_focus(-1),
            KeyCode::Left if self.focus == Field::Tls => self.cycle_tls(-1),
            KeyCode::Right | KeyCode::Char(' ') if self.focus == Field::Tls => self.cycle_tls(1),
            _ => {
                if let Some(index) = self.focus.text_index()
                    && self.texts[index].input(Input::from(key))
                {
                    self.error = None;
                }
            }
        }
        FormResult::Editing
    }

    fn submit(&mut self) -> FormResult {
        match self.build() {
            Ok(receiver) => FormResult::Save(self.original.clone(), Box::new(receiver)),
            Err((field, error)) => {
                self.focus = field;
                self.error = Some(error);
                FormResult::Editing
            }
        }
    }

    /// Inserts the first line of `text` into the focused text field.
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(index) = self.focus.text_index() {
            self.texts[index].insert_str(text.lines().next().unwrap_or_default());
            self.error = None;
        }
    }

    pub fn hints(&self) -> &'static [(&'static str, &'static str)] {
        match self.focus {
            Field::Tls => &[("enter", "save"), ("tab", "field"), ("←/→", "mode"), ("esc", "cancel")],
            _ => &[("enter", "save"), ("tab", "field"), ("esc", "cancel")],
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let fields = self.fields();
        let width = (area.width * 7 / 10).clamp(area.width.min(50), area.width);
        let height = (fields.len() as u16 + 4).min(area.height);
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        Clear.render(popup_area, buf);
        let title = if self.original.is_some() { "Edit receiver" } else { "Add receiver" };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip(title)))
            .title_bottom(Line::from(theme::key_hints(self.hints())).right_aligned());
        let inner = block.inner(popup_area);
        block.render(popup_area, buf);
        let rows = Layout::vertical(vec![Constraint::Length(1); fields.len() + 2]).split(inner);
        for (row, &field) in rows.iter().zip(&fields) {
            self.render_field(field, *row, buf);
        }
        if let (Some(error), Some(row)) = (&self.error, rows.get(fields.len() + 1)) {
            Line::from(Span::styled(format!("✗ {error}"), Style::default().fg(theme::RED))).render(*row, buf);
        }
    }

    fn render_field(&self, field: Field, area: Rect, buf: &mut Buffer) {
        let focused = self.focus == field;
        let label_style = if focused {
            theme::accent().add_modifier(Modifier::BOLD)
        } else {
            theme::muted()
        };
        let [label_area, value_area] = Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Fill(1)]).areas(area);
        Span::styled(field.label(), label_style).render(label_area, buf);
        let value_style = Style::default().fg(theme::FG);
        match field.text_index() {
            None => {
                let text = Span::styled(self.tls.as_str(), value_style);
                let line = if focused {
                    Line::from(vec![Span::styled("‹ ", theme::accent()), text, Span::styled(" ›", theme::accent())])
                } else {
                    Line::from(text)
                };
                line.render(value_area, buf);
            }
            Some(index) => {
                let mut text_area = self.texts[index].clone();
                let style = if focused {
                    Style::default().fg(theme::FG).bg(theme::SURFACE)
                } else {
                    value_style
                };
                text_area.set_style(style);
                if !focused {
                    text_area.set_cursor_style(style);
                }
                text_area.render(value_area, buf);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn press(form: &mut ReceiverForm, code: KeyCode) -> FormResult {
        form.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(form: &mut ReceiverForm, text: &str) {
        for c in text.chars() {
            press(form, KeyCode::Char(c));
        }
    }

    fn clear(form: &mut ReceiverForm) {
        let index = form.focus.text_index().unwrap();
        form.texts[index] = text_area("", "");
    }

    fn template() -> Receiver {
        Receiver {
            default_calling_ae_title: Some("SITE".to_string()),
            config_dir: PathBuf::from("/cfg"),
            ..Default::default()
        }
    }

    fn saved(result: FormResult) -> (Option<String>, Receiver) {
        match result {
            FormResult::Save(original, receiver) => (original, *receiver),
            other => panic!("{other:?}"),
        }
    }

    fn render_text(form: &ReceiverForm) -> String {
        let area = Rect::new(0, 0, 90, 24);
        let mut buf = Buffer::empty(area);
        form.render(area, &mut buf);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn add_fills_fields_and_inherits_defaults() {
        let mut form = ReceiverForm::new(None, template(), vec!["Other".to_string()]);
        type_text(&mut form, "Orthanc");
        press(&mut form, KeyCode::Tab);
        type_text(&mut form, "ORTHANC");
        press(&mut form, KeyCode::Tab);
        type_text(&mut form, "127.0.0.1");
        press(&mut form, KeyCode::Tab);
        type_text(&mut form, "4242");
        let (original, receiver) = saved(press(&mut form, KeyCode::Enter));
        assert_eq!(original, None);
        assert_eq!(
            (
                receiver.name.as_str(),
                receiver.ae_title.as_str(),
                receiver.host.as_str(),
                receiver.port
            ),
            ("Orthanc", "ORTHANC", "127.0.0.1", 4242)
        );
        assert_eq!(receiver.calling_ae_title, None);
        assert_eq!(receiver.calling_ae_title(), "SITE");
        assert_eq!(receiver.config_dir, PathBuf::from("/cfg"));
        assert_eq!(receiver.tls, TlsMode::Off);
    }

    #[test]
    fn empty_port_defaults_to_11112() {
        let mut form = ReceiverForm::new(None, template(), Vec::new());
        assert!(render_text(&form).contains("default 11112"));
        for text in ["Local", "SCP", "localhost"] {
            type_text(&mut form, text);
            press(&mut form, KeyCode::Tab);
        }
        let (_, receiver) = saved(press(&mut form, KeyCode::Enter));
        assert_eq!(receiver.port, 11112);
    }

    #[test]
    fn validation_errors_focus_the_field() {
        let mut form = ReceiverForm::new(None, template(), vec!["Taken".to_string()]);
        assert_eq!(press(&mut form, KeyCode::Enter), FormResult::Editing);
        assert_eq!(form.error.as_deref(), Some("name is empty"));
        type_text(&mut form, "Taken");
        assert_eq!(form.error, None);
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.error.as_deref(), Some("name 'Taken' is already used"));
        clear(&mut form);
        type_text(&mut form, "New");
        for _ in 0..3 {
            press(&mut form, KeyCode::Tab);
        }
        type_text(&mut form, "abc");
        press(&mut form, KeyCode::Enter);
        assert_eq!(
            (form.focus, form.error.as_deref()),
            (Field::Port, Some("port must be a number in 1-65535"))
        );
        clear(&mut form);
        type_text(&mut form, "70000");
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.focus, Field::AeTitle);
        assert_eq!(form.error.as_deref(), Some("ae_title is empty"));
        type_text(&mut form, "THIS-AE-IS-WAY-TOO-LONG");
        press(&mut form, KeyCode::Enter);
        assert!(form.error.as_deref().unwrap().contains("longer than 16"), "{:?}", form.error);
        clear(&mut form);
        type_text(&mut form, "AE");
        press(&mut form, KeyCode::Enter);
        assert_eq!((form.focus, form.error.as_deref()), (Field::Host, Some("host is empty")));
        type_text(&mut form, "h");
        press(&mut form, KeyCode::Enter);
        assert_eq!(
            (form.focus, form.error.as_deref()),
            (Field::Port, Some("port 70000 is not in 1-65535"))
        );
        clear(&mut form);
        type_text(&mut form, "104");
        press(&mut form, KeyCode::Tab);
        press(&mut form, KeyCode::Tab);
        type_text(&mut form, "abc");
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.error.as_deref(), Some("timeout must be a number of seconds"));
        clear(&mut form);
        assert!(matches!(press(&mut form, KeyCode::Enter), FormResult::Save(..)));
    }

    #[test]
    fn tls_fields_appear_with_the_mode_and_are_checked() {
        let dir = std::env::temp_dir().join(format!("dcmtagger-form-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ca.pem"), "").unwrap();
        let existing = Receiver {
            name: "PACS".to_string(),
            ae_title: "PACS".to_string(),
            host: "pacs.example.org".to_string(),
            port: 2762,
            max_pdu: Some(65536),
            ..template()
        };
        let mut form = ReceiverForm::new(Some(&existing), template(), vec!["PACS".to_string()]);
        assert!(!render_text(&form).contains("CA file"));
        form.focus = Field::Tls;
        press(&mut form, KeyCode::Right);
        let text = render_text(&form);
        assert!(
            text.contains("CA file") && text.contains("Server name") && !text.contains("Client key"),
            "{text}"
        );
        press(&mut form, KeyCode::Enter);
        assert_eq!(form.focus, Field::Ca);
        assert_eq!(form.error.as_deref(), Some("ca is required for tls = \"tls\""));
        type_text(&mut form, &dir.join("missing.pem").display().to_string());
        press(&mut form, KeyCode::Enter);
        assert!(form.error.as_deref().unwrap().starts_with("ca file "), "{:?}", form.error);
        clear(&mut form);
        type_text(&mut form, &dir.join("ca.pem").display().to_string());
        let (original, receiver) = saved(press(&mut form, KeyCode::Enter));
        assert_eq!(original.as_deref(), Some("PACS"));
        assert_eq!(receiver.tls, TlsMode::Tls);
        assert_eq!(receiver.max_pdu, Some(65536));

        form.focus = Field::Tls;
        press(&mut form, KeyCode::Right);
        assert!(render_text(&form).contains("Client key"));
        press(&mut form, KeyCode::Enter);
        assert_eq!(
            (form.focus, form.error.as_deref()),
            (Field::Cert, Some("cert is required for tls = \"mtls\""))
        );
        form.focus = Field::Tls;
        press(&mut form, KeyCode::Right);
        let (_, receiver) = saved(press(&mut form, KeyCode::Enter));
        assert_eq!(receiver.tls, TlsMode::Off);
        assert_eq!(receiver.ca, Some(dir.join("ca.pem").display().to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paste_inserts_the_first_line_and_esc_cancels() {
        let mut form = ReceiverForm::new(None, template(), Vec::new());
        form.handle_paste("Orthanc\nignored");
        assert_eq!(form.text(Field::Name), "Orthanc");
        assert_eq!(press(&mut form, KeyCode::Esc), FormResult::Cancel);
    }

    #[test]
    fn render_shows_title_placeholders_and_error() {
        let mut form = ReceiverForm::new(None, template(), Vec::new());
        press(&mut form, KeyCode::Enter);
        let text = render_text(&form);
        assert!(text.contains("Add receiver"), "{text}");
        assert!(text.contains("Calling AE") && text.contains("default SITE"), "{text}");
        assert!(text.contains("✗ name is empty"), "{text}");
    }
}
