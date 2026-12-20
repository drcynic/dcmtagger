use ratatui::style::{Color, Style};

use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLevel {
    Debug,
    Info,
    Warning,
    Error,
}

impl StatusLevel {
    pub fn style(self) -> Style {
        let color: Color = match self {
            StatusLevel::Debug => theme::MUTED,
            StatusLevel::Info => theme::FG,
            StatusLevel::Warning => theme::YELLOW,
            StatusLevel::Error => theme::RED,
        };
        Style::default().fg(color)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    pub level: StatusLevel,
    pub text: String,
}

/// Status messages for the footer. Debug messages are only shown in debug mode and never hide
/// a non-debug message set earlier, so the last relevant message is kept separately.
#[derive(Debug, Default)]
pub struct StatusLine {
    latest: Option<StatusMessage>,
    latest_relevant: Option<StatusMessage>,
}

impl StatusLine {
    pub fn set(&mut self, level: StatusLevel, text: impl Into<String>) {
        let message = StatusMessage { level, text: text.into() };
        if level != StatusLevel::Debug {
            self.latest_relevant = Some(message.clone());
        }
        self.latest = Some(message);
    }

    pub fn clear(&mut self) {
        self.latest = None;
        self.latest_relevant = None;
    }

    pub fn visible(&self, show_debug: bool) -> Option<&StatusMessage> {
        if show_debug {
            self.latest.as_ref()
        } else {
            self.latest_relevant.as_ref()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_message_is_visible_only_in_debug_mode() {
        let mut status = StatusLine::default();
        status.set(StatusLevel::Info, "Saved 1 file(s)");
        status.set(StatusLevel::Debug, "down");

        assert_eq!(status.visible(false).map(|m| m.text.as_str()), Some("Saved 1 file(s)"));
        assert_eq!(status.visible(true).map(|m| m.text.as_str()), Some("down"));
    }

    #[test]
    fn clear_removes_all_messages() {
        let mut status = StatusLine::default();
        status.set(StatusLevel::Error, "failed");
        status.clear();

        assert_eq!(status.visible(true), None);
        assert_eq!(status.visible(false), None);
    }
}
