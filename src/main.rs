mod anonymize_dialog;
mod app;
mod app_cmd;
mod deid;
#[rustfmt::skip]
mod deid_table;
mod dicom;
mod diff;
mod dimse;
mod file_open;
mod help;
mod kitty_image;
mod modifications_view;
mod modified_marks;
mod move_files;
mod multi_edit;
mod person_name;
mod pixel_codec;
mod receiver_form;
mod receivers;
mod send_popup;
mod status;
mod tag_add;
mod tag_edit;
mod tag_keywords;
mod tag_search;
mod theme;
mod thumbnails;
mod tree_widget;
mod uid;

use app::{App, AppParameter};
use clap::Parser;
use dicom::DicomData;
use ratatui::crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
};
use receivers::ConfigPaths;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

fn main() -> anyhow::Result<()> {
    let args = AppParameter::parse();
    let dicom_data = load_with_progress(Path::new(&args.input_path))?;
    let mut terminal = ratatui::init();
    enable_bracketed_paste();
    let app_result = App::new(args, dicom_data)
        .with_config_paths(ConfigPaths::from_env())
        .run(&mut terminal);
    disable_bracketed_paste();
    ratatui::restore();
    app_result.map_err(|e| anyhow::Error::from(e).context("app error"))
}

/// Loads `path`, printing the progress to stderr if it is a terminal.
fn load_with_progress(path: &Path) -> anyhow::Result<DicomData> {
    if !io::stderr().is_terminal() {
        return DicomData::load(path, None);
    }
    let last_print: Mutex<Option<Instant>> = Mutex::new(None);
    let progress = |done: usize, total: usize| {
        let Ok(mut last_print) = last_print.lock() else { return };
        if last_print.is_none_or(|last| last.elapsed() >= PROGRESS_INTERVAL) {
            *last_print = Some(Instant::now());
            let mut stderr = io::stderr().lock();
            let _ = write!(stderr, "\rLoading {done}/{total} files…");
            let _ = stderr.flush();
        }
    };
    let result = DicomData::load(path, Some(&progress));
    if last_print.lock().is_ok_and(|last| last.is_some()) {
        eprint!("\r\x1b[2K");
    }
    result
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
