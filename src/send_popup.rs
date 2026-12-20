use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, LineGauge, Padding, Paragraph, Widget},
};

use crate::dicom::DicomData;
use crate::dimse::{self, FileOutcome, SendEvent};
use crate::receivers::{self, ConfigPaths, Receiver, ReceiverConfig, State};
use crate::status::StatusLevel;
use crate::theme;

const MAX_LISTED_FAILURES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    SelectedFile,
    SelectedNode,
    Modified,
    All,
}

impl ScopeKind {
    fn label(self) -> &'static str {
        match self {
            ScopeKind::SelectedFile => "Selected file",
            ScopeKind::SelectedNode => "Selected node",
            ScopeKind::Modified => "Modified files",
            ScopeKind::All => "All files",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub kind: ScopeKind,
    pub keys: Vec<String>,
    /// Number of `keys` with unsaved edits.
    pub unsaved: usize,
}

/// The scopes with at least one file; "selected node" only if it differs from "selected file".
pub fn scopes<'k>(
    selected_file: Option<&str>,
    below_selected: BTreeSet<String>,
    modified: &BTreeSet<String>,
    all: impl Iterator<Item = &'k str>,
) -> Vec<Scope> {
    let selected_file: Vec<String> = selected_file.map(str::to_string).into_iter().collect();
    let below_selected: Vec<String> = below_selected.into_iter().collect();
    let below_selected = if below_selected == selected_file {
        Vec::new()
    } else {
        below_selected
    };
    [
        (ScopeKind::SelectedFile, selected_file),
        (ScopeKind::SelectedNode, below_selected),
        (ScopeKind::Modified, modified.iter().cloned().collect()),
        (ScopeKind::All, all.map(str::to_string).collect()),
    ]
    .into_iter()
    .filter(|(_, keys)| !keys.is_empty())
    .map(|(kind, keys)| Scope {
        kind,
        unsaved: keys.iter().filter(|key| modified.contains(*key)).count(),
        keys,
    })
    .collect()
}

/// Background C-STORE job; its results are kept after it finished until the next send.
#[derive(Debug)]
pub struct SendJob {
    receiver: String,
    total: usize,
    current: Option<String>,
    results: Vec<(String, FileOutcome)>,
    finished: Option<(bool, Option<String>)>,
    cancel: Arc<AtomicBool>,
    events: mpsc::Receiver<SendEvent>,
}

