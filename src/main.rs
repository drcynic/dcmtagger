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

fn main() -> anyhow::Result<()> {
    let args = AppParameter::parse();
    let mut terminal = ratatui::init();
    let app_result = App::new(args)?.run(&mut terminal);
    ratatui::restore();
    match app_result {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow::format_err!("app error: {e}")),
    }
}
