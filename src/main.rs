mod app;
mod app_cmd;
mod dicom;
mod help;
mod kitty_image;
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
    let _ = execute!(io::stdout(), EnableBracketedPaste);
    let app_result = App::new(args).and_then(|mut app| Ok(app.run(&mut terminal)?));
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    app_result.map_err(|e| e.context("app error"))
}