impl SendJob {
    pub fn start(receiver: Receiver, data: DicomData, keys: Vec<String>) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let job = Self::new(&receiver.name, keys.len(), cancel.clone(), rx);
        thread::spawn(move || dimse::send_files(&receiver, &data, &keys, &cancel, &tx, |_| Ok(())));
        job
    }

    fn new(receiver: &str, total: usize, cancel: Arc<AtomicBool>, events: mpsc::Receiver<SendEvent>) -> Self {
        Self {
            receiver: receiver.to_string(),
            total,
            current: None,
            results: Vec::new(),
            finished: None,
            cancel,
            events,
        }
    }

    pub fn is_running(&self) -> bool {
        self.finished.is_none()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Applies the pending events; returns the status message once the job has finished.
    pub fn poll(&mut self) -> Option<(StatusLevel, String)> {
        while self.is_running() {
            match self.events.try_recv() {
                Ok(SendEvent::Progress { current, .. }) => self.current = Some(current),
                Ok(SendEvent::FileResult { key, outcome }) => self.results.push((key, outcome)),
                Ok(SendEvent::Finished { cancelled, error }) => {
                    self.finished = Some((cancelled, error));
                    return Some(self.summary());
                }
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.finished = Some((false, Some("send thread ended unexpectedly".to_string())));
                    return Some(self.summary());
                }
            }
        }
        None
    }

    fn count(&self, matches: impl Fn(&FileOutcome) -> bool) -> usize {
        self.results.iter().filter(|(_, outcome)| matches(outcome)).count()
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.count(|outcome| matches!(outcome, FileOutcome::Ok)),
            self.count(|outcome| matches!(outcome, FileOutcome::Warning(_))),
            self.count(|outcome| matches!(outcome, FileOutcome::Failed(_))),
        )
    }

    pub fn title_chip(&self) -> String {
        format!(" ⇡ {}/{} → {} ", self.results.len(), self.total, self.receiver)
    }

    pub fn summary(&self) -> (StatusLevel, String) {
        let (ok, warnings, failed) = self.counts();
        let (sent, total, receiver) = (ok + warnings, self.total, &self.receiver);
        match &self.finished {
            Some((true, _)) => (
                StatusLevel::Warning,
                format!("Send cancelled, sent {sent} of {total} file(s) to {receiver}"),
            ),
            Some((false, Some(error))) => (StatusLevel::Error, format!("Sent {sent} of {total} file(s) to {receiver}: {error}")),
            _ if failed > 0 => {
                let mut listed: Vec<String> = self
                    .results
                    .iter()
                    .filter_map(|(key, outcome)| match outcome {
                        FileOutcome::Failed(reason) => Some(format!("{key} ({reason})")),
                        _ => None,
                    })
                    .take(MAX_LISTED_FAILURES)
                    .collect();
                if failed > MAX_LISTED_FAILURES {
                    listed.push("…".to_string());
                }
                (
                    StatusLevel::Error,
                    format!("Sent {sent} of {total} file(s) to {receiver}, failed: {}", listed.join("; ")),
                )
            }
            _ => {
                let count = if sent == total {
                    sent.to_string()
                } else {
                    format!("{sent} of {total}")
                };
                match warnings {
                    0 => (StatusLevel::Info, format!("Sent {count} file(s) to {receiver}")),
                    _ => (
                        StatusLevel::Warning,
                        format!("Sent {count} file(s) to {receiver}, {warnings} with warnings"),
                    ),
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct EchoJob {
    receiver: String,
    result: Option<Result<Duration, String>>,
    events: mpsc::Receiver<Result<Duration, String>>,
}

impl EchoJob {
    fn start(receiver: Receiver) -> Self {
        let (tx, rx) = mpsc::channel();
        let name = receiver.name.clone();
        thread::spawn(move || {
            let _ = tx.send(dimse::echo(&receiver).map_err(|e| format!("{e:#}")));
        });
        Self {
            receiver: name,
            result: None,
            events: rx,
        }
    }

    fn poll(&mut self) -> Option<(StatusLevel, String)> {
        if self.result.is_some() {
            return None;
        }
        self.result = match self.events.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("echo thread ended unexpectedly".to_string())),
        };
        let level = if matches!(self.result, Some(Ok(_))) {
            StatusLevel::Info
        } else {
            StatusLevel::Error
        };
        Some((level, self.text()))
    }

    fn text(&self) -> String {
        match &self.result {
            None => format!("{}: echo…", self.receiver),
            Some(Ok(elapsed)) => format!("{}: echo ok ({} ms)", self.receiver, elapsed.as_millis()),
            Some(Err(error)) => format!("{}: {error}", self.receiver),
        }
    }
}

/// Send-related state of the app: config location, the current or last job and the last echo.
#[derive(Debug, Default)]
pub struct SendState {
    pub paths: Option<ConfigPaths>,
    pub job: Option<SendJob>,
    echo: Option<EchoJob>,
}

impl SendState {
    pub fn is_sending(&self) -> bool {
        self.job.as_ref().is_some_and(SendJob::is_running)
    }

    /// Status messages of jobs that finished since the last call.
    pub fn poll(&mut self) -> Vec<(StatusLevel, String)> {
        let job = self.job.as_mut().and_then(SendJob::poll);
        let echo = self.echo.as_mut().and_then(EchoJob::poll);
        job.into_iter().chain(echo).collect()
    }

    pub fn title_chip(&self) -> Option<String> {
        self.job.as_ref().filter(|job| job.is_running()).map(SendJob::title_chip)
    }

    /// Popup with the receivers of the config file, the last used one preselected.
    pub fn popup(&self, scopes: Vec<Scope>) -> SendPopup {
        let (config, last_receiver) = match &self.paths {
            Some(paths) => (receivers::load(&paths.config), receivers::load_state(&paths.state).last_receiver),
            None => (ReceiverConfig::default(), None),
        };
        let mut popup = SendPopup::new(config, self.paths.as_ref(), last_receiver.as_deref(), scopes);
        if self.is_sending() {
            popup.view = View::Progress;
        }
        popup
    }

    /// Starts sending and remembers the receiver; returns a warning if the state file could not be written.
    pub fn start(&mut self, receiver: Receiver, data: DicomData, keys: Vec<String>) -> Option<String> {
        let warning = self.remember(&receiver);
        self.job = Some(SendJob::start(receiver, data, keys));
        warning
    }

    pub fn start_echo(&mut self, receiver: Receiver) -> Option<String> {
        let warning = self.remember(&receiver);
        self.echo = Some(EchoJob::start(receiver));
        warning
    }

    fn remember(&self, receiver: &Receiver) -> Option<String> {
        let paths = self.paths.as_ref()?;
        let state = State {
            last_receiver: Some(receiver.name.clone()),
        };
        receivers::save_state(&paths.state, &state).err().map(|e| format!("{e:#}"))
    }

    pub fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancel();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Pick,
    Progress,
}

#[derive(Debug, PartialEq)]
pub enum SendAction {
    None,
    Close,
    Send(Receiver, Vec<String>),
    Echo(Receiver),
    Cancel,
}

#[derive(Debug)]
pub struct SendPopup {
    receivers: Vec<Receiver>,
    errors: Vec<String>,
    config_path: Option<String>,
    selected: usize,
    scopes: Vec<Scope>,
    scope: usize,
    view: View,
    scroll: usize,
}

impl SendPopup {
    /// Preselects `last_receiver` (else the first) and the "selected node" scope if there is one (else the first).
    fn new(config: ReceiverConfig, paths: Option<&ConfigPaths>, last_receiver: Option<&str>, scopes: Vec<Scope>) -> Self {
        let selected = last_receiver
            .and_then(|name| config.receivers.iter().position(|receiver| receiver.name == name))
            .unwrap_or(0);
        let scope = scopes.iter().position(|scope| scope.kind == ScopeKind::SelectedNode).unwrap_or(0);
        Self {
            receivers: config.receivers,
            errors: config.errors,
            config_path: paths.map(|paths| paths.config.display().to_string()),
            selected,
            scopes,
            scope,
            view: View::Pick,
            scroll: 0,
        }
    }

    pub fn show_progress(&mut self) {
        self.view = View::Progress;
        self.scroll = 0;
    }

    fn selected_receiver(&self) -> Option<&Receiver> {
        self.receivers.get(self.selected)
    }

    pub fn handle_key_event(&mut self, key: KeyEvent, job: Option<&SendJob>) -> SendAction {
        match self.view {
            View::Pick => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SendAction::Close,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.selected = (self.selected + 1).min(self.receivers.len().saturating_sub(1));
                    SendAction::None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.selected = self.selected.saturating_sub(1);
                    SendAction::None
                }
                KeyCode::Tab if !self.scopes.is_empty() => {
                    self.scope = (self.scope + 1) % self.scopes.len();
                    SendAction::None
                }
                KeyCode::BackTab if !self.scopes.is_empty() => {
                    self.scope = (self.scope + self.scopes.len() - 1) % self.scopes.len();
                    SendAction::None
                }
                KeyCode::Enter => match (self.selected_receiver(), self.scopes.get(self.scope)) {
                    (Some(receiver), Some(scope)) => SendAction::Send(receiver.clone(), scope.keys.clone()),
                    _ => SendAction::None,
                },
                KeyCode::Char('t') => self
                    .selected_receiver()
                    .map_or(SendAction::None, |receiver| SendAction::Echo(receiver.clone())),
                KeyCode::Char('r') if job.is_some() => {
                    self.show_progress();
                    SendAction::None
                }
                _ => SendAction::None,
            },
            View::Progress => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => SendAction::Close,
                KeyCode::Char('x') if job.is_some_and(SendJob::is_running) => SendAction::Cancel,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.scroll += 1;
                    SendAction::None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.scroll = self.scroll.saturating_sub(1);
                    SendAction::None
                }
                _ => SendAction::None,
            },
        }
    }

    pub fn hints(&self, job: Option<&SendJob>) -> &'static [(&'static str, &'static str)] {
        match self.view {
            View::Pick if job.is_some() => &[
                ("enter", "send"),
                ("j/k", "receiver"),
                ("tab", "scope"),
                ("t", "echo"),
                ("r", "results"),
                ("esc", "close"),
            ],
            View::Pick => &[
                ("enter", "send"),
                ("j/k", "receiver"),
                ("tab", "scope"),
                ("t", "echo"),
                ("esc", "close"),
            ],
            View::Progress if job.is_some_and(SendJob::is_running) => &[("x", "cancel"), ("j/k", "scroll"), ("esc", "close")],
            View::Progress => &[("j/k", "scroll"), ("esc", "close")],
        }
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer, state: &SendState) {
        let job = state.job.as_ref();
        let (title, lines) = match (self.view, job) {
            (View::Progress, Some(job)) => (format!("Send to {}", job.receiver), self.progress_lines(job)),
            _ => ("Send".to_string(), self.pick_lines(state)),
        };
        let header_rows = match (self.view, job) {
            (View::Progress, Some(_)) => PROGRESS_HEADER_ROWS,
            _ => lines.len(),
        };
        let width = (area.width * 7 / 10).clamp(area.width.min(40), area.width);
        let height = (lines.len() as u16 + 2).min(area.height);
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
            .title(Line::from(theme::chip(title)))
            .title_bottom(Line::from(theme::key_hints(self.hints(job))).right_aligned());
        let inner = block.inner(popup_area);
        block.render(popup_area, buf);

        let header_rows = header_rows.min(lines.len());
        let [header_area, list_area] = Layout::vertical([Constraint::Length(header_rows as u16), Constraint::Fill(1)]).areas(inner);
        let mut lines = lines.into_iter();
        let header: Vec<Line> = lines.by_ref().take(header_rows).collect();
        for (row, line) in header.into_iter().enumerate() {
            let row_area = Rect {
                y: header_area.y + row as u16,
                height: 1,
                ..header_area
            };
            if row_area.y >= header_area.bottom() {
                break;
            }
            if let (View::Progress, Some(job), 0) = (self.view, job, row) {
                let done = job.results.len();
                let ratio = if job.total == 0 { 1.0 } else { done as f64 / job.total as f64 };
                LineGauge::default()
                    .ratio(ratio.clamp(0.0, 1.0))
                    .label(format!("{done}/{} ", job.total))
                    .filled_style(theme::accent())
                    .unfilled_style(theme::border())
                    .render(row_area, buf);
            } else {
                line.render(row_area, buf);
            }
        }
        let list: Vec<Line> = lines.collect();
        self.scroll = self.scroll.min(list.len().saturating_sub(usize::from(list_area.height)));
        Paragraph::new(list).scroll((self.scroll as u16, 0)).render(list_area, buf);
    }

    fn pick_lines(&self, state: &SendState) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(Span::styled("Receivers", theme::muted()))];
        if self.receivers.is_empty() {
            let text = match &self.config_path {
                Some(path) => format!("  No receivers configured (edit {path})"),
                None => "  No receivers configured (no config location: set DCMTAGGER_CONFIG or HOME)".to_string(),
            };
            lines.push(Line::from(Span::styled(text, Style::default().fg(theme::FG))));
        }
        let name_width = self
            .receivers
            .iter()
            .map(|receiver| receiver.name.chars().count())
            .max()
            .unwrap_or(0);
        for (index, receiver) in self.receivers.iter().enumerate() {
            let selected = index == self.selected;
            let marker = if selected { "▸ " } else { "  " };
            let name_style = if selected {
                theme::accent().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::FG)
            };
            lines.push(Line::from(vec![
                Span::styled(marker, theme::accent()),
                Span::styled(format!("{:name_width$}  ", receiver.name), name_style),
                Span::styled(format!("{}@{}:{}", receiver.ae_title, receiver.host, receiver.port), theme::muted()),
            ]));
        }
        lines.push(Line::default());
        match self.scopes.get(self.scope) {
            Some(scope) => {
                let count = scope.keys.len();
                lines.push(Line::from(vec![
                    Span::styled("Scope      ", theme::muted()),
                    Span::styled(
                        format!("‹ {} ({count} file{}) ›", scope.kind.label(), if count == 1 { "" } else { "s" }),
                        theme::accent().add_modifier(Modifier::BOLD),
                    ),
                ]));
                if scope.unsaved > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("{} of {count} file(s) have unsaved edits, the edited version is sent", scope.unsaved),
                        Style::default().fg(theme::ORANGE),
                    )));
                }
            }
            None => lines.push(Line::from(Span::styled("No files to send", theme::muted()))),
        }
        if let Some(echo) = &state.echo {
            let style = match echo.result {
                Some(Err(_)) => Style::default().fg(theme::RED),
                _ => Style::default().fg(theme::FG),
            };
            lines.push(Line::from(Span::styled(echo.text(), style)));
        }
        if let Some(job) = state.job.as_ref().filter(|job| !job.is_running()) {
            let (level, text) = job.summary();
            lines.push(Line::from(Span::styled(format!("Last send: {text}"), level.style())));
        }
        for error in &self.errors {
            lines.push(Line::from(Span::styled(error.clone(), Style::default().fg(theme::RED))));
        }
        lines
    }

    fn progress_lines(&self, job: &SendJob) -> Vec<Line<'static>> {
        let (ok, warnings, failed) = job.counts();
        let status = match (&job.finished, &job.current) {
            (Some(_), _) => {
                let (level, text) = job.summary();
                Span::styled(text, level.style())
            }
            (None, Some(current)) => Span::styled(format!("Sending {current}"), Style::default().fg(theme::FG)),
            (None, None) => Span::styled("Connecting…", Style::default().fg(theme::FG)),
        };
        let mut lines = vec![
            Line::default(),
            Line::from(status),
            Line::from(vec![
                Span::styled(format!("ok {ok}"), Style::default().fg(theme::VALUE)),
                Span::styled(" · ", theme::muted()),
                Span::styled(format!("warnings {warnings}"), Style::default().fg(theme::YELLOW)),
                Span::styled(" · ", theme::muted()),
                Span::styled(format!("failed {failed}"), Style::default().fg(theme::RED)),
            ]),
        ];
        for (key, outcome) in &job.results {
            let (label, reason, color) = match outcome {
                FileOutcome::Ok => continue,
                FileOutcome::Warning(reason) => ("warning ", reason, theme::YELLOW),
                FileOutcome::Failed(reason) => ("failed  ", reason, theme::RED),
            };
            lines.push(Line::from(vec![
                Span::styled(label, Style::default().fg(color)),
                Span::styled(format!("{key}  "), Style::default().fg(theme::FG)),
                Span::styled(reason.clone(), theme::muted()),
            ]));
        }
        lines
    }
}

