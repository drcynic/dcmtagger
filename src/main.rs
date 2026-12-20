mod app;
mod app_cmd;
mod dicom;
mod help;
mod kitty_image;
mod status;
mod tag_edit;
mod theme;
mod tree_widget;

use app::{App, AppParameter};
use clap::Parser;
use ratatui::crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
};
use std::io;

fn main() -> anyhow::Result<()> {
    let args = AppParameter::parse();
    let mut terminal = ratatui::init();
    enable_bracketed_paste();
    let app_result = App::new(args).and_then(|mut app| Ok(app.run(&mut terminal)?));
    disable_bracketed_paste();
    ratatui::restore();
    app_result.map_err(|e| e.context("app error"))
}

fn enable_bracketed_paste() {
    // Must run after ratatui::init() so this hook wraps ratatui's restoring hook.
    let ratatui_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        disable_bracketed_paste();
        ratatui_hook(info);
    }));
    let _ = execute!(io::stdout(), EnableBracketedPaste);
}

fn disable_bracketed_paste() {
    let _ = execute!(io::stdout(), DisableBracketedPaste);
}