const PROGRESS_HEADER_ROWS: usize = 3;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::receivers::TlsMode;
    use ratatui::crossterm::event::KeyModifiers;

    pub fn receiver(name: &str) -> Receiver {
        Receiver {
            name: name.to_string(),
            ae_title: name.to_uppercase(),
            host: "127.0.0.1".to_string(),
            port: 104,
            calling_ae_title: None,
            timeout_secs: None,
            max_pdu: None,
            tls: TlsMode::Off,
            ca: None,
            cert: None,
            key: None,
            server_name: None,
        }
    }

    /// A job fed by the returned sender instead of a worker thread.
    pub fn fake_job(receiver: &str, total: usize) -> (SendJob, mpsc::Sender<SendEvent>, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        (SendJob::new(receiver, total, cancel.clone(), rx), tx, cancel)
    }

    fn press(popup: &mut SendPopup, code: KeyCode, job: Option<&SendJob>) -> SendAction {
        popup.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), job)
    }

    fn config(names: &[&str]) -> ReceiverConfig {
        ReceiverConfig {
            receivers: names.iter().map(|name| receiver(name)).collect(),
            errors: Vec::new(),
        }
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn set(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|key| key.to_string()).collect()
    }

    fn file_result(key: &str, outcome: FileOutcome) -> SendEvent {
        SendEvent::FileResult {
            key: key.to_string(),
            outcome,
        }
    }

    fn finished() -> SendEvent {
        SendEvent::Finished {
            cancelled: false,
            error: None,
        }
    }

    #[test]
    fn scopes_skip_empty_and_duplicate_selections() {
        let all = ["a", "b", "c"];
        let scopes = scopes(Some("a"), set(&["a"]), &BTreeSet::new(), all.into_iter());
        let kinds: Vec<ScopeKind> = scopes.iter().map(|scope| scope.kind).collect();
        assert_eq!(kinds, [ScopeKind::SelectedFile, ScopeKind::All]);

        let scopes = super::scopes(None, set(&["b", "c"]), &set(&["c"]), all.into_iter());
        assert_eq!(
            scopes,
            [
                Scope {
                    kind: ScopeKind::SelectedNode,
                    keys: keys(&["b", "c"]),
                    unsaved: 1
                },
                Scope {
                    kind: ScopeKind::Modified,
                    keys: keys(&["c"]),
                    unsaved: 1
                },
                Scope {
                    kind: ScopeKind::All,
                    keys: keys(&all),
                    unsaved: 1
                },
            ]
        );
    }

    #[test]
    fn single_enter_sends_to_the_last_receiver_with_the_default_scope() {
        let scopes = scopes(Some("a"), set(&["a", "b"]), &BTreeSet::new(), ["a", "b", "c"].into_iter());
        let mut popup = SendPopup::new(config(&["one", "two", "three"]), None, Some("two"), scopes);
        assert_eq!(
            press(&mut popup, KeyCode::Enter, None),
            SendAction::Send(receiver("two"), keys(&["a", "b"]))
        );
    }

    #[test]
    fn first_receiver_and_scope_without_state_or_node_scope() {
        let scopes = scopes(Some("a"), set(&["a"]), &BTreeSet::new(), ["a", "b"].into_iter());
        let mut popup = SendPopup::new(config(&["one", "two"]), None, Some("gone"), scopes);
        assert_eq!(
            press(&mut popup, KeyCode::Enter, None),
            SendAction::Send(receiver("one"), keys(&["a"]))
        );
    }

    #[test]
    fn keys_select_receiver_and_cycle_scopes() {
        let scopes = scopes(Some("a"), set(&["a", "b"]), &set(&["b"]), ["a", "b", "c"].into_iter());
        let mut popup = SendPopup::new(config(&["one", "two"]), None, None, scopes);
        press(&mut popup, KeyCode::Char('j'), None);
        press(&mut popup, KeyCode::Char('j'), None);
        press(&mut popup, KeyCode::Tab, None);
        press(&mut popup, KeyCode::Tab, None);
        assert_eq!(
            press(&mut popup, KeyCode::Enter, None),
            SendAction::Send(receiver("two"), keys(&["a", "b", "c"]))
        );
        press(&mut popup, KeyCode::BackTab, None);
        press(&mut popup, KeyCode::Char('k'), None);
        assert_eq!(
            press(&mut popup, KeyCode::Enter, None),
            SendAction::Send(receiver("one"), keys(&["b"]))
        );
        assert_eq!(press(&mut popup, KeyCode::Char('t'), None), SendAction::Echo(receiver("one")));
        assert_eq!(press(&mut popup, KeyCode::Esc, None), SendAction::Close);
    }

    #[test]
    fn enter_without_receivers_does_nothing() {
        let mut popup = SendPopup::new(
            ReceiverConfig::default(),
            None,
            None,
            scopes(Some("a"), set(&[]), &BTreeSet::new(), ["a"].into_iter()),
        );
        assert_eq!(press(&mut popup, KeyCode::Enter, None), SendAction::None);
        assert_eq!(press(&mut popup, KeyCode::Char('t'), None), SendAction::None);
    }

    #[test]
    fn job_collects_results_and_summarizes() {
        let (mut job, tx, _) = fake_job("PACS", 3);
        assert_eq!(job.title_chip(), " ⇡ 0/3 → PACS ");
        tx.send(file_result("a", FileOutcome::Ok)).unwrap();
        tx.send(file_result("b", FileOutcome::Warning("0xB000".to_string()))).unwrap();
        assert_eq!(job.poll(), None);
        assert_eq!(job.title_chip(), " ⇡ 2/3 → PACS ");
        tx.send(file_result("c", FileOutcome::Failed("0xA700 out of resources".to_string())))
            .unwrap();
        tx.send(finished()).unwrap();
        assert_eq!(
            job.poll(),
            Some((
                StatusLevel::Error,
                "Sent 2 of 3 file(s) to PACS, failed: c (0xA700 out of resources)".to_string()
            ))
        );
        assert!(!job.is_running());
    }

    #[test]
    fn summaries_for_ok_warnings_cancel_and_errors() {
        let (mut job, tx, _) = fake_job("PACS", 1);
        tx.send(file_result("a", FileOutcome::Ok)).unwrap();
        tx.send(finished()).unwrap();
        assert_eq!(job.poll(), Some((StatusLevel::Info, "Sent 1 file(s) to PACS".to_string())));

        let (mut job, tx, _) = fake_job("PACS", 1);
        tx.send(file_result("a", FileOutcome::Warning("w".to_string()))).unwrap();
        tx.send(finished()).unwrap();
        assert_eq!(
            job.poll(),
            Some((StatusLevel::Warning, "Sent 1 file(s) to PACS, 1 with warnings".to_string()))
        );

        let (mut job, tx, _) = fake_job("PACS", 2);
        tx.send(SendEvent::Finished {
            cancelled: true,
            error: None,
        })
        .unwrap();
        assert_eq!(
            job.poll(),
            Some((StatusLevel::Warning, "Send cancelled, sent 0 of 2 file(s) to PACS".to_string()))
        );

        let (mut job, tx, _) = fake_job("PACS", 2);
        tx.send(SendEvent::Finished {
            cancelled: false,
            error: Some("could not connect to server".to_string()),
        })
        .unwrap();
        assert_eq!(
            job.poll(),
            Some((
                StatusLevel::Error,
                "Sent 0 of 2 file(s) to PACS: could not connect to server".to_string()
            ))
        );

        let (mut job, tx, _) = fake_job("PACS", 5);
        for key in ["a", "b", "c", "d"] {
            tx.send(file_result(key, FileOutcome::Failed("x".to_string()))).unwrap();
        }
        drop(tx);
        let (level, text) = job.poll().unwrap();
        assert_eq!(level, StatusLevel::Error);
        assert_eq!(text, "Sent 0 of 5 file(s) to PACS: send thread ended unexpectedly");
        job.finished = Some((false, None));
        assert_eq!(job.summary().1, "Sent 0 of 5 file(s) to PACS, failed: a (x); b (x); c (x); …");
    }

    #[test]
    fn progress_view_cancels_only_while_running() {
        let (mut job, tx, cancel) = fake_job("PACS", 2);
        let mut popup = SendPopup::new(config(&["PACS"]), None, None, Vec::new());
        popup.show_progress();
        assert_eq!(press(&mut popup, KeyCode::Char('x'), Some(&job)), SendAction::Cancel);
        let mut state = SendState {
            job: Some(job),
            ..Default::default()
        };
        state.cancel();
        assert!(cancel.load(Ordering::Relaxed));
        tx.send(finished()).unwrap();
        state.poll();
        job = state.job.take().unwrap();
        assert_eq!(press(&mut popup, KeyCode::Char('x'), Some(&job)), SendAction::None);
        assert_eq!(press(&mut popup, KeyCode::Esc, Some(&job)), SendAction::Close);
    }

    fn render_text(popup: &mut SendPopup, state: &SendState) -> String {
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        popup.render(area, &mut buf, state);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn pick_view_shows_receivers_scope_note_and_errors() {
        let mut config = config(&["Orthanc", "PACS"]);
        config.errors.push("config.toml: receiver 'TLS': TLS not supported yet".to_string());
        let scopes = scopes(None, set(&["a", "b"]), &set(&["b"]), ["a", "b"].into_iter());
        let mut popup = SendPopup::new(config, None, Some("PACS"), scopes);
        let text = render_text(&mut popup, &SendState::default());
        assert!(text.contains("  Orthanc  ORTHANC@127.0.0.1:104"), "{text}");
        assert!(text.contains("▸ PACS     PACS@127.0.0.1:104"), "{text}");
        assert!(text.contains("‹ Selected node (2 files) ›"), "{text}");
        assert!(
            text.contains("1 of 2 file(s) have unsaved edits, the edited version is sent"),
            "{text}"
        );
        assert!(text.contains("TLS not supported yet"), "{text}");
    }

    #[test]
    fn pick_view_without_receivers_points_to_the_config_file() {
        let paths = ConfigPaths::for_config("cfg/config.toml".into());
        let mut popup = SendPopup::new(ReceiverConfig::default(), Some(&paths), None, Vec::new());
        let text = render_text(&mut popup, &SendState::default());
        assert!(text.contains("No receivers configured (edit cfg/config.toml)"), "{text}");
    }

    #[test]
    fn progress_view_shows_counts_and_failures() {
        let (mut job, tx, _) = fake_job("PACS", 4);
        tx.send(SendEvent::Progress {
            done: 0,
            total: 4,
            current: "a".to_string(),
        })
        .unwrap();
        tx.send(file_result("a", FileOutcome::Ok)).unwrap();
        tx.send(file_result("b", FileOutcome::Failed("0xA700 out of resources".to_string())))
            .unwrap();
        tx.send(SendEvent::Progress {
            done: 2,
            total: 4,
            current: "c".to_string(),
        })
        .unwrap();
        job.poll();
        let state = SendState {
            job: Some(job),
            ..Default::default()
        };
        let mut popup = SendPopup::new(config(&["PACS"]), None, None, Vec::new());
        popup.show_progress();
        let text = render_text(&mut popup, &state);
        assert!(text.contains("Send to PACS"), "{text}");
        assert!(text.contains("2/4"), "{text}");
        assert!(text.contains("Sending c"), "{text}");
        assert!(text.contains("ok 1 · warnings 0 · failed 1"), "{text}");
        assert!(text.contains("failed  b  0xA700 out of resources"), "{text}");
        assert!(text.contains("x cancel"), "{text}");
    }
}
