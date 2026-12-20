use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Debug;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use dicom_dictionary_std::tags;
use dicom_object::{FileDicomObject, InMemDicomObject};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    DefaultTerminal, Frame,
    buffer::Buffer,
    layout::{Constraint, Flex, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Padding, Paragraph, StatefulWidget, Widget, Wrap},
};
use ratatui_textarea::{Input, TextArea};

use crate::anonymize_dialog::{self, AnonymizeDialog};
use crate::app_cmd::{AppCmd, BatchEditCmd, ElementChange};
use crate::deid;
use crate::dicom::{self, DicomData, ElementOp, ElementPath, SeqStep, TagSource};
use crate::diff::{self, FileDiff};
use crate::help::HelpOverlay;
use crate::modifications_view::{JumpTarget, ModificationsView, ViewAction};
use crate::modified_marks::{self, Modifications};
use crate::move_files::{self, MoveKind};

use crate::kitty_image::{
    self, DecodedImage, FrameCache, ImageKey, ImageTransport, ImageView, KittyImage, MAX_ZOOM, PixelSource, Placement, UploadBuffers,
    UploadStats, Window,
};
use crate::multi_edit::{self, MultiEdit};
use crate::receivers::ConfigPaths;
use crate::send_popup::{self, SendAction, SendPopup, SendState};
use crate::status::{StatusLevel, StatusLine};
use crate::tag_add::{self, TagAdd};
use crate::tag_edit::{self, EditContext, TagEdit};
use crate::theme;
use crate::thumbnails::{self, GridSeries, GridTarget, Thumbnails};
use crate::tree_widget::{self, SearchDirection};

#[derive(Clone, Debug, Parser)]
#[clap(name = "DICOM Tagger", version = format!("v{}", env!("CARGO_PKG_VERSION")))]
#[clap(about = "Copyright (c) 2026 Daniel Szymanski")]
pub struct AppParameter {
    #[clap(value_parser)]
    pub input_path: String,

    #[clap(default_value_t = false, long, short, help = "Enable debug mode")]
    pub debug: bool,

    #[clap(long, value_enum, default_value_t = ImageTransport::Auto, value_name = "MODE", help = "Image upload: zlib-compressed (auto) or direct")]
    pub image_transport: ImageTransport,
}

#[derive(Debug, Default)]
enum Mode {
    #[default]
    Browse,
    Help(HelpOverlay),
    Search,
    Edit(Box<TagEdit>),
    AddElement(Box<TagAdd>),
    MultiEdit(Box<MultiEdit>),
    Image,
    Send(Box<SendPopup>),
    Anonymize(Box<AnonymizeDialog>),
    Modifications(Box<ModificationsView>),
}

/// The element the open edit popup writes; `adding` if it does not exist yet.
#[derive(Debug)]
struct EditTarget {
    path: ElementPath,
    adding: bool,
    /// Scopes of the edit popup's Scope row ("This file" first), empty without wider scopes.
    scopes: Vec<multi_edit::ScopeOption>,
}

/// The dataset or sequence item the open add popup adds an element to.
#[derive(Debug)]
struct AddContainer {
    filename: Arc<str>,
    parents: Vec<SeqStep>,
}

const ZOOM_STEP: f64 = 1.25;
const PAN_STEP_FRACTION: f64 = 0.1;
const WINDOW_STEP_FRACTION: f64 = 0.04;
const COLOR_WINDOW_INFO: &str = "W/L not available for color images";
const IDLE_POLL_TIMEOUT: Duration = Duration::from_millis(100);
const MODIFICATIONS_BUDGET: Duration = Duration::from_millis(5);
const OUTDATED_TREE: &str = "tree is out of date, press the key of the sort order to rebuild it";

/// E.g. `file.dcm › RequestAttributesSequence[1]`.
fn container_label(filename: &str, parents: &[SeqStep]) -> String {
    if parents.is_empty() {
        filename.to_string()
    } else {
        format!("{filename} › {}", dicom::parents_label(parents))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
enum SortOrder {
    #[default]
    Filename,
    Tag,
    TagWithDiffs,
    Study {
        all_levels: bool,
    },
}

impl SortOrder {
    /// In the order the background prebuild builds them.
    const ALL: [SortOrder; 5] = [
        SortOrder::Filename,
        SortOrder::Study { all_levels: false },
        SortOrder::Tag,
        SortOrder::TagWithDiffs,
        SortOrder::Study { all_levels: true },
    ];

    fn has_file_subtrees(self) -> bool {
        matches!(self, SortOrder::Filename | SortOrder::Study { .. })
    }

    fn is_tag_sorted(self) -> bool {
        matches!(self, SortOrder::Tag | SortOrder::TagWithDiffs)
    }

    /// Builds the tree of this order; its open nodes become the state `TreeWidget::reset_view` returns to.
    fn build_tree(self, dicom_data: &DicomData) -> tree_widget::TreeWidget {
        let mut tree = match self {
            SortOrder::Filename => dicom_data.tree_sorted_by_filename(),
            SortOrder::Tag => dicom_data.tree_sorted_by_tag(0),
            SortOrder::TagWithDiffs => dicom_data.tree_sorted_by_tag(1),
            SortOrder::Study { all_levels } => dicom_data.tree_sorted_by_study(!all_levels),
        };
        tree.mark_initial_state();
        tree
    }
}

#[derive(Debug)]
struct PrebuiltTree {
    generation: u64,
    order: SortOrder,
    tree: tree_widget::TreeWidget,
}

/// Builds trees of sort orders in background threads. Every data change increments `generation`; results of an older
/// generation are discarded, and a running build stops before its next tree.
#[derive(Debug, Default)]
struct Prebuild {
    enabled: bool,
    generation: Arc<AtomicU64>,
    /// Orders already being built (or delivered) for `requested_generation`.
    requested: HashSet<SortOrder>,
    requested_generation: u64,
    channel: Option<(mpsc::Sender<PrebuiltTree>, mpsc::Receiver<PrebuiltTree>)>,
}

impl Prebuild {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn start(&mut self, dicom_data: &DicomData, orders: Vec<SortOrder>) {
        if !self.enabled {
            return;
        }
        let generation = self.generation();
        if self.requested_generation != generation {
            self.requested.clear();
            self.requested_generation = generation;
        }
        let orders: Vec<_> = orders.into_iter().filter(|&order| self.requested.insert(order)).collect();
        if orders.is_empty() {
            return;
        }
        let sender = self.channel.get_or_insert_with(mpsc::channel).0.clone();
        let current_generation = self.generation.clone();
        let dicom_data = dicom_data.clone();
        thread::spawn(move || {
            for order in orders {
                if current_generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                let mut tree = order.build_tree(&dicom_data);
                tree.build_search_index();
                if sender.send(PrebuiltTree { generation, order, tree }).is_err() {
                    return;
                }
            }
        });
    }

    fn try_receive(&self) -> Option<PrebuiltTree> {
        self.channel.as_ref()?.1.try_recv().ok()
    }
}

/// Whole dataset (with pixel data) of the file of the shown image and its decoded frames.
#[derive(Debug)]
struct ImageDataset {
    file: String,
    dataset: FileDicomObject<InMemDicomObject>,
    frames: FrameCache,
}

impl ImageDataset {
    fn source(&self) -> PixelSource<'_> {
        PixelSource::file(&self.dataset, Some(&self.frames))
    }
}

/// Large trees take a noticeable time to free.
fn drop_in_background<T: Send + 'static>(value: T) {
    thread::spawn(move || drop(value));
}

/// Position of a node below the node of its file, valid across trees that contain the same file subtree.
#[derive(Debug, Clone, PartialEq)]
struct FileAnchor {
    filename: Arc<str>,
    path: Vec<usize>,
}

const BROWSE_HINTS: [(&str, &str); 13] = [
    ("j/k", "move"),
    ("h/l", "fold"),
    ("/", "search"),
    ("n/N", "next/prev"),
    ("i", "edit"),
    ("x", "cut"),
    ("1-4", "sort"),
    ("u/r", "undo/redo"),
    ("w", "save"),
    ("s", "send"),
    ("I", "image"),
    ("?", "help"),
    ("Q", "quit"),
];

fn files_text(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

/// File keys rather than node ids, because trees get rebuilt.
#[derive(Debug)]
struct MoveMark {
    files: Vec<String>,
    label: String,
}

const MAX_MOVE_LABEL_CHARS: usize = 40;

/// Nodes collected with `v`/`V` for `x`; node ids, so it is cleared whenever the active tree is replaced.
#[derive(Debug, Default)]
struct VisualSelection {
    nodes: BTreeSet<tree_widget::Id>,
    block_anchor: Option<tree_widget::Id>,
}

impl VisualSelection {
    fn is_active(&self) -> bool {
        !self.nodes.is_empty() || self.block_anchor.is_some()
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.block_anchor = None;
    }
}

/// Identity of a node above the file nodes across rebuilds: in sort order 4 the patient, study or series it stands
/// for (merged compact nodes count as their lowest level), elsewhere its first file and depth.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum HierarchyKey {
    Patient(Option<dicom::PatientKey>),
    Study(Option<String>),
    Series(Option<String>),
    Other { first_file: Arc<str>, depth: usize },
}

#[derive(Debug)]
struct SavedFileState {
    dataset: Arc<FileDicomObject<InMemDicomObject>>,
    tail_filter: Option<Arc<deid::TailFilter>>,
}

/// The element node at `path` in the file subtree of `file_id`.
fn element_node_below(tree: &tree_widget::TreeWidget, file_id: tree_widget::Id, path: &ElementPath) -> Option<tree_widget::Id> {
    let mut stack = vec![file_id];
    while let Some(id) = stack.pop() {
        let node = &tree.nodes[id];
        if node
            .source
            .as_ref()
            .is_some_and(|source| source.tag == path.tag && source.filename == path.filename)
            && modified_marks::element_path(tree, id).as_ref() == Some(path)
        {
            return Some(id);
        }
        stack.extend(&node.children);
    }
    None
}

/// The "Item n" node (or else the sequence node) that contains `path`, for nested paths.
fn container_node_below(tree: &tree_widget::TreeWidget, file_id: tree_widget::Id, path: &ElementPath) -> Option<tree_widget::Id> {
    let (step, parents) = path.parents.split_last()?;
    let sequence = ElementPath {
        filename: path.filename.clone(),
        parents: parents.to_vec(),
        tag: step.tag,
    };
    let Some(sequence_id) = element_node_below(tree, file_id, &sequence) else {
        return container_node_below(tree, file_id, &sequence);
    };
    let item = tree.nodes[sequence_id]
        .children
        .get(step.item)
        .copied()
        .filter(|&child| tree.nodes[child].source.is_none());
    Some(item.unwrap_or(sequence_id))
}

/// The first node (in build order) whose source matches; tag-sorted trees have no file nodes to start from.
fn tag_sorted_node(tree: &tree_widget::TreeWidget, matches: impl Fn(&TagSource) -> bool) -> Option<tree_widget::Id> {
    tree.nodes
        .iter()
        .find(|(_, node)| node.source.as_ref().is_some_and(&matches))
        .map(|(id, _)| id)
}

/// Differences of the modified file `file` from its saved state.
fn file_diff(saved_states: &HashMap<String, SavedFileState>, data: &DicomData, file: &str) -> FileDiff {
    let (Some(saved), Some(current)) = (saved_states.get(file), data.shared_dataset(file)) else {
        return FileDiff::no_saved_state();
    };
    let tail_filtered = !diff::same_tail(saved.tail_filter.as_ref(), data.tail_filter(file));
    if Arc::ptr_eq(&saved.dataset, current) {
        return FileDiff {
            tail_filtered,
            ..Default::default()
        };
    }
    diff::diff_file(file, &saved.dataset, current, tail_filtered)
}

/// Selection and open nodes of a tree, restorable in a rebuilt tree.
#[derive(Debug, Default)]
struct TreeState {
    selected: Option<FileAnchor>,
    selected_path: Option<Vec<usize>>,
    open: Vec<FileAnchor>,
    hierarchy: HierarchyState,
}

/// Open state of the nodes above the file nodes and the selected one among them.
#[derive(Debug, Default)]
pub struct HierarchyState {
    open: HashMap<HierarchyKey, bool>,
    selected: Option<HierarchyKey>,
}

/// What the image panel shows for a node: one image, or a thumbnail grid for a node with several series.
#[derive(Debug, Clone, PartialEq)]
enum Preview {
    Single(ImageKey),
    Grid(Arc<GridTarget>),
}

/// The preview chosen for a node of a tree at a data generation (`App::node_preview`).
#[derive(Debug)]
struct NodeImage {
    tree: u64,
    generation: u64,
    node: tree_widget::Id,
    preview: Option<Preview>,
}

/// Grid state of the selected node with several series.
#[derive(Debug, Default)]
struct GridView {
    /// Tree serial and node the cursor and `since` belong to.
    node: Option<(u64, tree_widget::Id)>,
    since: Option<Instant>,
    /// Index of the series under the cursor (image mode), also selecting the page.
    cursor: usize,
    layout: kitty_image::GridLayout,
    /// Thumbnails are only read once the selection stayed on a grid this long.
    debounce: Duration,
}

const GRID_DEBOUNCE: Duration = Duration::from_millis(150);
const GRID_KEY_INFO: &str = "Select a series with Enter";

#[derive(Debug, PartialEq)]
enum ImageAction {
    Keep,
    Load(ImageKey),
    Clear,
}

/// What a user-adjusted window applies to: all files of a series, or only the file if it has no SeriesInstanceUID.
#[derive(Debug, Clone, PartialEq)]
enum WindowScope {
    Series(String),
    File(String),
}

fn window_scope(dataset: &InMemDicomObject, file: &str) -> WindowScope {
    dicom::trimmed_string(dataset, tags::SERIES_INSTANCE_UID).map_or_else(|| WindowScope::File(file.to_string()), WindowScope::Series)
}

fn format_window_value(value: f64) -> String {
    if (value - value.round()).abs() < 0.005 {
        format!("{value:.0}")
    } else {
        format!("{value:.2}").trim_end_matches('0').to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CineTick {
    frames: u64,
    last_frame: Instant,
    timeout: Duration,
}

/// Frames due since `last_frame` at `fps` and the time until the next one. When decoding and uploading is slower
/// than the rate, the overdue frames are skipped at once instead of being shown one by one later.
fn cine_tick(last_frame: Instant, now: Instant, fps: u32) -> CineTick {
    let interval = Duration::from_secs(1) / fps.max(1);
    let elapsed = now.saturating_duration_since(last_frame);
    let frames = (elapsed.as_nanos() / interval.as_nanos()) as u64;
    let last_frame = last_frame + interval * frames.min(u64::from(u32::MAX)) as u32;
    CineTick {
        frames,
        last_frame,
        timeout: interval.saturating_sub(now.saturating_duration_since(last_frame)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CineRate(usize);

impl CineRate {
    const FPS: [u32; 10] = [1, 2, 5, 10, 15, 20, 25, 30, 40, 60];

    fn fps(self) -> u32 {
        Self::FPS[self.0.min(Self::FPS.len() - 1)]
    }

    fn step(self, delta: isize) -> Self {
        Self(self.0.saturating_add_signed(delta).min(Self::FPS.len() - 1))
    }
}

impl Default for CineRate {
    fn default() -> Self {
        Self(3)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Playback {
    last_frame: Instant,
}

/// Frame rate actually shown during playback, from the times the frames were uploaded.
#[derive(Debug, Default)]
struct FpsMeter {
    shown: VecDeque<Instant>,
}

impl FpsMeter {
    const WINDOW: Duration = Duration::from_secs(1);

    fn record(&mut self, now: Instant) {
        self.shown.push_back(now);
        while self
            .shown
            .front()
            .is_some_and(|&first| now.saturating_duration_since(first) > Self::WINDOW)
        {
            self.shown.pop_front();
        }
    }

    /// Mean rate over the frames of the last second; `None` with fewer than two of them.
    fn fps(&self, now: Instant) -> Option<f64> {
        let mut recent = self.shown.iter().filter(|&&t| now.saturating_duration_since(t) <= Self::WINDOW);
        let first = *recent.next()?;
        let (count, last) = recent.fold((0u32, first), |(count, _), &t| (count + 1, t));
        let span = last.saturating_duration_since(first).as_secs_f64();
        (count > 0 && span > 0.0).then(|| f64::from(count) / span)
    }
}

/// Achieved rates below this share of the target are shown in the title even without debug mode.
const SLOW_PLAYBACK_RATIO: f64 = 0.9;

fn format_upload(stats: &UploadStats) -> String {
    format!(
        "{}x{}{} {}→{} KB {:.1}+{:.1} ms",
        stats.width,
        stats.height,
        if stats.compressed { " zlib" } else { "" },
        stats.raw_bytes.div_ceil(1024),
        stats.sent_bytes.div_ceil(1024),
        stats.prepare.as_secs_f64() * 1000.0,
        stats.write.as_secs_f64() * 1000.0,
    )
}

fn image_action(show_image: bool, shown: Option<&ImageKey>, wanted: Option<ImageKey>) -> ImageAction {
    match wanted.filter(|_| show_image) {
        None if shown.is_some() => ImageAction::Clear,
        None => ImageAction::Keep,
        Some(wanted) if shown == Some(&wanted) => ImageAction::Keep,
        Some(wanted) => ImageAction::Load(wanted),
    }
}

#[derive(Debug, Default)]
pub struct App<'a> {
    pub dicom_data: DicomData,
    pub tree_widget: tree_widget::TreeWidget,
    /// Trees of the inactive sort orders, kept up to date with edits (or dropped if that is not possible in place).
    tree_cache: HashMap<SortOrder, tree_widget::TreeWidget>,
    /// The active tree may differ from a fresh build (a tag-sorted tree refreshed in place after an edit), so it is
    /// rebuilt instead of reused or cached.
    tree_needs_rebuild: bool,
    /// Number of trees built in the foreground.
    tree_builds: usize,
    /// Hierarchy state captured before a batch changed the data the hierarchy keys are read from.
    hierarchy_before_change: Option<HierarchyState>,
    prebuild: Prebuild,
    text_area: TextArea<'a>,
    mode: Mode,
    sort_order: SortOrder,
    page_size: usize,
    input_text: Option<String>,
    search_start_node_id: tree_widget::Id,
    /// Nodes opened by the incremental search of the current search session, closed again when the query is emptied.
    search_opened_nodes: Vec<tree_widget::Id>,
    status: StatusLine,
    exit: bool,
    quit_confirmation_pending: bool,
    /// Files marked with `x` to be moved by `p`/`P`.
    move_mark: Option<MoveMark>,
    visual: VisualSelection,
    /// The first `p`/`P` only asks; the same key right after it moves.
    move_confirmation_pending: Option<MoveKind>,
    show_debug_info: bool,
    show_image: bool,
    hide_overlays: bool,
    /// Set when the shown image must be uploaded again without decoding, applied by the next `update_image`.
    reupload_image: bool,
    /// File and frame whose image was last loaded (uploaded or failed with `image_status`); `None` forces a reload.
    shown_image: Option<ImageKey>,
    shown_image_frames: u32,
    /// File and frame the frame keys and `image_view` belong to; another file, or the same file after no image was
    /// shown, starts at frame 0 with the default view.
    current_frame: Option<ImageKey>,
    /// Preview of the last selected node, so the files below a hierarchy node are not grouped on every draw.
    selected_node_image: Option<NodeImage>,
    grid: GridView,
    thumbs: Thumbnails,
    image: KittyImage,
    /// Decoded frame of `shown_image`, kept so a window change only re-windows and re-uploads.
    decoded_image: Option<DecodedImage>,
    /// Whole dataset (with pixel data) of the file of the shown image, read lazily and kept for frame changes.
    image_dataset: Option<ImageDataset>,
    image_status: Option<String>,
    shown_window_scope: Option<WindowScope>,
    /// Window set with the W/L keys, kept for reloads within its scope.
    user_window: Option<(WindowScope, Window)>,
    /// Window change from a key press, applied (re-windowed and uploaded) by the next `update_image`.
    pending_window: Option<Window>,
    image_view: ImageView,
    /// Cell area of the last image placement, used to clamp the pan.
    image_area: Rect,
    cell_ratio: Option<f64>,
    /// Width and height of one terminal cell in pixels, if the terminal reports them.
    cell_pixel_size: Option<(f64, f64)>,
    image_transport: ImageTransport,
    upload_buffers: UploadBuffers,
    last_upload: Option<UploadStats>,
    fps_meter: FpsMeter,
    help_returns_to_image: bool,
    playback: Option<Playback>,
    /// Kept across playbacks.
    cine_rate: CineRate,
    pub modified_files: BTreeSet<String>,
    /// Top-level tags of the modified files that differ from `saved_states`.
    modified_tags: HashMap<String, HashSet<dicom_core::Tag>>,
    /// Incremented whenever `modified_files` or `modified_tags` change; stamps the highlighted nodes of a tree.
    modification_generation: u64,
    /// State at load or last save of the files changed since, to tell when undo restores it.
    saved_states: HashMap<String, SavedFileState>,
    /// The modifications view as it was closed, with the `modification_generation` it shows; reopened while current.
    modifications_view: Option<(u64, Box<ModificationsView>)>,
    undo_stack: Vec<Box<dyn AppCmd + Send + Sync>>,
    /// Original → new UIDs of all anonymizations in this session.
    deid_uids: deid::UidMap,
    redo_stack: Vec<Box<dyn AppCmd + Send + Sync>>,
    send: SendState,
    edit_target: Option<EditTarget>,
    add_container: Option<AddContainer>,
}

impl<'a> App<'a> {
    pub fn new(param: AppParameter, dicom_data: DicomData) -> Self {
        let mut text_area = TextArea::new(Vec::new());
        text_area.set_cursor_style(Style::default());

        let mut tree_widget = SortOrder::Filename.build_tree(&dicom_data);
        tree_widget.open(tree_widget.root_id);
        if let Some(&first_child) = tree_widget.nodes.get(tree_widget.root_id).and_then(|root| root.children.first()) {
            tree_widget.selected_id = first_child;
        }
        let mut status = StatusLine::default();
        if let Some(message) = dicom_data.skipped_files_message() {
            status.set(StatusLevel::Warning, message);
        }

        App {
            dicom_data,
            tree_widget,
            text_area,
            show_debug_info: param.debug,
            image_transport: param.image_transport,
            status,
            show_image: true,
            tree_builds: 1,
            hierarchy_before_change: None,
            grid: GridView {
                debounce: GRID_DEBOUNCE,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        terminal.draw(|frame| self.draw(frame))?;
        self.prebuild.enabled = true;
        self.start_prebuild();
        self.thumbs.prefetch_enabled = true;
        while !self.exit {
            self.advance_playback(Instant::now());
            self.advance_modifications();
            terminal.draw(|frame| self.draw(frame))?;
            self.receive_prebuilt_trees();
            self.receive_send_events();
            self.thumbs.receive();
            self.prefetch_thumbnails();
            self.handle_events()?;
        }
        if self.has_uploaded_image() {
            self.image.delete(&mut std::io::stdout())?;
        }
        self.thumbs.uploaded.delete_all(&mut std::io::stdout())?;

        Ok(())
    }

    pub fn draw(&mut self, frame: &mut Frame) {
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
            SortOrder::Study { all_levels: false } => "by patient/study/series",
            SortOrder::Study { all_levels: true } => "by patient/study/series · all levels",
        }
    }

    fn app_title(&self) -> Line<'static> {
        let mut spans = vec![];
        if let Some(chip) = self.send.title_chip() {
            spans.push(Span::styled(chip, Style::default().fg(theme::VALUE)));
            spans.push(Span::styled("─", theme::accent()));
        }
        if self.visual.is_active() {
            let block = if self.visual.block_anchor.is_some() { "V · " } else { "" };
            spans.push(Span::styled(
                format!(" {block}{} selected ", self.visual.nodes.len()),
                Style::default().fg(theme::YELLOW),
            ));
            spans.push(Span::styled("─", theme::accent()));
        }
        if let Some(mark) = &self.move_mark {
            spans.push(Span::styled(
                format!(" ✂ {} marked ", files_text(mark.files.len())),
                Style::default().fg(theme::ORANGE),
            ));
            spans.push(Span::styled("─", theme::accent()));
        }
        if !self.modified_files.is_empty() {
            spans.push(Span::styled(
                format!(" ● {} modified ", self.modified_files.len()),
                theme::modified(),
            ));
            spans.push(Span::styled("─", theme::accent()));
        }
        spans.push(Span::styled(" dcmtagger", theme::accent().add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(concat!(" ", env!("CARGO_PKG_VERSION"), " "), theme::muted()));
        Line::from(spans).right_aligned()
    }

    fn render_footer(&mut self, area: Rect, buf: &mut Buffer) {
        let image_hints;
        let browse_hints;
        let hints: &[(&str, &str)] = match self.mode {
            Mode::Browse if self.visual.is_active() => {
                let block = if self.visual.block_anchor.is_some() {
                    ("V", "add block")
                } else {
                    ("v", "toggle")
                };
                browse_hints = [block, ("esc", "clear")].into_iter().chain(BROWSE_HINTS).collect::<Vec<_>>();
                &browse_hints
            }
            Mode::Browse if self.move_mark.is_some() => {
                browse_hints = [("p", "into study"), ("P", "new study"), ("esc", "unmark")]
                    .into_iter()
                    .chain(BROWSE_HINTS)
                    .collect::<Vec<_>>();
                &browse_hints
            }
            Mode::Browse => &BROWSE_HINTS,
            Mode::Search => &[("enter", "confirm"), ("esc", "cancel")],
            Mode::Edit(_) => &[("enter", "confirm"), ("esc", "cancel")],
            Mode::AddElement(_) => &[("enter", "next"), ("esc", "cancel")],
            Mode::MultiEdit(_) | Mode::Anonymize(_) => &[("enter", "apply"), ("esc", "cancel")],
            Mode::Modifications(ref view) if view.is_editing_filter() => &[("enter", "keep filter"), ("esc", "clear filter")],
            Mode::Modifications(_) => &[("enter", "jump"), ("t", "group by file/tag"), ("/", "filter"), ("esc", "close")],
            Mode::Help(_) => &[("j/k", "scroll"), ("?/esc", "close")],
            Mode::Send(ref popup) => popup.hints(self.send.job.as_ref()),
            Mode::Image if self.shown_grid().is_some() => &[
                ("h/j/k/l", "move"),
                ("PgUp/PgDn", "page"),
                ("enter", "show series"),
                ("o", "overlays"),
                ("tab/esc", "back"),
                ("I", "image"),
                ("?", "help"),
                ("Q", "quit"),
            ],
            Mode::Image => {
                image_hints = [
                    ("h/j/k/l", "pan"),
                    ("+/-", "zoom"),
                    ("z", "reset zoom"),
                    (",/.", "frame"),
                    ("space", "play"),
                    ("H/L", "width"),
                    ("J/K", "level"),
                    ("a", "auto W/L"),
                    ("tab/esc", "back"),
                    ("I", "image"),
                    ("?", "help"),
                    ("Q", "quit"),
                ]
                .into_iter()
                .filter(|&(key, _)| !matches!(key, "space" | ",/.") || self.shown_image_frames > 1)
                .collect::<Vec<_>>();
                &image_hints
            }
        };
        if matches!(self.mode, Mode::Search) {
            let hints = Line::from(theme::key_hints(hints));
            let [input_area, hints_area] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(hints.width() as u16)]).areas(area);
            self.text_area.set_block(Block::default().padding(Padding::left(1)));
            self.text_area.set_style(Style::default().fg(theme::FG));
            self.text_area.render(input_area, buf);
            hints.render(hints_area, buf);
            return;
        }

        const PINNED_TRAILING_HINTS: usize = 2;
        const LEFT_PADDING: usize = 1;
        const RIGHT_PADDING: usize = 1;
        const GAP: usize = 2;
        let available = usize::from(area.width).saturating_sub(LEFT_PADDING + RIGHT_PADDING);
        let message = self.status.visible(self.show_debug_info);
        let status = message.map_or("", |m| m.text.as_str());
        let status_width = status.chars().count();

        let pinned_width = theme::key_hints_width(&theme::key_hints_fitting(hints, 0, PINNED_TRAILING_HINTS));
        let hints_budget = if status.is_empty() {
            available
        } else {
            available.saturating_sub(status_width + GAP).max(pinned_width)
        };
        let hints = theme::key_hints_fitting(hints, hints_budget, PINNED_TRAILING_HINTS);
        let hints_width = theme::key_hints_width(&hints);
        Line::from([vec![Span::raw(" ")], hints].concat()).render(area, buf);

        let status_room = available.saturating_sub(hints_width + GAP);
        if !status.is_empty() && status_room > 0 {
            let status_area = Rect {
                x: area.right() - (status_room + RIGHT_PADDING) as u16,
                width: status_room as u16,
                ..area
            };
            let style = message.map_or_else(Style::default, |m| m.level.style());
            Line::from(Span::styled(theme::truncate_with_ellipsis(status, status_room), style))
                .right_aligned()
                .render(status_area, buf);
        }
    }

    fn handle_events(&mut self) -> io::Result<()> {
        if event::poll(self.poll_timeout(Instant::now()))? {
            match event::read()? {
                Event::Key(key_event) if key_event.kind == KeyEventKind::Press => self.handle_key_event(key_event),
                Event::Paste(text) => self.handle_paste(&text),
                _ => {}
            };
        }
        Ok(())
    }

    fn handle_key_event(&mut self, key_event: KeyEvent) {
        let quit_confirmed = std::mem::take(&mut self.quit_confirmation_pending);
        let move_confirmed = std::mem::take(&mut self.move_confirmation_pending);
        if matches!(self.mode, Mode::Browse | Mode::Image) {
            self.status.clear();
        }
        let grid_keys = matches!(self.mode, Mode::Image) && self.selected_grid().is_some();
        match self.mode {
            Mode::Browse => match key_event.code {
                KeyCode::Char('1') => self.sort_by_filename(),
                KeyCode::Char('2') => self.sort_by_tag(0),
                KeyCode::Char('3') => self.sort_by_tag(1),
                KeyCode::Char('4') => self.sort_by_study(),
                KeyCode::Char('Q') => self.quit(quit_confirmed),
                KeyCode::Char('w') => self.save_modified_files(),
                KeyCode::Char('s') => self.open_send_popup(),
                KeyCode::Char('?') => self.show_help(),
                KeyCode::Char('/') => {
                    self.mode = Mode::Search;
                    self.search_start_node_id = self.tree_widget.selected_id;
                    self.search_opened_nodes.clear();
                    self.setup_input_edit("/");
                }
                KeyCode::Char('i') => self.edit_selection(),
                KeyCode::Char('a') => self.add_at_selection(),
                KeyCode::Char('A') => self.open_anonymize_dialog(),
                KeyCode::Char('D') => self.open_modifications(),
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
                KeyCode::Char('d') => self.delete_selected(),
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
                KeyCode::Char('x') => self.mark_for_move(),
                KeyCode::Char('p') => self.move_marked(MoveKind::IntoStudy, move_confirmed == Some(MoveKind::IntoStudy)),
                KeyCode::Char('P') => self.move_marked(MoveKind::NewStudy, move_confirmed == Some(MoveKind::NewStudy)),
                KeyCode::Char('v') => self.toggle_visual_node(),
                KeyCode::Char('V') => self.toggle_visual_block(),
                KeyCode::Esc => self.clear_visual_or_move_mark(),
                KeyCode::Char('I') => self.toggle_images(),
                KeyCode::Char('o') => self.toggle_overlays(),
                KeyCode::Tab => self.enter_image_mode(),
                KeyCode::Char(',') => self.step_frame(-1),
                KeyCode::Char('.') => self.step_frame(1),
                _ => {}
            },
            Mode::Image if grid_keys => match key_event.code {
                KeyCode::Tab | KeyCode::Esc => self.mode = Mode::Browse,
                KeyCode::Char('Q') => self.quit(quit_confirmed),
                KeyCode::Char('?') => self.show_help(),
                KeyCode::Char('I') => self.toggle_images(),
                KeyCode::Char('o') => self.toggle_overlays(),
                KeyCode::Left | KeyCode::Char('h') => self.move_grid_cursor(-1, 0),
                KeyCode::Right | KeyCode::Char('l') => self.move_grid_cursor(1, 0),
                KeyCode::Up | KeyCode::Char('k') => self.move_grid_cursor(0, -1),
                KeyCode::Down | KeyCode::Char('j') => self.move_grid_cursor(0, 1),
                KeyCode::PageUp => self.change_grid_page(-1),
                KeyCode::PageDown => self.change_grid_page(1),
                KeyCode::Enter => self.show_grid_series(),
                KeyCode::Char('+' | '=' | '-' | 'z' | 'H' | 'L' | 'J' | 'K' | 'a' | ',' | '.' | ' ') | KeyCode::Home | KeyCode::End => {
                    self.info(GRID_KEY_INFO)
                }
                _ => {}
            },
            Mode::Image => match key_event.code {
                KeyCode::Tab | KeyCode::Esc => {
                    self.stop_playback();
                    self.mode = Mode::Browse;
                }
                KeyCode::Char(' ') => self.toggle_playback(),
                KeyCode::Char('Q') => self.quit(quit_confirmed),
                KeyCode::Char('?') => self.show_help(),
                KeyCode::Char('I') => self.toggle_images(),
                KeyCode::Char('o') => self.toggle_overlays(),
                KeyCode::Left | KeyCode::Char('h') => self.pan_image(-1.0, 0.0),
                KeyCode::Right | KeyCode::Char('l') => self.pan_image(1.0, 0.0),
                KeyCode::Up | KeyCode::Char('k') => self.pan_image(0.0, -1.0),
                KeyCode::Down | KeyCode::Char('j') => self.pan_image(0.0, 1.0),
                KeyCode::Char('+') | KeyCode::Char('=') => self.zoom_image(ZOOM_STEP),
                KeyCode::Char('-') => self.zoom_image(1.0 / ZOOM_STEP),
                KeyCode::Char('z') => self.reset_image_view(),
                KeyCode::Char('H') => self.adjust_window(0.0, -1.0),
                KeyCode::Char('L') => self.adjust_window(0.0, 1.0),
                KeyCode::Char('J') => self.adjust_window(-1.0, 0.0),
                KeyCode::Char('K') => self.adjust_window(1.0, 0.0),
                KeyCode::Char('a') => self.reset_window(),
                KeyCode::Char(',') if self.playback.is_some() => self.change_cine_rate(-1),
                KeyCode::Char('.') if self.playback.is_some() => self.change_cine_rate(1),
                KeyCode::Char(',') => self.step_frame(-1),
                KeyCode::Char('.') => self.step_frame(1),
                KeyCode::Home => self.step_frame(i64::MIN),
                KeyCode::End => self.step_frame(i64::MAX),
                _ => {}
            },
            Mode::Search => match key_event.code {
                KeyCode::Esc => self.cancel_search(),
                KeyCode::Backspace if self.text_area.lines() == ["/"] => self.cancel_search(),
                KeyCode::Enter if self.text_area.lines() == ["/"] => self.cancel_search(),
                KeyCode::Enter => {
                    self.mode = Mode::Browse;
                    self.search_opened_nodes.clear();
                    self.text_area.set_cursor_style(Style::default());
                }
                _ => self.edit_search_text(key_event),
            },
            Mode::Edit(ref mut tag_edit) => match tag_edit.handle_key_event(key_event) {
                tag_edit::State::Updated(new_element) => {
                    self.mode = Mode::Browse;
                    if let Some(target) = self.edit_target.take() {
                        self.commit_edit(target, new_element);
                    }
                }
                tag_edit::State::Canceled => {
                    self.mode = Mode::Browse;
                    self.edit_target = None;
                }
                tag_edit::State::ChangeScope(index, value) => self.widen_edit(index, &value),
                tag_edit::State::Editing => {}
            },
            Mode::AddElement(ref mut popup) => match popup.handle_key_event(key_event) {
                tag_add::State::Confirmed(tag, vr) => self.add_element(tag, vr),
                tag_add::State::Canceled => {
                    self.mode = Mode::Browse;
                    self.add_container = None;
                }
                tag_add::State::Editing => {}
            },
            Mode::Send(ref mut popup) => {
                let action = popup.handle_key_event(key_event, &mut self.send);
                self.apply_send_action(action);
            }
            Mode::Anonymize(ref mut dialog) => {
                let state = dialog.handle_key_event(key_event);
                self.apply_anonymize_state(state);
            }
            Mode::Modifications(ref mut view) => {
                let (saved_states, data) = (&self.saved_states, &self.dicom_data);
                match view.handle_key_event(key_event, &|file| file_diff(saved_states, data, file)) {
                    ViewAction::None => {}
                    ViewAction::Close => self.close_modifications(),
                    ViewAction::Jump(target) => {
                        self.close_modifications();
                        self.jump_to_change(target);
                    }
                }
            }
            Mode::MultiEdit(ref mut multi_edit) => match multi_edit.handle_key_event(key_event, &self.dicom_data) {
                multi_edit::State::Apply(cmd) => {
                    self.mode = Mode::Browse;
                    self.edit_target = None;
                    self.execute_cmd(Box::new(cmd));
                }
                multi_edit::State::Canceled => {
                    self.mode = Mode::Browse;
                    self.edit_target = None;
                }
                multi_edit::State::ThisFile(value) => self.narrow_edit(&value),
                multi_edit::State::Editing => {}
            },
            Mode::Help(ref mut help_overlay) => match key_event.code {
                KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Esc => self.hide_help(),
                KeyCode::Up | KeyCode::Char('k') => help_overlay.scroll_up(),
                KeyCode::Down | KeyCode::Char('j') => help_overlay.scroll_down(),
                _ => {}
            },
        }
    }

    fn handle_paste(&mut self, text: &str) {
        match self.mode {
            Mode::Search => {
                let first_line = text.lines().next().unwrap_or_default();
                let modified = self.text_area.insert_str(first_line);
                self.apply_search_text_edit(modified);
            }
            Mode::Edit(ref mut tag_edit) => tag_edit.handle_paste(text),
            Mode::AddElement(ref mut popup) => popup.handle_paste(text),
            Mode::MultiEdit(ref mut multi_edit) => multi_edit.handle_paste(text, &self.dicom_data),
            Mode::Send(ref mut popup) => popup.handle_paste(text),
            Mode::Anonymize(ref mut dialog) => dialog.handle_paste(text),
            Mode::Modifications(ref mut view) => {
                let (saved_states, data) = (&self.saved_states, &self.dicom_data);
                view.handle_paste(text, &|file| file_diff(saved_states, data, file));
            }
            Mode::Browse | Mode::Help(_) | Mode::Image => {}
        }
    }

    pub fn set_status(&mut self, level: StatusLevel, text: impl Into<String>) {
        self.status.set(level, text);
    }

    pub fn debug(&mut self, text: impl Into<String>) {
        self.set_status(StatusLevel::Debug, text);
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.set_status(StatusLevel::Info, text);
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        self.set_status(StatusLevel::Warning, text);
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.set_status(StatusLevel::Error, text);
    }

    fn move_allowed(&mut self) -> bool {
        if !self.dicom_data.root_is_dir() {
            self.warn("moving needs a directory");
            return false;
        }
        if !self.sort_order.has_file_subtrees() {
            self.warn("moving currently only possible in sort orders '1' and '4'");
            return false;
        }
        true
    }

    fn selected_label(&self) -> String {
        self.node_label(self.tree_widget.selected_id)
    }

    fn node_label(&self, id: tree_widget::Id) -> String {
        let text = self.tree_widget.nodes.get(id).map_or("", |node| node.text.as_str());
        theme::truncate_with_ellipsis(text, MAX_MOVE_LABEL_CHARS)
    }

    /// File nodes and the nodes above them; nothing inside a file subtree.
    fn is_visual_selectable(&self, id: tree_widget::Id) -> bool {
        let tree = &self.tree_widget;
        tree.nodes.contains_key(id) && tree.file_node_of(id).is_none_or(|file_id| file_id == id)
    }

    fn toggle_visual_node(&mut self) {
        if !self.move_allowed() {
            return;
        }
        let id = self.tree_widget.selected_id;
        if !self.is_visual_selectable(id) {
            self.warn("only patients, studies, series, directories and files can be selected, not nodes inside a file");
            return;
        }
        let label = self.node_label(id);
        let action = if self.visual.nodes.remove(&id) {
            "Removed from"
        } else {
            self.visual.nodes.insert(id);
            "Added to"
        };
        self.info(format!(
            "{action} the selection ({label}): {} selected, x marks them",
            self.visual.nodes.len()
        ));
    }

    fn toggle_visual_block(&mut self) {
        if !self.move_allowed() {
            return;
        }
        match self.visual.block_anchor.take() {
            None => {
                self.visual.block_anchor = Some(self.tree_widget.selected_id);
                self.info("Block selection: move to extend it, V adds it to the selection, Esc cancels");
            }
            Some(anchor) => {
                let added = self.add_block_to_selection(anchor);
                self.info(format!(
                    "Added {added} nodes to the selection: {} selected, x marks them",
                    self.visual.nodes.len()
                ));
            }
        }
    }

    /// The visible nodes from the block anchor to the cursor, both included, top to bottom.
    fn block_range(&mut self, anchor: tree_widget::Id) -> Vec<tree_widget::Id> {
        let tree = &mut self.tree_widget;
        let anchor = tree.nearest_visible(anchor);
        let cursor = tree.nearest_visible(tree.selected_id);
        let (anchor_index, cursor_index) = (tree.visible_index(anchor), tree.visible_index(cursor));
        let (mut id, count) = if anchor_index <= cursor_index {
            (anchor, cursor_index - anchor_index)
        } else {
            (cursor, anchor_index - cursor_index)
        };
        let mut range = vec![id];
        for _ in 0..count {
            let Some(next_id) = tree.next_visible(id) else { break };
            id = next_id;
            range.push(id);
        }
        range
    }

    fn add_block_to_selection(&mut self, anchor: tree_widget::Id) -> usize {
        let range = self.block_range(anchor);
        let before = self.visual.nodes.len();
        for id in range {
            if self.is_visual_selectable(id) {
                self.visual.nodes.insert(id);
            }
        }
        self.visual.nodes.len() - before
    }

    /// Visible rows from the scroll start that the renderer highlights as selected (incl. the live block range).
    fn visual_rows(&mut self, rows: usize) -> HashSet<tree_widget::Id> {
        let mut marked = HashSet::new();
        if !self.visual.is_active() {
            return marked;
        }
        let block = self.visual.block_anchor.map(|anchor| {
            let tree = &mut self.tree_widget;
            let anchor_index = tree.visible_index(tree.nearest_visible(anchor));
            let cursor_index = tree.visible_index(tree.selected_id);
            anchor_index.min(cursor_index)..=anchor_index.max(cursor_index)
        });
        let mut id = self.tree_widget.visible_start_id;
        let start_index = self.tree_widget.visible_index(id);
        for index in start_index..start_index + rows {
            let in_block = block.as_ref().is_some_and(|range| range.contains(&index));
            if (in_block || self.visual.nodes.contains(&id)) && self.is_visual_selectable(id) {
                marked.insert(id);
            }
            let Some(next_id) = self.tree_widget.next_visible(id) else { break };
            id = next_id;
        }
        marked
    }

    fn clear_visual_or_move_mark(&mut self) {
        if self.visual.block_anchor.take().is_some() {
            self.info("Block selection cancelled");
        } else if !self.visual.nodes.is_empty() {
            self.visual.nodes.clear();
            self.info("Selection cleared");
        } else {
            self.clear_move_mark();
        }
    }

    /// Marks the files below the selected nodes (`v`/`V`), else below the cursor, for moving; the same files again
    /// unmark them (without a selection).
    fn mark_for_move(&mut self) {
        if !self.move_allowed() {
            return;
        }
        let from_selection = self.visual.is_active();
        if let Some(anchor) = self.visual.block_anchor.take() {
            self.add_block_to_selection(anchor);
        }
        let selection = std::mem::take(&mut self.visual.nodes);
        let (files, label): (Vec<String>, String) = if from_selection {
            let tree = &self.tree_widget;
            let files: BTreeSet<String> = selection.iter().flat_map(|&id| tree.files_below(id)).collect();
            let label = match selection.first() {
                Some(&id) if selection.len() == 1 => self.node_label(id),
                _ => format!("{} nodes", selection.len()),
            };
            (files.into_iter().collect(), label)
        } else {
            let files = self.tree_widget.files_below(self.tree_widget.selected_id).into_iter().collect();
            (files, self.selected_label())
        };
        if files.is_empty() {
            self.warn(if from_selection {
                "no files below the selected nodes"
            } else {
                "no files below the selected node"
            });
            return;
        }
        if !from_selection && self.move_mark.as_ref().is_some_and(|mark| mark.files == files) {
            self.clear_move_mark();
            return;
        }
        self.info(format!(
            "Marked {} for moving ({label}): select the target, p into its study, P as new study",
            files_text(files.len())
        ));
        self.move_mark = Some(MoveMark { files, label });
    }

    fn clear_move_mark(&mut self) {
        if self.move_mark.take().is_some() {
            self.info("Move mark cleared");
        }
    }

    /// Moves the marked files into the study (or to the patient as a new study) of the selected node; asks first.
    fn move_marked(&mut self, kind: MoveKind, confirmed: bool) {
        if !self.move_allowed() {
            return;
        }
        let Some(mark) = &self.move_mark else {
            self.warn("no files marked for moving (x marks the files below the selected node)");
            return;
        };
        let mut target_files = self.tree_widget.files_below(self.tree_widget.selected_id);
        for file in &mark.files {
            target_files.remove(file);
        }
        let plan = move_files::resolve_target(&self.dicom_data, kind, &target_files)
            .and_then(|reference| move_files::plan_move(&self.dicom_data, &mark.files, kind, &reference, &mut crate::uid::new_uid));
        let changes = match plan {
            Ok(changes) if changes.is_empty() => {
                self.info("nothing to change");
                return;
            }
            Ok(changes) => changes,
            Err(message) => {
                self.warn(message);
                return;
            }
        };
        let target = match kind {
            MoveKind::IntoStudy => format!("into {}", self.selected_label()),
            MoveKind::NewStudy => format!("to {} as a new study", self.selected_label()),
        };
        let files = files_text(mark.files.len());
        if !confirmed {
            self.warn(format!(
                "Move {files} ({}) {target}? Press {} again to confirm",
                mark.label,
                kind.key()
            ));
            self.move_confirmation_pending = Some(kind);
            return;
        }
        let first_file = changes[0].filename.clone();
        let num_changes = changes.len();
        let cmd = BatchEditCmd::new(format!("move of {files} {target}"), changes).with_selection(first_file);
        self.move_mark = None;
        self.execute_cmd(Box::new(cmd));
        self.info(format!("Moved {files} {target}: {num_changes} attributes changed, w to save"));
    }

    /// Selects the parent of the node of `file` (its series in sort order 4) and opens its ancestors.
    pub fn select_parent_of_file(&mut self, file: &str) {
        let tree = &self.tree_widget;
        let Some(file_id) = tree.file_node(file) else { return };
        let target = tree.nodes[file_id].parent_id.unwrap_or(file_id);
        self.select_node(target);
    }

    /// `i`: the edit popup for an element node, the multi-edit for a tag header or a node representing several files.
    fn edit_selection(&mut self) {
        let id = self.tree_widget.selected_id;
        let Some(node) = self.tree_widget.nodes.get(id) else { return };
        match (&node.source, self.tree_widget.has_ancestor_with_source(id)) {
            (Some(_), _) => self.switch_to_edit_mode(),
            (None, true) => self.warn("no editable tag selected"),
            (None, false) => self.open_multi_edit(),
        }
    }

    fn switch_to_edit_mode(&mut self) {
        let id = self.tree_widget.selected_id;
        let Some(path) = self.element_path(id) else {
            self.warn(OUTDATED_TREE);
            return;
        };
        let Some(element) = self.dicom_data.element_at(&path) else { return };
        if let Err(msg) = tag_edit::editability(element) {
            self.warn(msg);
            return;
        }
        let scopes = if path.parents.is_empty() && multi_edit::is_editable_vr(element.vr()) {
            let mut scopes = vec![multi_edit::ScopeOption::new(
                multi_edit::Scope::ThisFile,
                vec![path.filename.to_string()],
            )];
            scopes.extend(self.element_scopes(&path.filename));
            multi_edit::unique_scopes(scopes)
        } else {
            Vec::new()
        };
        let target = EditTarget {
            path,
            adding: false,
            scopes: if scopes.len() > 1 { scopes } else { Vec::new() },
        };
        self.open_tag_edit(target, None);
    }

    /// Opens the edit popup for `target`, with `value` instead of the element's value if given.
    fn open_tag_edit(&mut self, target: EditTarget, value: Option<&str>) {
        let path = &target.path;
        let (Some(dataset), Some(element)) = (self.dicom_data.dataset(&path.filename), self.dicom_data.element_at(path)) else {
            return;
        };
        let mut context = EditContext::for_dataset(dataset);
        if !path.parents.is_empty() {
            context = context.with_path_label(path.label());
        }
        let labels = target.scopes.iter().map(multi_edit::ScopeOption::label).collect();
        let mut edit = TagEdit::with_context(element, context).with_scopes(labels);
        if let Some(value) = value {
            edit = edit.with_value(value);
        }
        self.mode = Mode::Edit(Box::new(edit));
        self.edit_target = Some(target);
    }

    /// The edit popup's scope was widened: continues in the multi-edit for the element with the typed value.
    fn widen_edit(&mut self, scope_index: usize, value: &str) {
        let Some(target) = &self.edit_target else { return };
        let Some(element) = self.dicom_data.element_at(&target.path) else {
            self.mode = Mode::Browse;
            self.edit_target = None;
            return;
        };
        let multi_edit =
            MultiEdit::new(Some(element), target.scopes.clone(), &self.dicom_data).continuing_edit(scope_index, value, &self.dicom_data);
        self.mode = Mode::MultiEdit(Box::new(multi_edit));
    }

    /// The multi-edit's scope was set back to this file: returns to the edit popup with the typed value.
    fn narrow_edit(&mut self, value: &str) {
        match self.edit_target.take() {
            Some(target) => self.open_tag_edit(target, Some(value)),
            None => self.mode = Mode::Browse,
        }
    }

    /// Series, study and subtree (files below the parent of the file node) of an element's file, for the multi-edit.
    fn element_scopes(&self, filename: &str) -> Vec<multi_edit::ScopeOption> {
        let mut scopes = vec![
            multi_edit::ScopeOption::new(multi_edit::Scope::Series, self.dicom_data.series_files(filename)),
            multi_edit::ScopeOption::new(multi_edit::Scope::Study, self.dicom_data.study_files(filename)),
        ];
        let tree = &self.tree_widget;
        if let Some(file_node) = tree.file_node(filename)
            && let Some(parent_id) = tree.nodes[file_node].parent_id
        {
            scopes.push(multi_edit::ScopeOption::new(multi_edit::Scope::Subtree, self.files_under(parent_id)));
        }
        scopes
    }

    /// The path of an element node: each ancestor with a source is a sequence, an "Item n" node (no source, below a
    /// sequence) gives the item index, else it is the only item (see `dicom::read_seq`). `None` if the data has no such
    /// element (outdated tree) or the node is no element.
    fn element_path(&self, id: tree_widget::Id) -> Option<ElementPath> {
        let path = modified_marks::element_path(&self.tree_widget, id)?;
        self.dicom_data.element_at(&path).is_some().then_some(path)
    }

    fn is_item_node(&self, id: tree_widget::Id) -> bool {
        let tree = &self.tree_widget;
        tree.nodes[id].source.is_none() && tree.nodes[id].parent_id.is_some_and(|parent| tree.nodes[parent].source.is_some())
    }

    /// The sequence and the index of an "Item n" node.
    fn item_of(&self, id: tree_widget::Id) -> Option<(ElementPath, usize)> {
        let node = self.tree_widget.nodes.get(id)?;
        if !self.is_item_node(id) {
            return None;
        }
        Some((self.element_path(node.parent_id?)?, node.sibling_index))
    }

    /// Applies `op` inside the item reached through `parents` (or to the dataset) of `filename` as one undo step, as a
    /// change of the whole top-level element. Returns whether anything changed.
    fn apply_element_op(&mut self, filename: &str, parents: &[SeqStep], op: ElementOp, label: String) -> bool {
        let top_tag = parents.first().map_or(op.tag(), |step| step.tag);
        let Some(dataset) = self.dicom_data.dataset(filename) else {
            return false;
        };
        let old = dataset.element(top_tag).ok().cloned();
        let Some(new) = dicom::changed_top_level(old.as_ref(), parents, op) else {
            self.warn(OUTDATED_TREE);
            return false;
        };
        if old == new {
            return false;
        }
        let cmd = match (old, new) {
            (Some(old), Some(new)) => BatchEditCmd {
                label,
                ..BatchEditCmd::single(filename.to_string(), old, new)
            },
            (old, new) => BatchEditCmd::new(
                label,
                vec![ElementChange {
                    filename: filename.to_string(),
                    tag: top_tag,
                    old,
                    new,
                }],
            ),
        };
        self.execute_cmd(Box::new(cmd));
        true
    }

    fn commit_edit(&mut self, target: EditTarget, element: dicom::TagElement) {
        let EditTarget { path, adding, .. } = target;
        let label = if adding { format!("add {}", path.label()) } else { path.label() };
        if self.apply_element_op(&path.filename, &path.parents, ElementOp::Put(element), label) && adding {
            self.select_element(&path);
        }
    }

    /// `a`: appends an empty item to a selected sequence, else opens the add popup for the dataset or item that contains
    /// the selection.
    fn add_at_selection(&mut self) {
        let id = self.tree_widget.selected_id;
        let container = if let Some(path) = self.element_path(id) {
            if self
                .dicom_data
                .element_at(&path)
                .is_some_and(|elem| elem.vr() == dicom_core::VR::SQ)
            {
                self.append_item(&path);
                return;
            }
            Some(AddContainer {
                filename: path.filename,
                parents: path.parents,
            })
        } else if let Some((sequence, item)) = self.item_of(id) {
            let mut parents = sequence.parents;
            parents.push(SeqStep { tag: sequence.tag, item });
            Some(AddContainer {
                filename: sequence.filename,
                parents,
            })
        } else if self.tree_widget.nodes.get(id).is_some_and(|node| node.source.is_none())
            && let Some(file_node) = self.tree_widget.file_node_of(id)
            && let Some(filename) = self.tree_widget.nodes[file_node].file.clone()
        {
            Some(AddContainer {
                filename,
                parents: Vec::new(),
            })
        } else {
            None
        };
        let Some(container) = container else {
            self.warn("select a file, an element or a sequence item to add an element");
            return;
        };
        let location = container_label(&container.filename, &container.parents);
        self.mode = Mode::AddElement(Box::new(TagAdd::new(location)));
        self.add_container = Some(container);
    }

    fn append_item(&mut self, sequence: &ElementPath) {
        let label = format!("add item to {}", sequence.label());
        let op = ElementOp::PushItem(sequence.tag);
        if self.apply_element_op(&sequence.filename, &sequence.parents, op, label)
            && let Some(sq_id) = self.node_for_element(sequence)
            && let Some(&item_id) = self.tree_widget.nodes[sq_id].children.last()
        {
            self.select_node(item_id);
        }
    }

    /// Second step of `a`: a sequence is added empty right away, any other element opens the editor with an empty value.
    fn add_element(&mut self, tag: dicom_core::Tag, vr: dicom_core::VR) {
        let Some(container) = &self.add_container else { return };
        let path = ElementPath {
            filename: container.filename.clone(),
            parents: container.parents.clone(),
            tag,
        };
        if self.dicom_data.element_at(&path).is_some() {
            if let Mode::AddElement(popup) = &mut self.mode {
                popup.set_error(format!("{tag} already exists here, edit it with i"));
            }
            return;
        }
        self.add_container = None;
        self.mode = Mode::Browse;
        if vr == dicom_core::VR::SQ {
            let element = dicom::TagElement::new(tag, vr, dicom_core::value::DataSetSequence::empty());
            let label = format!("add {}", path.label());
            if self.apply_element_op(&path.filename, &path.parents, ElementOp::Put(element), label) {
                self.select_element(&path);
            }
            return;
        }
        let Some(dataset) = self.dicom_data.dataset(&path.filename) else {
            return;
        };
        let mut context = EditContext::for_dataset(dataset);
        if !path.parents.is_empty() {
            context = context.with_path_label(path.label());
        }
        let element = dicom::TagElement::new(tag, vr, dicom_core::PrimitiveValue::Empty);
        self.mode = Mode::Edit(Box::new(TagEdit::with_context(&element, context).adding()));
        self.edit_target = Some(EditTarget {
            path,
            adding: true,
            scopes: Vec::new(),
        });
    }

    /// `d`: deletes the selected element or sequence item (undo restores it).
    fn delete_selected(&mut self) {
        let id = self.tree_widget.selected_id;
        let anchor = self.file_anchor(id);
        let deleted = if let Some(path) = self.element_path(id) {
            if path.parents.is_empty() && [tags::SOP_CLASS_UID, tags::SOP_INSTANCE_UID].contains(&path.tag) {
                self.warn("SOP Class UID and SOP Instance UID cannot be deleted");
                return;
            }
            if matches!(path.tag.group(), 0x0002 | 0x7FE0) {
                self.warn("file meta and pixel data elements cannot be deleted");
                return;
            }
            let label = format!("delete {}", path.label());
            self.apply_element_op(&path.filename, &path.parents, ElementOp::Remove(path.tag), label)
        } else if let Some((sequence, item)) = self.item_of(id) {
            let label = format!("delete item {} of {}", item + 1, sequence.label());
            self.apply_element_op(
                &sequence.filename,
                &sequence.parents,
                ElementOp::RemoveItem(sequence.tag, item),
                label,
            )
        } else {
            self.warn("select an element or a sequence item to delete");
            return;
        };
        if deleted && let Some(anchor) = anchor {
            self.select_near_anchor(anchor);
        }
    }

    /// Selects the node at the anchor, else its previous sibling, else the nearest existing ancestor.
    fn select_near_anchor(&mut self, mut anchor: FileAnchor) {
        while !anchor.path.is_empty() {
            if let Some(id) = self.node_for_anchor(&anchor) {
                self.select_node(id);
                return;
            }
            let last = anchor.path.last_mut().unwrap();
            if *last > 0 {
                *last -= 1;
            } else {
                anchor.path.pop();
            }
        }
        if let Some(id) = self.node_for_anchor(&anchor) {
            self.select_node(id);
        }
    }

    fn node_for_element(&self, path: &ElementPath) -> Option<tree_widget::Id> {
        let tree = &self.tree_widget;
        tree.nodes
            .iter()
            .filter(|(_, node)| {
                node.source
                    .as_ref()
                    .is_some_and(|s| s.tag == path.tag && s.filename == path.filename)
            })
            .map(|(id, _)| id)
            .find(|&id| self.element_path(id).as_ref() == Some(path))
    }

    fn select_element(&mut self, path: &ElementPath) {
        if let Some(id) = self.node_for_element(path) {
            self.select_node(id);
        }
    }

    fn select_node(&mut self, id: tree_widget::Id) {
        self.tree_widget.selected_id = id;
        if let Some(parent_id) = self.tree_widget.nodes[id].parent_id {
            self.tree_widget.open(parent_id);
        }
    }

    /// Opens the list of all unsaved changes; reopens the last view (grouping, scroll, expanded rows) if nothing changed.
    fn open_modifications(&mut self) {
        if self.modified_files.is_empty() {
            self.info("No unsaved changes");
            return;
        }
        let view = match self.modifications_view.take() {
            Some((generation, view)) if generation == self.modification_generation => view,
            _ => {
                let files = self.modified_files.iter().cloned().collect();
                let (saved_states, data) = (&self.saved_states, &self.dicom_data);
                Box::new(ModificationsView::new(files, &|file| file_diff(saved_states, data, file)))
            }
        };
        self.mode = Mode::Modifications(view);
    }

    fn close_modifications(&mut self) {
        if let Mode::Modifications(view) = std::mem::take(&mut self.mode) {
            self.modifications_view = Some((self.modification_generation, view));
        }
    }

    /// Computes some of the diffs the open modifications view still lacks.
    fn advance_modifications(&mut self) {
        if let Mode::Modifications(ref mut view) = self.mode
            && view.has_pending()
        {
            let (saved_states, data) = (&self.saved_states, &self.dicom_data);
            view.advance(&|file| file_diff(saved_states, data, file), MODIFICATIONS_BUDGET);
        }
    }

    /// Selects the changed element in the active tree (opening its ancestors). A removed element selects what contained
    /// it; an element the sort order does not show selects a node of its file and warns.
    fn jump_to_change(&mut self, target: JumpTarget) {
        let tree = &self.tree_widget;
        let file = target.file.as_str();
        if tree.has_file_nodes() {
            let Some(file_id) = tree.file_node(file) else {
                self.warn(format!("{file} is not in the tree"));
                return;
            };
            let Some(path) = &target.path else {
                self.select_node(file_id);
                return;
            };
            if let Some(id) = element_node_below(tree, file_id, path) {
                self.select_node(id);
                return;
            }
            let container = container_node_below(tree, file_id, path).unwrap_or(file_id);
            self.select_node(container);
            if target.removed {
                self.info(format!("{} was removed from {file}", target.label));
            } else {
                self.warn(OUTDATED_TREE);
            }
            return;
        }

        let Some(path) = &target.path else {
            if let Some(id) = tag_sorted_node(tree, |source| &*source.filename == file) {
                self.select_node(id);
            }
            return;
        };
        let tag = path.top_level_tag();
        let nested = !path.parents.is_empty();
        if (nested || !target.removed)
            && let Some(id) = tag_sorted_node(tree, |source| source.tag == tag && &*source.filename == file)
        {
            self.select_node(id);
            if nested {
                self.info(format!(
                    "{} is inside this sequence; sort orders 1 and 4 show its items",
                    target.label
                ));
            }
            return;
        }
        if target.removed {
            let series: HashSet<String> = self.dicom_data.series_files(file).into_iter().collect();
            if let Some(id) = tag_sorted_node(tree, |source| source.tag == tag && series.contains(&*source.filename)) {
                let header = tree.nodes[id].parent_id.unwrap_or(id);
                self.select_node(header);
                self.info(format!("{} was removed from {file}", target.label));
                return;
            }
        }
        if let Some(id) = tag_sorted_node(tree, |source| &*source.filename == file) {
            self.select_node(id);
        }
        self.warn(format!("{} is not shown in this sort order, press 1 or 4", target.label));
    }

    /// Opens the multi-edit popup for the selected tag header (its series) or other node without an element (the files
    /// below it, tag entered in the popup).
    fn open_multi_edit(&mut self) {
        let tree = &self.tree_widget;
        let id = tree.selected_id;
        let Some(node) = tree.nodes.get(id) else { return };
        let header_source = tree
            .file_node_of(id)
            .is_none()
            .then(|| node.children.first().and_then(|&child| tree.nodes[child].source.as_ref()))
            .flatten();
        let (element, scopes) = match header_source {
            Some(source) => {
                let Some(element) = self
                    .dicom_data
                    .dicom_obj_for_source(source)
                    .and_then(|ds| ds.element(source.tag).ok())
                else {
                    self.warn("no editable tag selected");
                    return;
                };
                if !multi_edit::is_editable_vr(element.header().vr) {
                    self.warn("no editable tag selected");
                    return;
                }
                let series = multi_edit::ScopeOption::new(multi_edit::Scope::Series, self.dicom_data.series_files(&source.filename));
                (Some(element), vec![series])
            }
            None => (
                None,
                vec![multi_edit::ScopeOption::new(multi_edit::Scope::Selection, self.files_under(id))],
            ),
        };
        if scopes[0].files.is_empty() {
            self.warn("no files in scope");
            return;
        }
        let multi_edit = MultiEdit::new(element, scopes, &self.dicom_data);
        self.mode = Mode::MultiEdit(Box::new(multi_edit));
    }

    /// Opens the anonymize popup for the files below the selected node (whole series in the tag-sorted orders).
    fn open_anonymize_dialog(&mut self) {
        let id = self.tree_widget.selected_id;
        let files = self.files_under(id);
        let label = match files.as_slice() {
            [file] => format!("file {file}"),
            _ => {
                let text = self.tree_widget.nodes.get(id).map_or("", |node| node.text.as_str());
                theme::truncate_with_ellipsis(text.lines().next().unwrap_or_default().trim(), 60)
            }
        };
        let all: Vec<String> = self.dicom_data.dataset_keys().map(str::to_string).collect();
        let selection = anonymize_dialog::Target { label, files };
        let all = anonymize_dialog::Target {
            label: "all loaded files".to_string(),
            files: all,
        };
        self.mode = Mode::Anonymize(Box::new(AnonymizeDialog::new(selection, all, &self.dicom_data)));
    }

    fn apply_anonymize_state(&mut self, state: anonymize_dialog::State) {
        let (files, options) = match state {
            anonymize_dialog::State::Editing => return,
            anonymize_dialog::State::Canceled => {
                self.mode = Mode::Browse;
                return;
            }
            anonymize_dialog::State::Apply { files, options } => (files, options),
        };
        let result = deid::anonymize_files(&self.dicom_data, &files, &options, &mut self.deid_uids);
        self.execute_cmd(Box::new(result.cmd));
        self.info(format!(
            "Anonymized {} file{} ({} new UIDs) – w to save, u to undo",
            result.files,
            if result.files == 1 { "" } else { "s" },
            result.new_uids
        ));
        match &mut self.mode {
            Mode::Anonymize(dialog) if !result.review.is_empty() => dialog.show_review(result.review.into_iter().collect()),
            _ => self.mode = Mode::Browse,
        }
    }

    /// Files below `id` in tree order; in the tag-sorted orders always whole series, since files without a shown tag
    /// have no node there.
    fn files_under(&self, id: tree_widget::Id) -> Vec<String> {
        let files = multi_edit::file_keys_under(&self.tree_widget, id);
        if !self.sort_order.is_tag_sorted() {
            return files;
        }
        let keys: Vec<&str> = files.iter().map(String::as_str).collect();
        self.dicom_data.series_files_of(&keys)
    }

    /// Updates all trees once after the elements of `sources` changed (`structural`: elements were inserted or removed):
    /// node texts are refreshed in place where possible, otherwise the active tree is rebuilt once with its state
    /// restored and cached trees are dropped; the background prebuild restarts once.
    pub fn refresh_after_batch(&mut self, sources: &[TagSource], structural: bool) {
        if sources.is_empty() {
            return;
        }
        self.prebuild.generation.fetch_add(1, Ordering::SeqCst);
        self.thumbs
            .invalidate_files(&sources.iter().map(|source| &*source.filename).collect());
        let layout_tag = sources.iter().any(|source| dicom::STUDY_LAYOUT_TAGS.contains(&source.tag));
        self.refresh_cached_trees(sources, layout_tag, structural);
        self.refresh_active_tree(sources, layout_tag, structural);
        self.start_prebuild();
    }

    fn refresh_active_tree(&mut self, sources: &[TagSource], layout_tag: bool, structural: bool) {
        let tag_sorted = self.sort_order.is_tag_sorted();
        let rebuild = structural || (layout_tag && (tag_sorted || matches!(self.sort_order, SortOrder::Study { .. })));
        if !rebuild && self.dicom_data.refresh_nodes_for(&mut self.tree_widget, sources, tag_sorted) {
            self.tree_needs_rebuild |= tag_sorted;
        } else if tag_sorted {
            self.rebuild_tag_tree();
        } else {
            self.rebuild_keeping_state();
        }
    }

    fn rebuild_keeping_state(&mut self) {
        let state = self.tree_state();
        self.replace_tree(self.sort_order.build_tree(&self.dicom_data));
        self.restore_tree_state(&state, true);
    }

    /// Element texts in file subtrees are refreshed in place; trees whose nodes may change are dropped. In the tag-sorted
    /// orders any edit can change the per-series statistics and with them which tags and series are shown.
    fn refresh_cached_trees(&mut self, sources: &[TagSource], layout_tag: bool, structural: bool) {
        let mut dropped = Vec::new();
        for order in SortOrder::ALL {
            let Some(tree) = self.tree_cache.get_mut(&order) else { continue };
            let keep = !structural
                && match order {
                    SortOrder::Filename => true,
                    SortOrder::Study { .. } => !layout_tag,
                    SortOrder::Tag | SortOrder::TagWithDiffs => false,
                };
            if !keep || !self.dicom_data.refresh_nodes_for(tree, sources, false) {
                dropped.extend(self.tree_cache.remove(&order));
            }
        }
        if !dropped.is_empty() {
            drop_in_background(dropped);
        }
    }

    fn replace_tree(&mut self, tree: tree_widget::TreeWidget) {
        self.visual.clear();
        self.tree_builds += 1;
        self.tree_needs_rebuild = false;
        drop_in_background(std::mem::replace(&mut self.tree_widget, tree));
    }

    /// Makes the tree of `order` the active one: the cached tree (with the open nodes of a fresh build and the root
    /// selected) if there is one, else a newly built one. The previous tree is cached unless it is outdated.
    fn activate_tree(&mut self, order: SortOrder) {
        self.visual.clear();
        if order == self.sort_order && !self.tree_needs_rebuild {
            self.tree_widget.reset_view();
            return;
        }
        let cached = (order != self.sort_order).then(|| self.tree_cache.remove(&order)).flatten();
        let tree = match cached {
            Some(mut tree) => {
                tree.reset_view();
                tree
            }
            None => {
                self.tree_builds += 1;
                order.build_tree(&self.dicom_data)
            }
        };
        let previous = std::mem::replace(&mut self.tree_widget, tree);
        let previous_order = std::mem::replace(&mut self.sort_order, order);
        if std::mem::take(&mut self.tree_needs_rebuild) || previous_order == order {
            drop_in_background(previous);
            self.start_prebuild();
        } else {
            self.tree_cache.insert(previous_order, previous);
        }
    }

    fn start_prebuild(&mut self) {
        let missing = SortOrder::ALL
            .into_iter()
            .filter(|order| *order != self.sort_order && !self.tree_cache.contains_key(order))
            .collect();
        self.prebuild.start(&self.dicom_data, missing);
    }

    fn receive_prebuilt_trees(&mut self) {
        while let Some(prebuilt) = self.prebuild.try_receive() {
            self.store_prebuilt_tree(prebuilt);
        }
    }

    /// Caches a tree from the background prebuild unless it is outdated or its order already has a tree.
    fn store_prebuilt_tree(&mut self, prebuilt: PrebuiltTree) -> bool {
        let PrebuiltTree { generation, order, tree } = prebuilt;
        if generation != self.prebuild.generation() || order == self.sort_order || self.tree_cache.contains_key(&order) {
            drop_in_background(tree);
            return false;
        }
        self.tree_cache.insert(order, tree);
        true
    }

    /// Rebuilds the tag-sorted tree, keeping open nodes by index path and the selection by its source (else index path).
    fn rebuild_tag_tree(&mut self) {
        let tree = &self.tree_widget;
        let open: Vec<_> = tree.open_ids().filter_map(|id| tree.index_path(tree.root_id, id)).collect();
        let selected_path = tree.index_path(tree.root_id, tree.selected_id);
        let selected_source = tree
            .nodes
            .get(tree.selected_id)
            .and_then(|node| node.source.as_ref())
            .filter(|_| !tree.has_ancestor_with_source(tree.selected_id))
            .map(|source| (source.tag, source.filename.clone()));

        self.replace_tree(self.sort_order.build_tree(&self.dicom_data));
        let tree = &mut self.tree_widget;
        let root_id = tree.root_id;
        for path in &open {
            if let Some(id) = tree.node_at_path(root_id, path) {
                tree.set_open(id, true);
            }
        }
        let by_source = selected_source.and_then(|(tag, filename)| {
            tree.nodes
                .iter()
                .find(|(id, node)| {
                    node.source.as_ref().is_some_and(|s| s.tag == tag && s.filename == filename) && !tree.has_ancestor_with_source(*id)
                })
                .map(|(id, _)| id)
        });
        let selected = by_source.or_else(|| selected_path.and_then(|path| tree.node_at_path(root_id, &path)));
        tree.selected_id = selected.unwrap_or(root_id);
        if let Some(parent_id) = tree.nodes.get(tree.selected_id).and_then(|node| node.parent_id) {
            tree.open(parent_id);
        }
    }

    fn file_anchor(&self, node_id: tree_widget::Id) -> Option<FileAnchor> {
        let tree = &self.tree_widget;
        let file_node = tree.file_node_of(node_id)?;
        let filename = tree.nodes[file_node].file.clone()?;
        let path = tree.index_path(file_node, node_id)?;
        Some(FileAnchor { filename, path })
    }

    fn node_for_anchor(&self, anchor: &FileAnchor) -> Option<tree_widget::Id> {
        self.tree_widget
            .node_at_path(self.tree_widget.file_node(&anchor.filename)?, &anchor.path)
    }

    fn tree_state(&mut self) -> TreeState {
        let tree = &self.tree_widget;
        let selected = self.file_anchor(tree.selected_id);
        TreeState {
            selected_path: selected
                .is_none()
                .then(|| tree.index_path(tree.root_id, tree.selected_id))
                .flatten(),
            selected,
            open: tree.open_ids().filter_map(|id| self.file_anchor(id)).collect(),
            hierarchy: self.hierarchy_before_change.take().unwrap_or_else(|| self.hierarchy_state()),
        }
    }

    pub fn capture_hierarchy_state(&mut self) {
        self.hierarchy_before_change = Some(self.hierarchy_state());
    }

    pub fn clear_hierarchy_state(&mut self) {
        self.hierarchy_before_change = None;
    }

    fn hierarchy_state(&self) -> HierarchyState {
        let tree = &self.tree_widget;
        let mut state = HierarchyState::default();
        for (id, key) in self.hierarchy_nodes() {
            if id == tree.selected_id {
                state.selected = Some(key.clone());
            }
            state.open.insert(key, tree.is_open(&id));
        }
        state
    }

    /// The nodes between the root and the file nodes with their keys.
    fn hierarchy_nodes(&self) -> Vec<(tree_widget::Id, HierarchyKey)> {
        let tree = &self.tree_widget;
        let mut result = Vec::new();
        if self.sort_order.is_tag_sorted() {
            return result;
        }
        let mut stack: Vec<(tree_widget::Id, usize)> = match tree.nodes.get(tree.root_id) {
            Some(root) if root.file.is_none() => root.children.iter().map(|&id| (id, 1)).collect(),
            _ => return result,
        };
        while let Some((id, depth)) = stack.pop() {
            let node = &tree.nodes[id];
            if node.file.is_some() {
                continue;
            }
            if let Some(key) = self.hierarchy_key(id, depth) {
                result.push((id, key));
            }
            stack.extend(node.children.iter().map(|&child| (child, depth + 1)));
        }
        result
    }

    fn hierarchy_key(&self, id: tree_widget::Id, depth: usize) -> Option<HierarchyKey> {
        let tree = &self.tree_widget;
        let is_file = |id: tree_widget::Id| tree.nodes[id].file.is_some();
        let first_child = |id: tree_widget::Id| tree.nodes[id].children.first().copied();
        let mut file_id = first_child(id)?;
        while !is_file(file_id) {
            file_id = first_child(file_id)?;
        }
        let first_file = tree.nodes[file_id].file.clone()?;
        if !matches!(self.sort_order, SortOrder::Study { .. }) {
            return Some(HierarchyKey::Other { first_file, depth });
        }
        let dataset = self.dicom_data.dataset(&first_file)?;
        let child = first_child(id)?;
        Some(if is_file(child) {
            HierarchyKey::Series(dicom::trimmed_string(dataset, tags::SERIES_INSTANCE_UID))
        } else if first_child(child).is_some_and(is_file) {
            HierarchyKey::Study(dicom::trimmed_string(dataset, tags::STUDY_INSTANCE_UID))
        } else {
            HierarchyKey::Patient(dicom::patient_key(dataset))
        })
    }

    /// Rows between the top of the tree view and the selection.
    pub fn selection_row(&mut self) -> usize {
        let tree = &mut self.tree_widget;
        let selected = tree.nearest_visible(tree.selected_id);
        let start = tree.nearest_visible(tree.visible_start_id);
        tree.visible_index(selected).saturating_sub(tree.visible_index(start))
    }

    /// Scrolls so that the selection is `row` rows below the top of the tree view (as far as possible).
    pub fn keep_selection_row(&mut self, row: usize) {
        let tree = &mut self.tree_widget;
        let mut start = tree.nearest_visible(tree.selected_id);
        for _ in 0..row {
            match tree.prev_visible(start) {
                Some(prev) => start = prev,
                None => break,
            }
        }
        tree.visible_start_id = start;
    }

    /// Restores open nodes and selection inside file subtrees; any other selection is restored by its index path only
    /// with `keep_other_selection`, else the root is selected.
    fn restore_tree_state(&mut self, state: &TreeState, keep_other_selection: bool) {
        let mut selected_by_key = None;
        for (id, key) in self.hierarchy_nodes() {
            if let Some(&open) = state.hierarchy.open.get(&key) {
                self.tree_widget.set_open(id, open);
            }
            if state.hierarchy.selected.as_ref() == Some(&key) {
                selected_by_key = Some(id);
            }
        }
        for anchor in &state.open {
            if let Some(id) = self.node_for_anchor(anchor) {
                self.tree_widget.set_open(id, true);
            }
        }
        let root_id = self.tree_widget.root_id;
        let selected = match (&state.selected, &state.selected_path) {
            (Some(anchor), _) => self.node_for_anchor(anchor),
            (None, _) if keep_other_selection && selected_by_key.is_some() => selected_by_key,
            (None, Some(path)) if keep_other_selection => self.tree_widget.node_at_path(root_id, path),
            _ => None,
        };
        self.tree_widget.selected_id = selected.unwrap_or(root_id);
        if let Some(parent_id) = self
            .tree_widget
            .nodes
            .get(self.tree_widget.selected_id)
            .and_then(|node| node.parent_id)
        {
            self.tree_widget.open(parent_id);
        }
    }

    fn execute_cmd(&mut self, cmd: Box<dyn AppCmd + Send + Sync>) {
        cmd.execute(self);
        self.invalidate_image();
        self.undo_stack.push(cmd);
        self.redo_stack.clear();
    }

    fn undo_cmd(&mut self) {
        if let Some(change) = self.undo_stack.pop() {
            change.undo(self);
            self.invalidate_image();
            self.redo_stack.push(change);
        } else {
            self.info("Nothing to undo");
        }
    }

    fn redo_cmd(&mut self) {
        if let Some(change) = self.redo_stack.pop() {
            change.execute(self);
            self.invalidate_image();
            self.undo_stack.push(change);
        } else {
            self.info("Nothing to redo");
        }
    }

    fn toggle_images(&mut self) {
        self.stop_playback();
        self.show_image = !self.show_image;
        self.info(format!("Images toggled to: {}", self.show_image));
        if !self.show_image && matches!(self.mode, Mode::Image) {
            self.mode = Mode::Browse;
        }
    }

    fn toggle_overlays(&mut self) {
        self.hide_overlays = !self.hide_overlays;
        self.info(format!("Overlays toggled to: {}", !self.hide_overlays));
        self.reupload_image = self.decoded_image.as_ref().is_some_and(|decoded| !decoded.overlays.is_empty());
        self.thumbs.invalidate_all();
    }

    fn invalidate_image(&mut self) {
        self.shown_image = None;
        self.decoded_image = None;
        self.image_status = None;
        self.pending_window = None;
    }

    fn enter_image_mode(&mut self) {
        if self.show_image && (self.decoded_image.is_some() || self.selected_grid().is_some()) {
            self.mode = Mode::Image;
            self.debug("image mode");
        } else {
            self.warn("No image shown (toggle with I)");
        }
    }

    fn current_placement(&self) -> Option<Placement> {
        let cell_ratio = self.cell_ratio.unwrap_or(kitty_image::DEFAULT_CELL_WIDTH_OVER_HEIGHT);
        let (width, height) = (self.image.width(), self.image.height());
        kitty_image::compute_placement(
            width,
            height,
            self.image_area.width,
            self.image_area.height,
            cell_ratio,
            self.image_view,
        )
    }

    fn clamp_pan(&mut self) {
        if let Some(placement) = self.current_placement() {
            self.image_view.pan_x = placement.pan_x;
            self.image_view.pan_y = placement.pan_y;
        }
    }

    fn pan_image(&mut self, dx: f64, dy: f64) {
        let (shown_w, shown_h) = self
            .current_placement()
            .map_or((self.image.width(), self.image.height()), |p| (p.w, p.h));
        self.image_view.pan_x += dx * (f64::from(shown_w) * PAN_STEP_FRACTION).max(1.0);
        self.image_view.pan_y += dy * (f64::from(shown_h) * PAN_STEP_FRACTION).max(1.0);
        self.clamp_pan();
    }

    fn zoom_image(&mut self, factor: f64) {
        self.image_view.zoom = (self.image_view.zoom * factor).clamp(1.0, MAX_ZOOM);
        self.clamp_pan();
    }

    fn reset_image_view(&mut self) {
        self.image_view = ImageView::default();
    }

    fn adjust_window(&mut self, center_steps: f64, width_steps: f64) {
        let Some(decoded) = &self.decoded_image else { return };
        if decoded.color.is_color() {
            self.info(COLOR_WINDOW_INFO);
            return;
        }
        let current = self.pending_window.unwrap_or(decoded.window);
        let step = (current.width * WINDOW_STEP_FRACTION).round().max(1.0);
        let window = Window {
            center: current.center + center_steps * step,
            width: (current.width + width_steps * step).max(1.0),
        };
        self.pending_window = Some(window);
        self.user_window = self.shown_window_scope.clone().map(|scope| (scope, window));
    }

    fn reset_window(&mut self) {
        if self.decoded_image.as_ref().is_some_and(|decoded| decoded.color.is_color()) {
            self.info(COLOR_WINDOW_INFO);
        } else if let Some(decoded) = &self.decoded_image {
            self.pending_window = Some(decoded.default_window);
            self.user_window = None;
        }
    }

    fn shown_image_file(&self) -> Option<&str> {
        self.shown_image.as_ref().map(|key| key.file.as_str())
    }

    /// Moves the frame of the shown image by `delta`, clamped to the available frames.
    fn step_frame(&mut self, delta: i64) {
        if self.selected_grid().is_some() {
            self.info(GRID_KEY_INFO);
            return;
        }
        let Some(shown) = &self.shown_image else {
            self.warn("No image shown (toggle with I)");
            return;
        };
        let frames = self.shown_image_frames;
        if frames <= 1 {
            self.info("Single frame image");
            return;
        }
        let current = self
            .current_frame
            .as_ref()
            .filter(|key| key.file == shown.file)
            .map_or(0, |key| key.frame);
        let frame = i64::from(current).saturating_add(delta).clamp(0, i64::from(frames - 1)) as u32;
        let file = shown.file.clone();
        self.debug(format!("frame {}/{frames}", frame + 1));
        self.current_frame = Some(ImageKey { file, frame });
        if let Some(playback) = &mut self.playback {
            playback.last_frame = Instant::now();
        }
    }

    fn toggle_playback(&mut self) {
        if self.playback.take().is_some() {
            self.debug("playback stopped");
        } else if self.shown_image.is_none() {
            self.warn("No image shown (toggle with I)");
        } else if self.shown_image_frames <= 1 {
            self.info("Single frame image");
        } else {
            self.playback = Some(Playback {
                last_frame: Instant::now(),
            });
            self.fps_meter = FpsMeter::default();
            self.debug(format!("playing at {} fps", self.cine_rate.fps()));
        }
    }

    fn stop_playback(&mut self) {
        self.playback = None;
    }

    fn change_cine_rate(&mut self, delta: isize) {
        self.cine_rate = self.cine_rate.step(delta);
        self.debug(format!("playing at {} fps", self.cine_rate.fps()));
    }

    /// Moves playback on by the frames due at `now`, looping from the last frame back to the first.
    fn advance_playback(&mut self, now: Instant) {
        let Some(playback) = self.playback else { return };
        let Some(shown) = self
            .shown_image
            .as_ref()
            .filter(|_| self.show_image && matches!(self.mode, Mode::Image))
        else {
            self.stop_playback();
            return;
        };
        let tick = cine_tick(playback.last_frame, now, self.cine_rate.fps());
        if tick.frames == 0 {
            return;
        }
        let frames = u64::from(self.shown_image_frames.max(1));
        let current = self
            .current_frame
            .as_ref()
            .filter(|key| key.file == shown.file)
            .map_or(0, |key| key.frame);
        let frame = ((u64::from(current) + tick.frames) % frames) as u32;
        self.current_frame = Some(ImageKey {
            file: shown.file.clone(),
            frame,
        });
        self.playback = Some(Playback {
            last_frame: tick.last_frame,
        });
    }

    fn poll_timeout(&self, now: Instant) -> Duration {
        if matches!(&self.mode, Mode::Modifications(view) if view.has_pending()) {
            return Duration::ZERO;
        }
        self.playback.map_or(IDLE_POLL_TIMEOUT, |playback| {
            cine_tick(playback.last_frame, now, self.cine_rate.fps())
                .timeout
                .min(IDLE_POLL_TIMEOUT)
        })
    }

    fn wanted_image(&mut self) -> Option<ImageKey> {
        let Some(key) = self.selected_image() else {
            self.current_frame = None;
            return None;
        };
        if self.current_frame.as_ref().is_none_or(|current| current.file != key.file) {
            self.current_frame = Some(key);
            self.image_view = ImageView::default();
            self.stop_playback();
        }
        self.current_frame.clone()
    }

    fn selected_preview(&mut self) -> Option<Preview> {
        let (tree, generation, node) = (self.tree_widget.serial(), self.prebuild.generation(), self.tree_widget.selected_id);
        match &self.selected_node_image {
            Some(cached) if cached.tree == tree && cached.generation == generation && cached.node == node => cached.preview.clone(),
            _ => {
                let preview = self.node_preview(node);
                self.selected_node_image = Some(NodeImage {
                    tree,
                    generation,
                    node,
                    preview: preview.clone(),
                });
                preview
            }
        }
    }

    fn selected_image(&mut self) -> Option<ImageKey> {
        match self.selected_preview() {
            Some(Preview::Single(key)) => Some(key),
            _ => None,
        }
    }

    fn selected_grid(&mut self) -> Option<Arc<GridTarget>> {
        match self.selected_preview().filter(|_| self.show_image) {
            Some(Preview::Grid(grid)) => Some(grid),
            _ => None,
        }
    }

    /// The grid of the selected node as chosen by the last `update_image`.
    fn shown_grid(&self) -> Option<Arc<GridTarget>> {
        let cached = self.selected_node_image.as_ref().filter(|cached| {
            self.show_image
                && cached.tree == self.tree_widget.serial()
                && cached.node == self.tree_widget.selected_id
                && cached.generation == self.prebuild.generation()
        })?;
        match &cached.preview {
            Some(Preview::Grid(grid)) => Some(grid.clone()),
            _ => None,
        }
    }

    /// Files at or below `node_id` in tree order: the file nodes, and where there are none (tag order) the file of the
    /// first element below each tag header, which stands for its series.
    fn files_in_order_below(&self, node_id: tree_widget::Id) -> Vec<&str> {
        let tree = &self.tree_widget;
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        let mut stack = vec![node_id];
        while let Some(id) = stack.pop() {
            let Some(node) = tree.nodes.get(id) else { continue };
            match node.file.as_deref().or(node.source.as_ref().map(|source| &*source.filename)) {
                Some(file) => {
                    if seen.insert(file) {
                        files.push(file);
                    }
                }
                None => match node.children.first() {
                    Some(&first) if tree.nodes.get(first).is_some_and(|child| child.source.is_some()) => stack.push(first),
                    _ => stack.extend(node.children.iter().rev()),
                },
            }
        }
        files
    }

    /// Preview of a node: none for the root, frame 0 of the file a node inside a file belongs to; for a node above the
    /// files the middle image of its series, or a grid if it holds several series.
    fn node_preview(&self, node_id: tree_widget::Id) -> Option<Preview> {
        let tree = &self.tree_widget;
        if node_id == tree.root_id {
            return None;
        }
        let file_of = |node: &tree_widget::TreeNode| {
            node.file
                .clone()
                .or_else(|| node.source.as_ref().map(|source| source.filename.clone()))
        };
        let own_file = tree.ancestors_and_self(node_id).into_iter().find_map(|id| file_of(&tree.nodes[id]));
        if let Some(file) = own_file {
            return Some(Preview::Single(ImageKey {
                file: file.to_string(),
                frame: 0,
            }));
        }
        let series = self.series_below(node_id);
        match series.as_slice() {
            [] => None,
            [single] => Some(Preview::Single(self.series_image(&single.files))),
            _ => Some(Preview::Grid(Arc::new(self.grid_target(&series)))),
        }
    }

    /// The files at or below `node_id` grouped into series as shown by its grid.
    fn series_below(&self, node_id: tree_widget::Id) -> Vec<dicom::SeriesSummary<'_>> {
        let below = self.files_in_order_below(node_id);
        let Some(&first) = below.first() else { return Vec::new() };
        let mut series = self.dicom_data.series_summaries(&below);
        // Without file nodes (tag order) every hierarchy node holds whole series.
        if self.tree_widget.file_node(first).is_none() {
            for summary in &mut series {
                summary.files = self.dicom_data.same_series_keys(summary.files[0]);
            }
        }
        series
    }

    /// Queues the thumbnail of every series of the data set (whole series, in the tree order of the active sort order)
    /// for background decoding, once per epoch and data generation; paused while images are off.
    fn prefetch_thumbnails(&mut self) {
        if !self.show_image {
            self.thumbs.pause_prefetch();
            return;
        }
        let generation = self.prebuild.generation();
        if !self.thumbs.needs_prefetch(generation) {
            return;
        }
        let series = self.series_below(self.tree_widget.root_id);
        let keys = match series.len() {
            0 | 1 => Vec::new(),
            _ => series.iter().filter_map(|summary| self.series_thumbnail(&summary.files)).collect(),
        };
        self.thumbs
            .prefetch(keys, !self.hide_overlays, generation, || self.dicom_data.clone());
    }

    /// The image of a series' grid cell; `None` without Rows/Columns/BitsAllocated in the header.
    fn series_thumbnail(&self, files: &[&str]) -> Option<ImageKey> {
        let key = self.series_image(files);
        let has_pixels = self.dicom_data.dataset(&key.file).is_some_and(|dataset| {
            [tags::ROWS, tags::COLUMNS, tags::BITS_ALLOCATED]
                .into_iter()
                .all(|tag| dataset.element(tag).is_ok())
        });
        has_pixels.then_some(key)
    }

    /// The middle file of a series, or the middle frame if the series is a single file.
    fn series_image(&self, files: &[&str]) -> ImageKey {
        let file = self.dicom_data.middle_file(files).unwrap_or(files[0]);
        let frame = match files.len() {
            1 => self
                .dicom_data
                .dataset(file)
                .map_or(0, |dataset| kitty_image::number_of_frames(dataset) / 2),
            _ => 0,
        };
        ImageKey {
            file: file.to_string(),
            frame,
        }
    }

    fn grid_target(&self, series: &[dicom::SeriesSummary]) -> GridTarget {
        let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let patients = series.iter().map(|summary| summary.patient).max().map_or(0, |max| max + 1);
        let studies = series.iter().map(|summary| summary.study).max().map_or(0, |max| max + 1);
        let series_text = count(series.len(), "series", "series");
        let title = match (patients, studies) {
            (_, 1) => format!("Study · {series_text}"),
            (1, _) => format!("Patient · {} · {series_text}", count(studies, "study", "studies")),
            _ => format!(
                "{} · {} · {series_text}",
                count(patients, "patient", "patients"),
                count(studies, "study", "studies")
            ),
        };
        let series = series
            .iter()
            .map(|summary| {
                let image = self.series_thumbnail(&summary.files);
                let images = match summary.files.len() {
                    1 => self
                        .dicom_data
                        .dataset(summary.files[0])
                        .map_or(1, |dataset| kitty_image::number_of_frames(dataset)) as usize,
                    files => files,
                };
                let name = [
                    summary.number.map(|number| format!("#{number}")),
                    summary.modality.clone(),
                    summary.description.clone(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
                let images = format!("{images} img");
                GridSeries {
                    image,
                    label: if name.is_empty() { images } else { format!("{name} · {images}") },
                    files: summary.files.iter().map(|file| file.to_string()).collect(),
                }
            })
            .collect();
        GridTarget { title, series }
    }

    /// File the selected node belongs to; the root belongs to no file.
    fn selected_file(&self) -> Option<&str> {
        let tree = &self.tree_widget;
        if tree.selected_id == tree.root_id {
            return None;
        }
        tree.nearest_source(tree.selected_id).map(|source| &*source.filename)
    }

    fn update_image(&mut self, out: &mut impl io::Write) {
        let grid = self.selected_grid();
        self.update_grid(grid.as_deref(), Instant::now());
        if grid.is_some() {
            // The main image stays uploaded (its placement is hidden), so returning to it needs no reload.
            self.stop_playback();
            return;
        }
        let wanted = self.wanted_image();
        match image_action(self.show_image, self.shown_image.as_ref(), wanted) {
            ImageAction::Keep => {}
            ImageAction::Clear => {
                if self.has_uploaded_image() {
                    let _ = self.image.delete(out);
                    self.image = KittyImage::default();
                }
                self.invalidate_image();
                self.image_dataset = None;
                self.current_frame = None;
                self.stop_playback();
            }
            ImageAction::Load(key) => {
                let header = self.dicom_data.dataset(&key.file);
                self.shown_image_frames = header.map_or(1, |dataset| kitty_image::number_of_frames(dataset));
                self.shown_window_scope = header.map(|dataset| window_scope(dataset, &key.file));
                let loaded = header.is_some().then(|| self.load_image_dataset(&key.file));
                let previous = self
                    .decoded_image
                    .as_ref()
                    .filter(|_| self.shown_image_file() == Some(key.file.as_str()));
                let frame_change = previous.is_some();
                let dataset = self.image_dataset.as_ref().map(ImageDataset::source);
                let decoded = match (loaded, dataset, previous) {
                    (None, _, _) => Err("File not loaded".to_string()),
                    (Some(Err(message)), _, _) => Err(message),
                    (Some(Ok(())), Some(dataset), Some(previous)) => previous.with_frame(dataset, key.frame),
                    (Some(Ok(())), Some(dataset), None) => DecodedImage::from_dataset_frame(dataset, key.frame),
                    (Some(Ok(())), None, _) => Err("File not loaded".to_string()),
                };
                match decoded {
                    Ok(decoded) if frame_change => {
                        self.decoded_image = Some(decoded);
                        self.image_status = None;
                        self.upload_decoded_image(out);
                    }
                    Ok(mut decoded) => {
                        match &self.user_window {
                            Some((scope, window)) if self.shown_window_scope.as_ref() == Some(scope) => decoded.window = *window,
                            _ => self.user_window = None,
                        }
                        self.decoded_image = Some(decoded);
                        self.image_status = None;
                        self.upload_decoded_image(out);
                    }
                    Err(message) => {
                        self.decoded_image = None;
                        self.image_status = Some(message);
                    }
                }
                self.shown_image = Some(key);
            }
        }
        let reupload = std::mem::take(&mut self.reupload_image);
        if let Some(window) = self.pending_window.take() {
            self.set_window(window, out);
        } else if reupload && self.decoded_image.is_some() {
            self.upload_decoded_image(out);
        }
        if self.playback.is_none() && self.image.is_downscaled() && self.decoded_image.is_some() {
            self.upload_decoded_image(out);
        }
    }

    /// Follows the grid of the selected node: a new grid resets the cursor and the debounce; once the selection stayed
    /// on it for `debounce`, the missing thumbnails are queued (current page first).
    fn update_grid(&mut self, grid: Option<&GridTarget>, now: Instant) {
        let Some(grid) = grid else {
            if self.grid.node.take().is_some() {
                self.thumbs.cancel();
            }
            return;
        };
        let node = (self.tree_widget.serial(), self.tree_widget.selected_id);
        if self.grid.node != Some(node) {
            self.grid.node = Some(node);
            self.grid.since = Some(now);
            self.grid.cursor = 0;
            self.thumbs.cancel();
        }
        self.grid.cursor = self.grid.cursor.min(grid.series.len().saturating_sub(1));
        if self.grid.since.is_some_and(|since| now.duration_since(since) < self.grid.debounce) {
            return;
        }
        let (page_start, _) = self.grid_page(grid.series.len());
        let missing = grid.series[page_start..]
            .iter()
            .chain(&grid.series[..page_start])
            .filter_map(|series| series.image.clone())
            .filter(|key| !self.thumbs.is_available(key))
            .collect();
        self.thumbs
            .request(missing, !self.hide_overlays, self.prebuild.generation(), || self.dicom_data.clone());
    }

    /// Range of the series on the page of the grid cursor.
    fn grid_page(&self, count: usize) -> (usize, usize) {
        let per_page = self.grid.layout.per_page;
        if per_page == 0 {
            return (0, count);
        }
        let start = self.grid.cursor / per_page * per_page;
        (start.min(count), (start + per_page).min(count))
    }

    fn layout_grid(&mut self, panel: Rect) {
        let cell_ratio = self.cell_ratio.unwrap_or(kitty_image::DEFAULT_CELL_WIDTH_OVER_HEIGHT);
        self.grid.layout = match self.shown_grid() {
            Some(grid) => kitty_image::grid_layout(
                grid.series.len(),
                Block::bordered().inner(panel),
                cell_ratio,
                thumbnails::MAX_UPLOADED_THUMBS,
            ),
            None => kitty_image::GridLayout::default(),
        };
    }

    /// Uploads the decoded thumbnails of the current page that are not uploaded yet and places all of its thumbnails.
    fn place_grid(&mut self, grid: &GridTarget, out: &mut impl io::Write) {
        self.thumbs.uploaded.begin_draw();
        let (start, end) = self.grid_page(grid.series.len());
        let mut cells = Vec::new();
        for (series, cell) in grid.series[start..end].iter().zip(&self.grid.layout.cells) {
            let Some(key) = &series.image else { continue };
            if !self.thumbs.uploaded.contains(key) {
                let Some(Ok(rgb)) = self.thumbs.cache.get(key).cloned() else {
                    continue;
                };
                let compress = self.image_transport.compress();
                if !matches!(
                    self.thumbs.uploaded.upload(key, &rgb, compress, &mut self.upload_buffers, out),
                    Ok(true)
                ) {
                    continue;
                }
            }
            cells.push((key.clone(), cell.image));
        }
        let cell_ratio = self.cell_ratio.unwrap_or(kitty_image::DEFAULT_CELL_WIDTH_OVER_HEIGHT);
        let _ = self.thumbs.uploaded.place(&cells, cell_ratio, out);
    }

    fn move_grid_cursor(&mut self, dx: isize, dy: isize) {
        let Some(grid) = self.selected_grid() else { return };
        let columns = self.grid.layout.columns.max(1) as isize;
        let cursor = self.grid.cursor as isize + dx + dy * columns;
        if (0..grid.series.len() as isize).contains(&cursor) {
            self.grid.cursor = cursor as usize;
        }
    }

    fn change_grid_page(&mut self, delta: isize) {
        let Some(grid) = self.selected_grid() else { return };
        let per_page = self.grid.layout.per_page.max(1);
        let pages = grid.series.len().div_ceil(per_page);
        let page = (self.grid.cursor / per_page) as isize + delta;
        if (0..pages as isize).contains(&page) {
            self.grid.cursor = page as usize * per_page;
        }
    }

    /// Selects the tree node of the series under the grid cursor, so the panel shows its middle image.
    fn show_grid_series(&mut self) {
        let Some(grid) = self.selected_grid() else { return };
        let Some(series) = grid.series.get(self.grid.cursor) else { return };
        match self.series_node(self.tree_widget.selected_id, series) {
            Some(id) => self.select_node(id),
            None => self.warn("Series not found in the tree"),
        }
    }

    /// The highest node below `grid_node` holding only files of `series`; the file node of its middle image if the
    /// series is split over several subtrees.
    fn series_node(&self, grid_node: tree_widget::Id, series: &GridSeries) -> Option<tree_widget::Id> {
        let files: HashSet<&str> = series.files.iter().map(String::as_str).collect();
        let mut node = grid_node;
        loop {
            let children = &self.tree_widget.nodes.get(node)?.children;
            let mut containing = children
                .iter()
                .filter(|&&child| self.files_in_order_below(child).iter().any(|file| files.contains(file)));
            match (containing.next(), containing.next()) {
                (Some(&child), None) => {
                    node = child;
                    if self.files_in_order_below(node).iter().all(|file| files.contains(file)) {
                        return Some(node);
                    }
                }
                _ => break,
            }
        }
        let file = series
            .image
            .as_ref()
            .map_or(series.files.first()?.as_str(), |key| key.file.as_str());
        self.tree_widget.file_node(file)
    }

    /// Makes `image_dataset` the whole dataset of `file`, reading it from disk only if another file is cached.
    fn load_image_dataset(&mut self, file: &str) -> Result<(), String> {
        if self.image_dataset.as_ref().is_some_and(|cached| cached.file == file) {
            return Ok(());
        }
        self.image_dataset = None;
        let dataset = self
            .dicom_data
            .full_dataset(file)
            .map_err(|err| format!("Failed to read {file}: {err:#}"))?;
        self.image_dataset = Some(ImageDataset {
            file: file.to_string(),
            dataset,
            frames: FrameCache::default(),
        });
        Ok(())
    }

    /// Applies the header of `file` to the cached image dataset after an edit, keeping its pixel data; decoded frames
    /// are dropped because the edit may change how they decode.
    pub fn refresh_image_dataset(&mut self, file: &str) {
        let Some(cached) = &mut self.image_dataset else { return };
        if cached.file != file {
            return;
        }
        match self.dicom_data.dataset(file) {
            Some(header) => {
                cached.dataset =
                    dicom::with_pixel_data_of(header, &cached.dataset, self.dicom_data.tail_filter(file).map(|filter| &**filter));
                cached.frames = FrameCache::default();
            }
            None => self.image_dataset = None,
        }
    }

    fn set_window(&mut self, window: Window, out: &mut impl io::Write) {
        if let Some(decoded) = &mut self.decoded_image {
            decoded.window = window;
            self.upload_decoded_image(out);
        }
    }

    fn has_uploaded_image(&self) -> bool {
        self.image.width() > 0
    }

    /// During playback the frame is downscaled to the pixel size it is shown at; `update_image` re-uploads it at
    /// full resolution once playback stops, so zoom and pan work without re-uploads again.
    fn upload_decoded_image(&mut self, out: &mut impl io::Write) {
        let Some(decoded) = &self.decoded_image else { return };
        let full = decoded.to_rgb_with(!self.hide_overlays);
        let (width, height) = (full.width, full.height);
        let rgb = match self.playback.and_then(|_| self.cine_upload_size(width, height)) {
            Some((w, h)) => kitty_image::downscale_rgb(&full, w, h),
            None => full,
        };
        let image = KittyImage::new(width, height, &rgb);
        let result = image.upload(&rgb, self.image_transport.compress(), &mut self.upload_buffers, out);
        self.image = image;
        let Ok(stats) = result else { return };
        self.last_upload = Some(stats);
        if self.playback.is_some() {
            self.fps_meter.record(Instant::now());
        } else if self.show_debug_info {
            self.debug(format!("upload {}", format_upload(&stats)));
        }
    }

    /// Size of the shown image in screen pixels (at the current zoom) if that is smaller than the frame.
    fn cine_upload_size(&self, width: u32, height: u32) -> Option<(u32, u32)> {
        let (cell_width, cell_height) = self.cell_pixel_size?;
        let zoom = self.image_view.zoom.clamp(1.0, MAX_ZOOM);
        let size = kitty_image::fit_size(
            width,
            height,
            f64::from(self.image_area.width) * cell_width * zoom,
            f64::from(self.image_area.height) * cell_height * zoom,
        );
        (size != (width, height)).then_some(size)
    }

    fn quit(&mut self, confirmed: bool) {
        if !confirmed && self.send.is_sending() {
            self.warn("Sending in progress, press Q again to cancel and quit");
            self.quit_confirmation_pending = true;
            return;
        }
        if !confirmed && !self.modified_files.is_empty() {
            self.warn(format!(
                "{} modified file(s) not saved. Press Q again to discard changes and quit, w to save",
                self.modified_files.len()
            ));
            self.quit_confirmation_pending = true;
            return;
        }
        self.exit = true;
    }

    fn save_modified_files(&mut self) {
        if self.send.is_sending() {
            self.info("Wait for the send to finish (s shows progress)");
            return;
        }
        if self.modified_files.is_empty() {
            self.info("No modified files to save");
            return;
        }

        let total = self.modified_files.len();
        let mut failures = Vec::new();
        self.modification_generation += 1;
        self.modifications_view = None;
        self.modified_files.retain(|filename| match self.dicom_data.save_file(filename) {
            Ok(()) => {
                self.saved_states.remove(filename);
                self.modified_tags.remove(filename);
                false
            }
            Err(e) => {
                failures.push(format!("{filename} ({e:#})"));
                true
            }
        });

        let saved = total - failures.len();
        if failures.is_empty() {
            self.info(format!("Saved {saved} file(s)"));
        } else {
            self.error(format!("Saved {saved} of {total} file(s), failed: {}", failures.join("; ")));
        }
    }

    /// Call before the first change of `file` since loading or saving it.
    pub fn remember_saved_state(&mut self, file: &str) {
        if self.saved_states.contains_key(file) || self.modified_files.contains(file) {
            return;
        }
        let Some(dataset) = self.dicom_data.shared_dataset(file) else {
            return;
        };
        let state = SavedFileState {
            dataset: Arc::clone(dataset),
            tail_filter: self.dicom_data.tail_filter(file).cloned(),
        };
        self.saved_states.insert(file.to_string(), state);
    }

    /// Marks `file` as modified unless it equals its state at load or last save again.
    pub fn update_modified(&mut self, file: &str) {
        self.modification_generation += 1;
        let current = self.dicom_data.shared_dataset(file);
        let Some((saved, current)) = self.saved_states.get(file).zip(current) else {
            self.modified_files.insert(file.to_string());
            return;
        };
        let same_tail = diff::same_tail(saved.tail_filter.as_ref(), self.dicom_data.tail_filter(file));
        let tags = if Arc::ptr_eq(current, &saved.dataset) {
            HashSet::new()
        } else {
            dicom::differing_tags(current, &saved.dataset)
        };
        if same_tail && tags.is_empty() && current.meta() == saved.dataset.meta() {
            self.saved_states.remove(file);
            self.modified_files.remove(file);
            self.modified_tags.remove(file);
        } else {
            self.modified_files.insert(file.to_string());
            self.modified_tags.insert(file.to_string(), tags);
        }
    }

    /// Recomputes the highlighted (modified) nodes of the active tree if the modifications or the tree changed.
    fn update_highlighted_nodes(&mut self) {
        let stamp = self.modification_generation;
        if self.tree_widget.highlight_stamp() == Some(stamp) {
            return;
        }
        let saved_states = &self.saved_states;
        let saved = |file: &str| saved_states.get(file).map(|state| &**state.dataset);
        let modifications = Modifications {
            files: &self.modified_files,
            tags: &self.modified_tags,
            saved: &saved,
            current: &self.dicom_data,
        };
        let marks = modified_marks::modified_nodes(&self.tree_widget, &modifications);
        self.tree_widget.set_highlighted(marks, stamp);
    }

    fn show_help(&mut self) {
        self.stop_playback();
        self.help_returns_to_image = matches!(self.mode, Mode::Image);
        self.mode = Mode::Help(HelpOverlay::new());
    }

    fn hide_help(&mut self) {
        self.mode = if std::mem::take(&mut self.help_returns_to_image) {
            Mode::Image
        } else {
            Mode::Browse
        };
    }

    fn setup_input_edit(&mut self, start_text: &str) {
        let start_text = vec![if let Some(text) = &self.input_text {
            text.to_string()
        } else {
            start_text.to_string()
        }];
        self.text_area = TextArea::new(start_text);
        self.text_area.move_cursor(ratatui_textarea::CursorMove::End);
        self.text_area.set_cursor_line_style(Style::default());
    }

    fn sort_by_filename(&mut self) {
        let state = self.sort_order.has_file_subtrees().then(|| self.tree_state());
        self.activate_tree(SortOrder::Filename);
        self.invalidate_image();
        self.tree_widget.open(self.tree_widget.root_id);
        if let Some(state) = state {
            self.restore_tree_state(&state, false);
        }
        self.debug("sorted by filename");
    }

    /// Sorts by patient/study/series in the compact layout; if already sorted so, toggles between compact and all levels.
    fn sort_by_study(&mut self) {
        let state = self.sort_order.has_file_subtrees().then(|| self.tree_state());
        let all_levels = matches!(self.sort_order, SortOrder::Study { all_levels: false });
        self.activate_tree(SortOrder::Study { all_levels });
        self.invalidate_image();
        self.tree_widget.open(self.tree_widget.root_id);
        if let Some(state) = state {
            self.restore_tree_state(&state, false);
        }
        self.debug(format!(
            "sorted by patient/study/series{}",
            if all_levels { ", all levels" } else { "" }
        ));
    }

    fn sort_by_tag(&mut self, min_diff: usize) {
        self.activate_tree(if min_diff == 0 { SortOrder::Tag } else { SortOrder::TagWithDiffs });
        self.invalidate_image();
        self.tree_widget.open(self.tree_widget.root_id);
        let children = self
            .tree_widget
            .nodes
            .get(self.tree_widget.root_id)
            .map(|root| root.children.clone());
        for child_id in children.unwrap_or_default() {
            self.tree_widget.open(child_id);
        }

        if min_diff == 0 {
            self.debug("sorted by tag");
        } else {
            self.debug("sorted by tag, displaying only different tags");
        }
    }

    fn move_down(&mut self) {
        self.debug("down");
        self.tree_widget.select_next(1);
    }

    fn move_up(&mut self) {
        self.debug("up");
        self.tree_widget.select_prev(1);
    }

    fn move_half_page_down(&mut self) {
        self.debug("ctrl + d -> half page down");
        self.tree_widget.select_next(self.page_size / 2);
    }

    fn move_half_page_up(&mut self) {
        self.debug("ctrl + u -> half page up");
        self.tree_widget.select_prev(self.page_size / 2);
    }

    fn move_page_down(&mut self) {
        self.debug("ctrl + f/page-down -> one screen down");
        self.tree_widget.select_next(self.page_size);
    }

    fn move_page_up(&mut self) {
        self.debug("ctrl + b/page-up -> one screen up");
        self.tree_widget.select_prev(self.page_size);
    }

    fn move_to_first(&mut self) {
        self.debug("g -> move to first");
        self.tree_widget.selected_id = self.tree_widget.root_id;
    }

    fn move_to_last(&mut self) {
        self.debug("G -> move to last");
        self.tree_widget.selected_id = self.tree_widget.last_visible();
    }

    fn toggle_node(&mut self) {
        self.debug("toggled node");
        self.tree_widget.toggle_selected();
    }

    fn expand_current_recursive(&mut self) {
        self.debug("shift + E -> expand current node recursively");
        self.tree_widget.expand_recursive(self.tree_widget.selected_id);
    }

    fn collapse_current_recursive(&mut self) {
        self.debug("shift + C -> collapse current node recursively");
        self.tree_widget.collapse_recursive(self.tree_widget.selected_id);
    }

    fn move_to_prev_sibling(&mut self) {
        self.debug("K/shift+↑ -> move to previous sibling");
        self.tree_widget.select_prev_sibling();
    }

    fn move_to_next_sibling(&mut self) {
        self.debug("J/shift+↓ -> move to next sibling");
        self.tree_widget.select_next_sibling();
    }

    fn move_up_tree(&mut self) {
        self.debug("h/← -> move up tree");
        let cur_id = self.tree_widget.selected_id;
        let Some(cur) = self.tree_widget.nodes.get(cur_id) else { return };
        if !cur.children.is_empty() && self.tree_widget.is_open(&cur_id) {
            self.tree_widget.set_open(cur_id, false);
        } else if let Some(parent_id) = cur.parent_id {
            self.tree_widget.selected_id = parent_id;
        }
    }

    fn move_into_tree(&mut self) {
        self.debug("l/→ -> move into tree");
        let cur_id = self.tree_widget.selected_id;
        let Some(cur) = self.tree_widget.nodes.get(cur_id) else { return };
        if !cur.children.is_empty() {
            if self.tree_widget.is_open(&cur_id) {
                self.tree_widget.selected_id = cur.children[0];
            } else {
                self.tree_widget.set_open(cur_id, true);
            }
        }
    }

    fn move_to_parent(&mut self) {
        self.debug("shift+H/shift+← -> move to parent");
        if let Some(cur) = self.tree_widget.nodes.get(self.tree_widget.selected_id)
            && let Some(parent_id) = cur.parent_id
        {
            self.tree_widget.selected_id = parent_id;
        }
    }

    fn move_to_first_child(&mut self) {
        self.debug("shift+L/shift+→ -> move to first child");
        let cur_id = self.tree_widget.selected_id;
        let Some(cur) = self.tree_widget.nodes.get(cur_id) else { return };
        if !cur.children.is_empty() {
            let first_child = cur.children[0];
            self.tree_widget.set_open(cur_id, true);
            self.tree_widget.selected_id = first_child;
        }
    }

    fn move_to_first_sibling(&mut self) {
        self.debug("0/^ -> move to first sibling");
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        if let Some(first_sibling) = siblings.first() {
            self.tree_widget.selected_id = *first_sibling;
        }
    }

    fn move_to_last_sibling(&mut self) {
        self.debug("$ -> move to last sibling");
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        if let Some(last_sibling) = siblings.last() {
            self.tree_widget.selected_id = *last_sibling;
        }
    }

    fn collapse_siblings(&mut self) {
        self.debug("c -> collapse current node and siblings");
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        for sibling in siblings {
            self.tree_widget.close(sibling);
        }
    }

    fn expand_siblings(&mut self) {
        self.debug("e -> expand current node and siblings");
        let siblings = self.tree_widget.siblings(self.tree_widget.selected_id);
        for sibling in siblings {
            self.tree_widget.open(sibling);
        }
    }

    fn cancel_search(&mut self) {
        self.mode = Mode::Browse;
        self.search_opened_nodes.clear();
        self.text_area.move_cursor(ratatui_textarea::CursorMove::Head);
        self.text_area.delete_line_by_end();
        self.text_area.set_cursor_style(Style::default());
        self.input_text = None;
    }

    fn edit_search_text(&mut self, key_event: KeyEvent) {
        let modified = self.text_area.input(Input::from(key_event));
        self.apply_search_text_edit(modified);
    }

    fn apply_search_text_edit(&mut self, modified: bool) {
        if !modified {
            return;
        }
        if self.text_area.lines() == ["/"] {
            self.input_text = None;
            self.tree_widget.selected_id = self.search_start_node_id;
            for node_id in self.search_opened_nodes.drain(..) {
                self.tree_widget.close(node_id);
            }
            self.info("nothing to search for");
        } else if let [text] = self.text_area.lines()
            && text.starts_with('/')
        {
            self.input_text = Some(text.clone());
            self.try_search(SearchDirection::Forward, self.search_start_node_id);
        } else if self.text_area.lines() == [""] {
            self.cancel_search();
        } else {
            // Edits that remove the `/` prefix or insert a newline (e.g. ctrl+m) are reverted.
            self.text_area.undo();
        }
    }

    fn try_search(&mut self, dir: SearchDirection, start_node_id: tree_widget::Id) {
        if let Some(text) = &self.input_text
            && let query = text.strip_prefix('/').unwrap_or(text)
            && !query.is_empty()
        {
            self.find_node_with_text(query.to_lowercase(), start_node_id, dir);
        } else {
            self.info("nothing to search for");
        }
    }

    fn find_node_with_text(&mut self, search_text: String, start_node_id: tree_widget::Id, dir: SearchDirection) {
        let Some(found_id) = self.tree_widget.find_text(&search_text, start_node_id, dir) else {
            self.warn(format!("No more matches for '{search_text}'"));
            return;
        };
        let text = self
            .tree_widget
            .nodes
            .get(found_id)
            .map(|node| node.text.clone())
            .unwrap_or_default();
        self.debug(format!("searchtext: {search_text}, {found_id:?} -> {text}"));
        self.tree_widget.selected_id = found_id;
        let newly_opened = self.tree_widget.open(found_id);
        if matches!(self.mode, Mode::Search) {
            self.search_opened_nodes.extend(newly_opened);
        }
    }

    fn image_title(&self) -> String {
        self.image_title_at(Instant::now())
    }

    fn image_title_at(&self, now: Instant) -> String {
        if let Some(grid) = self.shown_grid() {
            let pages = self.grid.layout.pages(grid.series.len());
            let page = match self.grid.layout.per_page {
                0 => 0,
                per_page => self.grid.cursor / per_page,
            };
            return match pages {
                0 | 1 => format!(" {} ", grid.title),
                _ => format!(" {}  page {}/{pages} ", grid.title, page + 1),
            };
        }
        let mut title = " Image ".to_string();
        if let Some(shown) = &self.shown_image
            && self.shown_image_frames > 1
        {
            title += &format!(" Frame {}/{} ", shown.frame + 1, self.shown_image_frames);
            if self.playback.is_some() {
                let target = self.cine_rate.fps();
                title += &format!(" ▶ {target} fps");
                match self.fps_meter.fps(now) {
                    Some(fps) if self.show_debug_info => title += &format!(" ({fps:.1})"),
                    Some(fps) if fps < f64::from(target) * SLOW_PLAYBACK_RATIO => title += &format!(" ({fps:.0})"),
                    _ => {}
                }
                if self.show_debug_info
                    && let Some(stats) = &self.last_upload
                {
                    title += &format!(" · {}", format_upload(stats));
                }
                title += " ";
            }
        }
        if let Some(decoded) = &self.decoded_image {
            if decoded.uses_voi_lut() {
                title += " VOI LUT ";
            } else if !decoded.color.is_color() {
                title += &format!(
                    " W/L {}/{} ",
                    format_window_value(decoded.window.center),
                    format_window_value(decoded.window.width)
                );
            }
            if !decoded.overlays.is_empty() {
                title += if self.hide_overlays { " overlay off " } else { " overlay " };
            }
            title += &format!(" zoom {:.1}x ", self.image_view.zoom);
        }
        title
    }

    /// Kitty images are drawn above the text, so they would cover the help overlay and the edit popup.
    fn image_covered_by_overlay(&self) -> bool {
        matches!(
            self.mode,
            Mode::Help(_)
                | Mode::Edit(_)
                | Mode::AddElement(_)
                | Mode::MultiEdit(_)
                | Mode::Send(_)
                | Mode::Anonymize(_)
                | Mode::Modifications(_)
        )
    }

    fn place_image(&mut self, out: &mut impl io::Write, image_area: Rect) {
        let _ = self.thumbs.uploaded.flush_deletes(out);
        let grid = self.shown_grid().filter(|_| !self.image_covered_by_overlay());
        match &grid {
            Some(grid) => self.place_grid(grid, out),
            None => {
                let _ = self.thumbs.uploaded.hide_placed(out);
            }
        }
        if grid.is_none()
            && self.show_image
            && self.shown_image.is_some()
            && self.image_status.is_none()
            && !self.image_covered_by_overlay()
        {
            self.image_area = Rect {
                x: image_area.x + 1,
                y: image_area.y + 1,
                width: image_area.width.saturating_sub(3),
                height: image_area.height.saturating_sub(3),
            };
            let cell_ratio = self.cell_ratio.unwrap_or(kitty_image::DEFAULT_CELL_WIDTH_OVER_HEIGHT);
            let _ = self.image.place(out, self.image_area, cell_ratio, self.image_view);
        } else if self.has_uploaded_image() {
            let _ = self.image.hide(out);
        }
    }

    fn render_image_panel(&self, area: Rect, buf: &mut Buffer) {
        let (border_style, title_style) = if matches!(self.mode, Mode::Image) {
            (theme::accent(), theme::accent())
        } else {
            (theme::border(), theme::muted())
        };
        let image_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style)
            .title(Span::styled(self.image_title(), title_style));
        let inner = image_block.inner(area);
        image_block.render(area, buf);

        if let Some(grid) = self.shown_grid() {
            self.render_grid(&grid, buf);
        } else if let Some(status) = &self.image_status
            && !inner.is_empty()
        {
            let height = (status.chars().count().div_ceil(usize::from(inner.width)) as u16).clamp(1, inner.height);
            let [status_area] = Layout::vertical([Constraint::Length(height)]).flex(Flex::Center).areas(inner);
            Paragraph::new(Span::styled(status.clone(), theme::muted()))
                .centered()
                .wrap(Wrap { trim: true })
                .render(status_area, buf);
        } else if let Some(note) = self.decoded_image.as_ref().and_then(|decoded| decoded.note.as_ref())
            && !inner.is_empty()
        {
            // The image placement leaves the last inner row free (see `place_image`).
            let note_area = Rect {
                y: inner.bottom() - 1,
                height: 1,
                ..inner
            };
            Paragraph::new(Span::styled(note.clone(), theme::muted()))
                .centered()
                .render(note_area, buf);
        }
    }
}

impl<'a> App<'a> {
    /// Labels and placeholders of the grid cells; the thumbnails are placed over the image rects by `place_grid`.
    fn render_grid(&self, grid: &GridTarget, buf: &mut Buffer) {
        let (start, end) = self.grid_page(grid.series.len());
        let centered = |text: &str, area: Rect, buf: &mut Buffer| {
            if area.is_empty() {
                return;
            }
            let height = (text.chars().count().div_ceil(usize::from(area.width)) as u16).clamp(1, area.height);
            let [text_area] = Layout::vertical([Constraint::Length(height)]).flex(Flex::Center).areas(area);
            Paragraph::new(Span::styled(text.to_string(), theme::muted()))
                .centered()
                .wrap(Wrap { trim: true })
                .render(text_area, buf);
        };
        let cells = &self.grid.layout.cells;
        for (index, (series, cell)) in grid.series[start..end].iter().zip(cells).enumerate() {
            let style = if matches!(self.mode, Mode::Image) && start + index == self.grid.cursor {
                theme::selection()
            } else {
                theme::muted()
            };
            let label = theme::truncate_with_ellipsis(&series.label, usize::from(cell.label.width));
            Paragraph::new(label).style(style).centered().render(cell.label, buf);
            let placeholder = match &series.image {
                None => Some("no image"),
                Some(key) if self.thumbs.uploaded.contains(key) => None,
                Some(key) => match self.thumbs.cache.peek(key) {
                    Some(Ok(_)) => None,
                    Some(Err(message)) => Some(message.as_str()),
                    None => Some("…"),
                },
            };
            if let Some(text) = placeholder {
                centered(text, cell.image, buf);
            }
        }
        if end < grid.series.len()
            && let Some(cell) = cells.get(end - start)
        {
            centered(&format!("+{} more", grid.series.len() - end), cell.image, buf);
        }
    }
}

impl<'a> App<'a> {
    pub fn with_config_paths(mut self, paths: Option<ConfigPaths>) -> Self {
        self.send.paths = paths;
        self
    }

    fn send_scopes(&self) -> Vec<send_popup::Scope> {
        let tree = &self.tree_widget;
        let below_selected = tree.files_below(tree.selected_id);
        send_popup::scopes(
            self.selected_file(),
            below_selected,
            &self.modified_files,
            self.dicom_data.dataset_keys(),
        )
    }

    fn open_send_popup(&mut self) {
        let scopes = self.send_scopes();
        self.mode = Mode::Send(Box::new(self.send.popup(scopes)));
    }

    fn apply_send_action(&mut self, action: SendAction) {
        let warning = match action {
            SendAction::None => None,
            SendAction::Close => {
                self.mode = Mode::Browse;
                None
            }
            SendAction::Cancel => {
                self.send.cancel();
                None
            }
            SendAction::Status(level, text) => {
                self.set_status(level, text);
                None
            }
            SendAction::Echo(receiver) => {
                self.info(format!("{}: echo…", receiver.name));
                self.send.start_echo(receiver)
            }
            SendAction::Send(receiver, keys) => {
                if let Mode::Send(popup) = &mut self.mode {
                    popup.show_progress();
                }
                self.send.start(receiver, self.dicom_data.clone(), keys)
            }
        };
        if let Some(warning) = warning {
            self.warn(format!("Cannot remember the receiver: {warning}"));
        }
    }

    fn receive_send_events(&mut self) {
        for (level, text) in self.send.poll() {
            self.set_status(level, text);
        }
    }
}

#[cfg(test)]
#[path = "app_send_tests.rs"]
mod send_tests;

#[cfg(test)]
#[path = "app_move_tests.rs"]
mod move_tests;

#[cfg(test)]
#[path = "app_anonymize_tests.rs"]
mod anonymize_tests;

#[cfg(test)]
#[path = "app_middle_image_tests.rs"]
mod middle_image_tests;

#[cfg(test)]
#[path = "app_highlight_tests.rs"]
mod highlight_tests;

#[cfg(test)]
#[path = "app_modifications_tests.rs"]
mod modifications_tests;

#[cfg(test)]
#[path = "app_grid_tests.rs"]
mod grid_tests;

impl<'a> Widget for &mut App<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let window_size = crossterm::terminal::window_size().ok();
        self.cell_pixel_size = kitty_image::cell_pixel_size(window_size.as_ref());
        self.cell_ratio = Some(kitty_image::cell_ratio(window_size));
        self.update_image(&mut io::stdout());

        buf.set_style(area, theme::base());
        let [main_area, footer_area] = self.layouted_areas(area);
        self.page_size = main_area.height.saturating_sub(2) as usize;

        let [mut list_area, image_area] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(main_area);
        if !self.show_image {
            list_area = main_area;
        }

        let (sel_idx, num_visible) = self.tree_widget.scroll_to_selection(self.page_size);

        let num_files = self.dicom_data.num_files();
        let files_label = format!(" {num_files} file{} ", if num_files == 1 { "" } else { "s" });
        let mut status = vec![];
        if let Some(search) = &self.input_text {
            status.push(Span::styled(search.clone(), theme::accent()));
            status.push(Span::styled(" · ", theme::muted()));
        }
        status.push(Span::styled(
            format!("{} · {}/{} ", self.sort_label(), sel_idx + 1, num_visible),
            theme::muted(),
        ));

        let tree_block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .padding(Padding::horizontal(1))
            .title(self.app_title())
            .title_bottom(Line::from(Span::styled(files_label, theme::muted())))
            .title_bottom(Line::from(status).right_aligned());

        let visual_rows = self.visual_rows(usize::from(list_area.height));
        self.update_highlighted_nodes();
        let tree_renderer = tree_widget::TreeWidgetRenderer::new()
            .block(tree_block)
            .selection_style(theme::selection())
            .marked(&visual_rows, theme::visual_selection(), theme::visual_selection_cursor())
            .highlighted_style(theme::modified())
            .guide_style(theme::border())
            .highlighter(theme::node_spans);
        StatefulWidget::render(tree_renderer, list_area, buf, &mut self.tree_widget);

        if self.show_image {
            self.layout_grid(image_area);
            self.render_image_panel(image_area, buf);
        }

        self.render_footer(footer_area, buf);

        // Render overlay if shown
        match self.mode {
            Mode::Help(ref mut help_overlay) => help_overlay.render(area, buf),
            Mode::Edit(ref mut tag_edit) => tag_edit.render(area, buf),
            Mode::AddElement(ref popup) => popup.render(area, buf),
            Mode::Send(ref mut popup) => popup.render(area, buf, &self.send),
            Mode::MultiEdit(ref mut multi_edit) => multi_edit.render(area, buf),
            Mode::Anonymize(ref mut dialog) => dialog.render(area, buf),
            Mode::Modifications(ref mut view) => {
                let (saved_states, data) = (&self.saved_states, &self.dicom_data);
                view.render(area, buf, &|file| file_diff(saved_states, data, file));
            }
            _ => {}
        }

        self.place_image(&mut io::stdout(), image_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::VR;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn new_app(input_path: &str) -> App<'static> {
        let param = AppParameter {
            input_path: input_path.to_string(),
            debug: false,
            image_transport: ImageTransport::Auto,
        };
        App::new(param, DicomData::load(Path::new(input_path), None).unwrap())
    }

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
            dicom_data: DicomData::load(dir, None).unwrap(),
            modified_files: TEST_FILES.iter().map(|f| f.to_string()).collect(),
            ..Default::default()
        }
    }

    fn status_text<'b>(app: &'b App) -> &'b str {
        app.status.visible(true).map_or("", |m| m.text.as_str())
    }

    fn app_with_status(show_debug_info: bool, level: StatusLevel, text: &str) -> App<'static> {
        let mut app = App {
            show_debug_info,
            ..Default::default()
        };
        app.set_status(level, text);
        app
    }

    fn render_footer_text(app: &mut App, width: u16) -> String {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        app.render_footer(area, &mut buf);
        buf.content().iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn browse_footer_shows_quit_hint() {
        let mut app = App::default();
        let wide = render_footer_text(&mut app, 200);
        assert!(wide.contains("j/k move"), "{wide}");
        assert!(wide.contains("i edit  x cut"), "{wide}");
        assert!(wide.contains("? help  Q quit"), "{wide}");

        let narrow = render_footer_text(&mut app, 40);
        assert!(narrow.contains("? help  Q quit"), "{narrow}");
        assert!(!narrow.contains("I image"), "{narrow}");
    }

    #[test]
    fn debug_status_does_not_cover_pinned_hints() {
        let mut app = app_with_status(true, StatusLevel::Debug, &"x".repeat(300));
        for width in [30, 60, 200] {
            let footer = render_footer_text(&mut app, width);
            assert!(footer.contains("? help  Q quit"), "{footer}");
            assert!(footer.trim_end().ends_with('…'), "{footer}");
            assert_eq!(footer.chars().count(), usize::from(width), "{footer}");
        }
    }

    #[test]
    fn debug_status_takes_room_from_unpinned_hints_only() {
        let mut app = app_with_status(true, StatusLevel::Debug, "Saved 2 file(s)");
        let wide = render_footer_text(&mut app, 200);
        assert!(wide.contains("j/k move"), "{wide}");
        assert!(wide.ends_with("Saved 2 file(s) "), "{wide}");

        let narrow = render_footer_text(&mut app, 50);
        assert!(narrow.contains("? help  Q quit"), "{narrow}");
        assert!(narrow.ends_with("Saved 2 file(s) "), "{narrow}");
        assert!(!narrow.contains("I image"), "{narrow}");
    }

    #[test]
    fn debug_status_is_truncated_char_safe() {
        let mut app = app_with_status(true, StatusLevel::Debug, &"ÄÖÜ".repeat(100));
        let footer = render_footer_text(&mut app, 40);
        assert!(footer.contains("? help  Q quit  ÄÖÜ"), "{footer}");
        assert!(footer.ends_with("… "), "{footer}");
    }

    #[test]
    fn info_message_is_shown_without_debug_mode() {
        let mut app = app_with_status(false, StatusLevel::Info, "Saved 2 file(s)");
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.ends_with("Saved 2 file(s) "), "{footer}");
    }

    #[test]
    fn debug_message_is_shown_only_in_debug_mode() {
        let mut app = app_with_status(false, StatusLevel::Debug, "key l pressed");
        let footer = render_footer_text(&mut app, 200);
        assert!(!footer.contains("key l pressed"), "{footer}");
        assert!(footer.contains("? help  Q quit"), "{footer}");

        app.show_debug_info = true;
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.ends_with("key l pressed "), "{footer}");
    }

    #[test]
    fn debug_message_does_not_hide_earlier_relevant_message() {
        let mut app = app_with_status(false, StatusLevel::Warning, "No match for 'x'");
        app.debug("searchtext: x");
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.ends_with("No match for 'x' "), "{footer}");
    }

    #[test]
    fn status_message_is_colored_by_level() {
        let area = Rect::new(0, 0, 100, 1);
        for (level, color) in [
            (StatusLevel::Error, theme::RED),
            (StatusLevel::Warning, theme::YELLOW),
            (StatusLevel::Info, theme::FG),
        ] {
            let mut app = app_with_status(false, level, "message");
            let mut buf = Buffer::empty(area);
            app.render_footer(area, &mut buf);
            let last_char = &buf[(area.right() - 2, 0)];
            assert_eq!(last_char.symbol(), "e");
            assert_eq!(last_char.fg, color, "{level:?}");
        }
    }

    #[test]
    fn quit_warning_is_shown_without_debug_mode() {
        let mut app = app_with_modified_file();
        press(&mut app, KeyCode::Char('Q'));
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.contains("1 modified file(s) not saved. Press Q again"), "{footer}");
        assert_eq!(app.status.visible(false).map(|m| m.level), Some(StatusLevel::Warning));
    }

    #[test]
    fn next_key_press_in_browse_mode_clears_status_message() {
        let mut app = search_app();
        app.save_modified_files();
        assert_eq!(status_text(&app), "No modified files to save");

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.status.visible(false), None);
        assert_eq!(status_text(&app), "down");
    }

    fn app_with_modified_file() -> App<'static> {
        App {
            modified_files: BTreeSet::from(["a.dcm".to_string()]),
            ..Default::default()
        }
    }

    #[test]
    fn q_and_esc_do_not_quit_in_browse_mode() {
        let mut app = App::default();
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.exit);
        assert!(matches!(app.mode, Mode::Browse));
    }

    #[test]
    fn shift_q_quits_without_modified_files() {
        let mut app = App::default();
        press(&mut app, KeyCode::Char('Q'));
        assert!(app.exit);
    }

    #[test]
    fn shift_q_with_modified_files_quits_only_when_pressed_twice() {
        let mut app = app_with_modified_file();
        press(&mut app, KeyCode::Char('Q'));
        assert!(!app.exit);
        assert_eq!(
            status_text(&app),
            "1 modified file(s) not saved. Press Q again to discard changes and quit, w to save"
        );
        press(&mut app, KeyCode::Char('Q'));
        assert!(app.exit);
    }

    #[test]
    fn other_key_resets_quit_confirmation() {
        let mut app = app_with_modified_file();
        press(&mut app, KeyCode::Char('Q'));
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Char('Q'));
        assert!(!app.exit);
    }

    #[test]
    fn save_clears_modified_files_on_success() {
        let dir = temp_copy_of_testdata("save-ok");
        let mut app = app_with_all_files_modified(&dir);

        app.save_modified_files();

        assert!(app.modified_files.is_empty());
        assert_eq!(status_text(&app), "Saved 2 file(s)");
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
            status_text(&app).starts_with("Saved 1 of 2 file(s), failed: test.dcm ("),
            "{}",
            status_text(&app)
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
        assert_eq!(status_text(&app), "Saved 2 of 3 file(s), failed: missing.dcm (file not loaded)");
        fs::remove_dir_all(&dir).unwrap();
    }

    fn key(file: &str, frame: u32) -> ImageKey {
        ImageKey {
            file: file.to_string(),
            frame,
        }
    }

    #[test]
    fn image_action_loads_only_when_selected_file_or_frame_changes() {
        let a0 = key("a.dcm", 0);
        assert_eq!(image_action(true, None, Some(a0.clone())), ImageAction::Load(a0.clone()));
        assert_eq!(image_action(true, Some(&a0), Some(a0.clone())), ImageAction::Keep);
        assert_eq!(
            image_action(true, Some(&a0), Some(key("b.dcm", 0))),
            ImageAction::Load(key("b.dcm", 0))
        );
        assert_eq!(
            image_action(true, Some(&a0), Some(key("a.dcm", 2))),
            ImageAction::Load(key("a.dcm", 2))
        );
    }

    #[test]
    fn image_panel_shows_note_below_the_image() {
        let mut app = shown_image_app();
        app.decoded_image.as_mut().unwrap().note = Some("VOI LUT sequence not supported".to_string());
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 40, 11));
        assert!(rows[9].contains("VOI LUT sequence not supported"), "{rows:#?}");
        let above: String = rows[1..9].concat();
        assert!(!above.contains("VOI"), "{rows:#?}");

        app.image_status = Some("No pixel data".to_string());
        let text = render_image_panel_rows(&app, Rect::new(0, 0, 40, 11)).concat();
        assert!(!text.contains("VOI"), "{text}");
    }

    #[test]
    fn image_action_clears_when_hidden_or_no_file_selected() {
        let a0 = key("a.dcm", 0);
        assert_eq!(image_action(false, Some(&a0), Some(a0.clone())), ImageAction::Clear);
        assert_eq!(image_action(true, Some(&a0), None), ImageAction::Clear);
        assert_eq!(image_action(false, None, Some(a0)), ImageAction::Keep);
        assert_eq!(image_action(true, None, None), ImageAction::Keep);
    }

    fn render_image_panel_rows(app: &App, area: Rect) -> Vec<String> {
        let mut buf = Buffer::empty(area);
        app.render_image_panel(area, &mut buf);
        (area.top()..area.bottom())
            .map(|y| (area.left()..area.right()).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn image_panel_shows_image_status_but_not_status_message() {
        let mut app = App {
            show_image: true,
            image_status: Some("No pixel data".to_string()),
            ..Default::default()
        };
        app.info("Saved 2 file(s)");
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 40, 11));
        let text = rows.concat();
        assert!(!text.contains("Saved 2 file(s)"), "{text}");
        assert!(rows[5].contains("No pixel data"), "{rows:#?}");
    }

    #[test]
    fn image_panel_is_empty_without_image_status() {
        let mut app = App {
            show_image: true,
            ..Default::default()
        };
        app.info("Saved 2 file(s)");
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 40, 11));
        let inner: String = rows[1..rows.len() - 1].iter().map(|row| row.trim_matches('│')).collect();
        assert!(inner.trim().is_empty(), "{rows:#?}");
    }

    #[test]
    fn image_panel_wraps_long_image_status() {
        let app = App {
            show_image: true,
            image_status: Some("Image not supported: compressed transfer syntax".to_string()),
            ..Default::default()
        };
        let text = render_image_panel_rows(&app, Rect::new(0, 0, 22, 8)).concat();
        for word in ["Image", "supported:", "compressed", "transfer", "syntax"] {
            assert!(text.contains(word), "{word} missing in {text}");
        }
    }

    fn image_app() -> App<'static> {
        let dicom_data = DicomData::load(Path::new("testdata"), None).unwrap();
        let tree_widget = dicom_data.tree_sorted_by_filename();
        App {
            dicom_data,
            tree_widget,
            show_image: true,
            ..Default::default()
        }
    }

    fn tag_nodes_of(app: &App, filename: &str) -> Vec<tree_widget::Id> {
        app.tree_widget
            .nodes
            .iter()
            .filter(|(_, node)| node.source.as_ref().is_some_and(|s| &*s.filename == filename))
            .map(|(id, _)| id)
            .collect()
    }

    fn select_and_update(app: &mut App, id: tree_widget::Id) -> Vec<u8> {
        app.tree_widget.selected_id = id;
        let mut out = Vec::new();
        app.update_image(&mut out);
        out
    }

    #[test]
    fn image_is_not_reloaded_when_moving_within_one_file() {
        let mut app = image_app();
        let nodes = tag_nodes_of(&app, "test.dcm");
        assert!(nodes.len() > 1);

        select_and_update(&mut app, nodes[0]);
        assert_eq!(app.shown_image_file(), Some("test.dcm"));

        assert!(select_and_update(&mut app, nodes[1]).is_empty());
        assert_eq!(app.shown_image_file(), Some("test.dcm"));
    }

    #[test]
    fn image_is_reloaded_for_another_file() {
        let mut app = image_app();
        let first = tag_nodes_of(&app, "test.dcm")[0];
        let second = tag_nodes_of(&app, "test2.dcm")[0];

        select_and_update(&mut app, first);
        select_and_update(&mut app, second);

        assert_eq!(app.shown_image_file(), Some("test2.dcm"));
    }

    #[test]
    fn image_is_reloaded_after_edit_undo_and_redo() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        select_and_update(&mut app, node_id);
        let source = app.tree_widget.nodes[node_id].source.as_ref().unwrap();
        let element = app
            .dicom_data
            .dicom_obj_for_source(source)
            .unwrap()
            .element(source.tag)
            .unwrap()
            .clone();
        let filename = source.filename.to_string();

        app.execute_cmd(Box::new(BatchEditCmd::single(filename, element.clone(), element)));
        assert_eq!(app.shown_image_file(), None);
        select_and_update(&mut app, node_id);

        app.undo_cmd();
        assert_eq!(app.shown_image_file(), None);
        select_and_update(&mut app, node_id);

        app.redo_cmd();
        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn image_is_reloaded_after_sort_order_change() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        select_and_update(&mut app, node_id);

        app.sort_by_tag(0);

        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn image_is_cleared_when_toggled_off() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        select_and_update(&mut app, node_id);

        app.toggle_images();
        let selected_id = app.tree_widget.selected_id;
        let out = select_and_update(&mut app, selected_id);

        assert_eq!(status_text(&app), "Images toggled to: false");
        assert!(!out.is_empty());
        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn decoded_image_is_cached_for_the_shown_file() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        assert!(!select_and_update(&mut app, node_id).is_empty());

        let decoded = app.decoded_image.as_ref().expect("test.dcm should decode");
        let dataset = app.dicom_data.full_dataset("test.dcm").unwrap();
        assert_eq!(
            decoded,
            &DecodedImage::from_dataset_frame(PixelSource::file(&dataset, None), 0).unwrap()
        );

        app.invalidate_image();
        assert_eq!(app.decoded_image, None);
    }

    #[test]
    fn set_window_rewindows_and_uploads_cached_frame() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        let initial_upload = select_and_update(&mut app, node_id);
        let frame = app.decoded_image.as_ref().unwrap().frame.clone();

        let window = Window {
            center: 100.0,
            width: 50.0,
        };
        let mut out = Vec::new();
        app.set_window(window, &mut out);

        let decoded = app.decoded_image.as_ref().unwrap();
        assert_eq!(decoded.window, window);
        assert_eq!(decoded.frame, frame);
        assert!(!out.is_empty());
        assert_ne!(out, initial_upload);
        assert_eq!(app.shown_image_file(), Some("test.dcm"));
    }

    #[test]
    fn set_window_without_image_does_nothing() {
        let mut app = image_app();
        let mut out = Vec::new();
        app.set_window(Window { center: 0.0, width: 1.0 }, &mut out);
        assert!(out.is_empty());
        assert_eq!(app.decoded_image, None);
    }

    fn shown_image_app() -> App<'static> {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        select_and_update(&mut app, node_id);
        assert!(app.decoded_image.is_some(), "test.dcm should decode");
        app
    }

    fn update(app: &mut App) -> String {
        let mut out = Vec::new();
        app.update_image(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn window(app: &App) -> Window {
        app.decoded_image.as_ref().unwrap().window
    }

    fn set_series(app: &mut App, filename: &str, uid: &str) {
        let source = TagSource {
            tag: tags::SERIES_INSTANCE_UID,
            filename: filename.into(),
        };
        let dataset = app.dicom_data.dicom_obj_for_source_mut(&source).unwrap();
        dataset.put(dicom_core::DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            dicom_core::PrimitiveValue::from(uid),
        ));
        mark_trees_outdated(app);
    }

    #[test]
    fn window_keys_switch_from_voi_lut_to_window() {
        use dicom_core::{DataElement, PrimitiveValue, value::DataSetSequence};
        let mut obj = InMemDicomObject::new_empty();
        for (tag, value) in [(tags::ROWS, 1u16), (tags::COLUMNS, 2), (tags::BITS_ALLOCATED, 8)] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
        }
        obj.put(DataElement::new(tags::PIXEL_DATA, VR::OB, PrimitiveValue::U8([10, 20][..].into())));
        let lut = InMemDicomObject::from_element_iter([
            DataElement::new(tags::LUT_DESCRIPTOR, VR::US, PrimitiveValue::U16([2, 10, 8][..].into())),
            DataElement::new(tags::LUT_DATA, VR::OW, PrimitiveValue::U16([0, 255][..].into())),
        ]);
        obj.put(DataElement::new(tags::VOILUT_SEQUENCE, VR::SQ, DataSetSequence::from(vec![lut])));
        let mut app = App {
            show_image: true,
            mode: Mode::Image,
            decoded_image: Some(DecodedImage::from_dataset_frame(PixelSource::native(&obj), 0).unwrap()),
            ..Default::default()
        };
        assert!(
            app.image_title().contains(" VOI LUT ") && !app.image_title().contains("W/L"),
            "{}",
            app.image_title()
        );

        press(&mut app, KeyCode::Char('L'));
        let window = app.pending_window.take().unwrap();
        assert_eq!(window.center, app.decoded_image.as_ref().unwrap().default_window.center);
        app.set_window(window, &mut Vec::new());
        assert!(
            app.image_title().contains("W/L") && !app.image_title().contains("VOI LUT"),
            "{}",
            app.image_title()
        );

        press(&mut app, KeyCode::Char('a'));
        let window = app.pending_window.take().unwrap();
        app.set_window(window, &mut Vec::new());
        assert!(app.image_title().contains(" VOI LUT "), "{}", app.image_title());
    }

    #[test]
    fn window_keys_do_nothing_for_color_images() {
        let window = Window {
            center: 128.0,
            width: 256.0,
        };
        let mut app = App {
            show_image: true,
            mode: Mode::Image,
            decoded_image: Some(DecodedImage {
                frame: kitty_image::RawFrame {
                    width: 1,
                    height: 1,
                    values: vec![1.0, 2.0, 3.0],
                },
                window,
                default_window: window,
                invert: false,
                color: kitty_image::ColorModel::Rgb,
                voi_function: kitty_image::VoiFunction::Linear,
                voi_lut: None,
                note: None,
                overlays: Vec::new(),
            }),
            ..Default::default()
        };
        for key in [KeyCode::Char('L'), KeyCode::Char('K'), KeyCode::Char('a')] {
            press(&mut app, key);
            assert_eq!(app.pending_window, None);
            assert_eq!(status_text(&app), COLOR_WINDOW_INFO);
        }
        assert!(!app.image_title().contains("W/L"), "{}", app.image_title());
        assert!(app.image_title().contains("zoom 1.0x"), "{}", app.image_title());
    }

    fn place(app: &mut App) -> String {
        let mut out = Vec::new();
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn help_overlay_hides_image_placement_and_restores_it_without_upload() {
        for enter_image_mode in [false, true] {
            let mut app = shown_image_app();
            if enter_image_mode {
                press(&mut app, KeyCode::Tab);
            }
            assert!(place(&mut app).contains("a=p"));

            press(&mut app, KeyCode::Char('?'));
            assert!(matches!(app.mode, Mode::Help(_)));
            assert!(update(&mut app).is_empty());
            let hidden = place(&mut app);
            assert!(!hidden.contains("a=p"), "{hidden:?}");
            assert!(hidden.contains("a=d,d=i,"), "{hidden:?}");

            press(&mut app, KeyCode::Esc);
            assert!(update(&mut app).is_empty());
            let restored = place(&mut app);
            assert!(restored.contains("a=p") && !restored.contains("a=t"), "{restored:?}");
            assert_eq!(matches!(app.mode, Mode::Image), enter_image_mode);
        }
    }

    #[test]
    fn edit_popup_hides_image_placement() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::Edit(_)));
        let hidden = place(&mut app);
        assert!(!hidden.contains("a=p") && hidden.contains("a=d,d=i,"), "{hidden:?}");

        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Browse));
        assert!(update(&mut app).is_empty());
        let restored = place(&mut app);
        assert!(restored.contains("a=p") && !restored.contains("a=t"), "{restored:?}");
    }

    #[test]
    fn new_app_shows_images_without_uploading_before_first_render() {
        let app = new_app("testdata");
        assert!(app.show_image);
        assert!(!app.has_uploaded_image());
        assert_eq!(app.shown_image, None);
    }

    #[test]
    fn new_app_selects_the_first_file_so_its_image_is_shown() {
        let app = new_app("testdata");
        assert_eq!(app.tree_widget.nodes[app.tree_widget.selected_id].text, "test.dcm");
        assert_eq!(app.selected_file(), Some("test.dcm"));

        let app = new_app("testdata/test2.dcm");
        assert_ne!(app.tree_widget.selected_id, app.tree_widget.root_id);
        assert_eq!(app.selected_file(), Some("test2.dcm"));
    }

    #[test]
    fn tab_enters_image_mode_only_when_an_image_is_shown() {
        let mut app = App::default();
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Browse));

        let mut app = image_app();
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(status_text(&app), "No image shown (toggle with I)");

        let mut app = shown_image_app();
        app.show_image = false;
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Browse));

        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Image));
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Browse));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Browse));
    }

    #[test]
    fn image_mode_keeps_help_toggle_and_quit() {
        let mut app = shown_image_app();
        let selected_id = app.tree_widget.selected_id;
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.tree_widget.selected_id, selected_id);

        press(&mut app, KeyCode::Char('?'));
        assert!(matches!(app.mode, Mode::Help(_)));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Image));

        press(&mut app, KeyCode::Char('I'));
        assert!(!app.show_image);
        assert!(matches!(app.mode, Mode::Browse));

        press(&mut app, KeyCode::Char('I'));
        update(&mut app);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('Q'));
        assert!(app.exit);
    }

    #[test]
    fn window_keys_rewindow_and_upload_the_cached_frame() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        let frame = app.decoded_image.as_ref().unwrap().frame.clone();

        for (key, center_steps, width_steps) in [('L', 0.0, 1.0), ('H', 0.0, -1.0), ('K', 1.0, 0.0), ('J', -1.0, 0.0)] {
            let before = window(&app);
            let step = (before.width * WINDOW_STEP_FRACTION).round().max(1.0);
            let expected = Window {
                center: before.center + center_steps * step,
                width: before.width + width_steps * step,
            };
            press(&mut app, KeyCode::Char(key));
            let out = update(&mut app);
            assert!(out.contains("a=t"), "{key}: no upload");
            assert_eq!(window(&app), expected, "{key}");
            assert_eq!(app.decoded_image.as_ref().unwrap().frame, frame);
            assert_eq!(app.shown_image_file(), Some("test.dcm"));
        }
    }

    #[test]
    fn window_width_stays_at_least_one() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        for _ in 0..200 {
            press(&mut app, KeyCode::Char('H'));
        }
        update(&mut app);
        assert_eq!(window(&app).width, 1.0);
    }

    #[test]
    fn zoom_and_pan_keys_only_replace_the_placement() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        let mut out = Vec::new();
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        let full = String::from_utf8(out).unwrap();
        assert!(full.contains("a=p"), "{full:?}");

        press(&mut app, KeyCode::Char('+'));
        press(&mut app, KeyCode::Char('='));
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.image_view.zoom, ZOOM_STEP * ZOOM_STEP);
        assert!(app.image_view.pan_x > 0.0, "{:?}", app.image_view);
        assert!(update(&mut app).is_empty());

        let mut out = Vec::new();
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        let zoomed = String::from_utf8(out).unwrap();
        assert!(zoomed.contains("a=p") && !zoomed.contains("a=t"), "{zoomed:?}");
        assert_ne!(zoomed, full);

        press(&mut app, KeyCode::Char('-'));
        press(&mut app, KeyCode::Char('-'));
        press(&mut app, KeyCode::Char('-'));
        assert_eq!(app.image_view, ImageView::default());

        press(&mut app, KeyCode::Char('+'));
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.image_view, ImageView::default());
    }

    #[test]
    fn pan_is_clamped_to_the_image() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        app.place_image(&mut Vec::new(), Rect::new(40, 0, 40, 40));
        press(&mut app, KeyCode::Char('+'));
        for _ in 0..100 {
            press(&mut app, KeyCode::Char('h'));
        }
        let pan_x = app.image_view.pan_x;
        assert!(pan_x < 0.0);
        press(&mut app, KeyCode::Char('l'));
        assert!(app.image_view.pan_x > pan_x);
    }

    #[test]
    fn a_resets_the_window() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        let initial = window(&app);
        press(&mut app, KeyCode::Char('L'));
        press(&mut app, KeyCode::Char('K'));
        update(&mut app);
        assert_ne!(window(&app), initial);

        press(&mut app, KeyCode::Char('a'));
        assert!(update(&mut app).contains("a=t"));
        assert_eq!(window(&app), initial);
        assert_eq!(app.user_window, None);
    }

    #[test]
    fn user_window_is_kept_within_the_series_only() {
        let mut app = image_app();
        set_series(&mut app, "test.dcm", "1.2.3");
        set_series(&mut app, "test2.dcm", "1.2.3");
        let first = tag_nodes_of(&app, "test.dcm")[0];
        let second = tag_nodes_of(&app, "test2.dcm")[0];
        select_and_update(&mut app, second);
        let second_default = window(&app);
        select_and_update(&mut app, first);

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('L'));
        press(&mut app, KeyCode::Char('+'));
        update(&mut app);
        let adjusted = window(&app);
        press(&mut app, KeyCode::Tab);

        select_and_update(&mut app, second);
        assert_eq!(window(&app), adjusted);
        assert_eq!(app.image_view, ImageView::default());

        set_series(&mut app, "test.dcm", "4.5.6");
        select_and_update(&mut app, first);
        assert_eq!(window(&app), app.decoded_image.as_ref().unwrap().default_window);
        assert_eq!(app.user_window, None);

        select_and_update(&mut app, second);
        assert_eq!(window(&app), second_default);
    }

    fn remove_series(app: &mut App, filename: &str) {
        let source = TagSource {
            tag: tags::SERIES_INSTANCE_UID,
            filename: filename.into(),
        };
        app.dicom_data
            .dicom_obj_for_source_mut(&source)
            .unwrap()
            .remove_element(tags::SERIES_INSTANCE_UID);
        mark_trees_outdated(app);
    }

    fn edit_without_change(app: &mut App, node_id: tree_widget::Id) {
        let source = app.tree_widget.nodes[node_id].source.as_ref().unwrap();
        let element = app
            .dicom_data
            .dicom_obj_for_source(source)
            .unwrap()
            .element(source.tag)
            .unwrap()
            .clone();
        let filename = source.filename.to_string();
        app.execute_cmd(Box::new(BatchEditCmd::single(filename, element.clone(), element)));
    }

    #[test]
    fn user_window_without_series_is_kept_for_the_same_file_only() {
        let mut app = image_app();
        remove_series(&mut app, "test.dcm");
        remove_series(&mut app, "test2.dcm");
        let first = tag_nodes_of(&app, "test.dcm")[0];
        let second = tag_nodes_of(&app, "test2.dcm")[0];
        select_and_update(&mut app, first);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('L'));
        update(&mut app);
        let adjusted = window(&app);
        press(&mut app, KeyCode::Tab);

        edit_without_change(&mut app, first);
        select_and_update(&mut app, first);
        assert_eq!(window(&app), adjusted);
        app.undo_cmd();
        select_and_update(&mut app, first);
        assert_eq!(window(&app), adjusted);
        app.redo_cmd();
        select_and_update(&mut app, first);
        assert_eq!(window(&app), adjusted);

        select_and_update(&mut app, second);
        assert_eq!(window(&app), app.decoded_image.as_ref().unwrap().default_window);
        assert_eq!(app.user_window, None);
    }

    #[test]
    fn footer_shows_image_hints_in_image_mode() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.contains("h/j/k/l pan"), "{footer}");
        assert!(footer.contains("H/L width") && footer.contains("J/K level"), "{footer}");
        assert!(footer.contains("? help  Q quit"), "{footer}");
        assert!(!footer.contains("i edit"), "{footer}");

        let narrow = render_footer_text(&mut app, 30);
        assert!(narrow.contains("? help  Q quit"), "{narrow}");
    }

    #[test]
    fn footer_shows_frame_hints_only_for_multi_frame_images() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.shown_image_frames, 1);
        let single = render_footer_text(&mut app, 200);
        assert!(!single.contains("space play"), "{single}");
        assert!(!single.contains(",/. frame"), "{single}");

        app.shown_image_frames = 3;
        let multi = render_footer_text(&mut app, 200);
        assert!(multi.contains("space play"), "{multi}");
        assert!(multi.contains(",/. frame"), "{multi}");
    }

    #[test]
    fn image_title_shows_window_and_zoom() {
        let mut app = shown_image_app();
        app.set_window(
            Window {
                center: 40.0,
                width: 400.5,
            },
            &mut Vec::new(),
        );
        app.image_view.zoom = 2.0;
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 60, 10));
        assert!(rows[0].contains("Image  W/L 40/400.5  zoom 2.0x"), "{rows:#?}");

        let app = App {
            show_image: true,
            ..Default::default()
        };
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 60, 10));
        assert!(rows[0].contains(" Image ") && !rows[0].contains("W/L"), "{rows:#?}");
    }

    #[test]
    fn overlay_key_toggles_overlays_and_reuploads() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Char('o'));
        assert!(app.hide_overlays && !app.reupload_image, "nothing to re-upload without overlays");
        assert_eq!(update(&mut app), "");
        press(&mut app, KeyCode::Char('o'));
        assert!(!app.hide_overlays);

        app.decoded_image.as_mut().unwrap().overlays = vec![kitty_image::OverlayLayer {
            group: 0x6000,
            pixels: vec![0],
        }];
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 80, 10));
        assert!(rows[0].contains(" overlay ") && !rows[0].contains("overlay off"), "{rows:#?}");
        let visible = app.decoded_image.as_ref().unwrap().to_rgb_with(true);

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('o'));
        assert!(app.hide_overlays && matches!(app.mode, Mode::Image));
        assert_eq!(status_text(&app), "Overlays toggled to: false");
        assert!(!update(&mut app).is_empty(), "the image is uploaded again");
        assert_eq!(update(&mut app), "", "only once");
        assert_ne!(app.decoded_image.as_ref().unwrap().to_rgb_with(!app.hide_overlays), visible);
        let rows = render_image_panel_rows(&app, Rect::new(0, 0, 80, 10));
        assert!(rows[0].contains("overlay off"), "{rows:#?}");
    }

    #[test]
    fn uppercase_o_does_not_toggle_overlays() {
        let mut app = shown_image_app();
        press(&mut app, KeyCode::Char('O'));
        assert!(!app.hide_overlays);
        press(&mut app, KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Image));
        press(&mut app, KeyCode::Char('O'));
        assert!(!app.hide_overlays && matches!(app.mode, Mode::Image));
    }

    #[test]
    fn file_and_group_nodes_show_the_image_of_their_file() {
        let mut app = image_app();
        let root_id = app.tree_widget.root_id;
        let file_nodes = app.tree_widget.nodes[root_id].children.clone();
        assert_eq!(file_nodes.len(), 2);
        let second_file = file_nodes[1];
        let group = app.tree_widget.nodes[second_file].children[0];
        assert!(app.tree_widget.nodes[second_file].source.is_none() && app.tree_widget.nodes[group].source.is_none());

        select_and_update(&mut app, second_file);
        assert_eq!(app.shown_image_file(), Some("test2.dcm"));
        assert!(app.decoded_image.is_some());
        select_and_update(&mut app, file_nodes[0]);
        assert_eq!(app.shown_image_file(), Some("test.dcm"));
        select_and_update(&mut app, group);
        assert_eq!(app.shown_image_file(), Some("test2.dcm"));
        select_and_update(&mut app, root_id);
        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn tag_header_node_shows_the_image_of_the_middle_file_of_its_series() {
        let mut app = image_app();
        make_single_series(&mut app);
        set_element(&mut app, "test.dcm", tags::INSTANCE_NUMBER, VR::IS, "1");
        set_element(&mut app, "test2.dcm", tags::INSTANCE_NUMBER, VR::IS, "2");
        app.sort_by_tag(0);
        let tree = &app.tree_widget;
        let header = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.source.is_none() && node.children.len() == 2 && node.children.iter().all(|&child| tree.nodes[child].source.is_some())
            })
            .map(|(id, _)| id)
            .unwrap();

        assert_eq!(
            tree.nodes[tree.nodes[header].children[0]]
                .source
                .as_ref()
                .unwrap()
                .filename
                .as_ref(),
            "test.dcm"
        );

        select_and_update(&mut app, header);
        assert_eq!(app.shown_image_file(), Some("test2.dcm"));

        let root_id = app.tree_widget.root_id;
        select_and_update(&mut app, root_id);
        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn image_and_status_are_cleared_for_node_without_file() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        select_and_update(&mut app, node_id);
        app.image_status = Some("stale".to_string());

        let root_id = app.tree_widget.root_id;
        select_and_update(&mut app, root_id);

        assert_eq!(app.shown_image_file(), None);
        assert_eq!(app.image_status, None);
    }

    #[test]
    fn no_image_is_uploaded_or_placed_before_one_is_shown() {
        let mut app = new_app("testdata");
        assert!(!app.has_uploaded_image());
        app.tree_widget.selected_id = app.tree_widget.root_id;

        let mut out = Vec::new();
        app.update_image(&mut out);
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        app.show_image = true;
        app.shown_image = Some(key("test.dcm", 0));
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        assert!(out.is_empty(), "{:?}", String::from_utf8_lossy(&out));

        app.shown_image = None;
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        let upload = String::from_utf8(select_and_update(&mut app, node_id)).unwrap();
        assert!(upload.starts_with("\x1b_Ga=t,"), "{upload:?}");
        let mut out = Vec::new();
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        assert!(String::from_utf8(out).unwrap().contains("a=p"));

        let root_id = app.tree_widget.root_id;
        assert!(select_and_update(&mut app, root_id).starts_with(b"\x1b_Ga=d"));
        assert!(!app.has_uploaded_image());
        let mut out = Vec::new();
        app.place_image(&mut out, Rect::new(40, 0, 40, 40));
        assert!(out.is_empty());
    }

    #[test]
    fn save_without_modified_files_reports_nothing_to_save() {
        let mut app = App::default();

        app.save_modified_files();

        assert_eq!(status_text(&app), "No modified files to save");
    }

    fn search_app() -> App<'static> {
        let dicom_data = DicomData::load(Path::new("testdata"), None).unwrap();
        let mut tree_widget = dicom_data.tree_sorted_by_filename();
        tree_widget.open(tree_widget.root_id);
        App {
            dicom_data,
            tree_widget,
            ..Default::default()
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_text(app: &mut App, text: &str) {
        text.chars().for_each(|c| press(app, KeyCode::Char(c)));
    }

    fn search_line(app: &App) -> String {
        app.text_area.lines().join("\n")
    }

    #[test]
    fn backspace_on_empty_search_leaves_search_like_esc() {
        let mut app = search_app();
        type_text(&mut app, "/");
        assert!(matches!(app.mode, Mode::Search));

        press(&mut app, KeyCode::Backspace);

        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(app.input_text, None);
        assert_eq!(search_line(&app), "");
    }

    #[test]
    fn deleting_typed_query_keeps_search_until_backspace_on_prefix() {
        let mut app = search_app();
        type_text(&mut app, "/ab");
        assert_eq!(app.input_text.as_deref(), Some("/ab"));

        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        assert!(matches!(app.mode, Mode::Search));
        assert_eq!(search_line(&app), "/");

        press(&mut app, KeyCode::Backspace);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(app.input_text, None);
        assert_eq!(search_line(&app), "");
    }

    #[test]
    fn search_prefix_cannot_be_removed_or_preceded() {
        let mut app = search_app();
        type_text(&mut app, "/ab");

        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Delete);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL));

        assert!(matches!(app.mode, Mode::Search));
        assert_eq!(search_line(&app), "/ab");
        assert_eq!(app.input_text.as_deref(), Some("/ab"));
    }

    #[test]
    fn paste_into_search_inserts_first_line_and_searches() {
        let mut app = search_app();
        type_text(&mut app, "/");

        app.handle_paste("ab\ncd");

        assert!(matches!(app.mode, Mode::Search));
        assert_eq!(search_line(&app), "/ab");
        assert_eq!(app.input_text.as_deref(), Some("/ab"));
    }

    #[test]
    fn paste_in_browse_mode_is_ignored() {
        let mut app = search_app();

        app.handle_paste("q/1");

        assert!(matches!(app.mode, Mode::Browse));
        assert!(!app.exit);
        assert_eq!(search_line(&app), "");
    }

    #[test]
    fn esc_clears_and_enter_keeps_search_text() {
        let mut app = search_app();
        type_text(&mut app, "/ab");
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(app.input_text, None);

        type_text(&mut app, "/cd");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(app.input_text.as_deref(), Some("/cd"));

        type_text(&mut app, "/");
        assert_eq!(search_line(&app), "/cd");
    }

    #[test]
    fn enter_on_empty_search_leaves_without_search_text() {
        let mut app = search_app();
        type_text(&mut app, "/a");
        press(&mut app, KeyCode::Backspace);

        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(app.input_text, None);
    }

    #[test]
    fn emptied_query_returns_selection_to_search_start() {
        let mut app = search_app();
        let start_id = app.tree_widget.selected_id;
        type_text(&mut app, "/0008");
        assert_ne!(app.tree_widget.selected_id, start_id);

        (0..4).for_each(|_| press(&mut app, KeyCode::Backspace));

        assert!(matches!(app.mode, Mode::Search));
        assert_eq!(search_line(&app), "/");
        assert_eq!(app.input_text, None);
        assert_eq!(app.tree_widget.selected_id, start_id);
        assert_eq!(status_text(&app), "nothing to search for");
    }

    fn open_nodes_sorted(app: &App) -> Vec<tree_widget::Id> {
        let mut ids: Vec<_> = app.tree_widget.open_ids().collect();
        ids.sort();
        ids
    }

    fn first_file_node(app: &App) -> tree_widget::Id {
        app.tree_widget.nodes[app.tree_widget.root_id].children[0]
    }

    #[test]
    fn emptied_query_closes_nodes_opened_by_search_but_keeps_user_opened_nodes() {
        let mut app = search_app();
        let file_id = first_file_node(&app);
        app.tree_widget.open(file_id);
        let open_before = open_nodes_sorted(&app);

        type_text(&mut app, "/0010");
        let found_id = app.tree_widget.selected_id;
        assert_ne!(found_id, app.tree_widget.root_id);
        assert_ne!(open_nodes_sorted(&app), open_before);

        (0..4).for_each(|_| press(&mut app, KeyCode::Backspace));

        assert_eq!(app.tree_widget.selected_id, app.tree_widget.root_id);
        assert_eq!(open_nodes_sorted(&app), open_before);
        assert!(app.tree_widget.is_open(&file_id));
    }

    #[test]
    fn enter_keeps_nodes_opened_by_search() {
        let mut app = search_app();
        type_text(&mut app, "/0010");
        let found_id = app.tree_widget.selected_id;
        let open_after_search = open_nodes_sorted(&app);

        press(&mut app, KeyCode::Enter);
        assert!(app.search_opened_nodes.is_empty());

        assert_eq!(app.tree_widget.selected_id, found_id);
        assert_eq!(open_nodes_sorted(&app), open_after_search);

        type_text(&mut app, "/");
        assert_eq!(search_line(&app), "/0010");
        (0..4).for_each(|_| press(&mut app, KeyCode::Backspace));
        assert_eq!(app.tree_widget.selected_id, found_id);
        assert_eq!(open_nodes_sorted(&app), open_after_search);
    }

    #[test]
    fn next_in_browse_mode_does_not_track_opened_nodes() {
        let mut app = search_app();
        app.input_text = Some("/0010".to_string());

        press(&mut app, KeyCode::Char('n'));

        assert_ne!(app.tree_widget.selected_id, app.tree_widget.root_id);
        assert!(app.search_opened_nodes.is_empty());
    }

    #[test]
    fn stale_selection_does_not_panic_in_search_and_navigation() {
        let mut app = search_app();
        let file_id = first_file_node(&app);
        let stale_id = app.tree_widget.add_child("stale", file_id, None);
        app.tree_widget.nodes.remove(stale_id);
        app.tree_widget.selected_id = stale_id;
        app.input_text = Some("/0010".to_string());

        for code in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Char('h'), KeyCode::Char('l')] {
            press(&mut app, code);
        }
        for code in [KeyCode::Char('H'), KeyCode::Char('L'), KeyCode::Char('J'), KeyCode::Char('K')] {
            press(&mut app, code);
        }

        assert_eq!(app.tree_widget.selected_id, stale_id);
        assert!(status_text(&app).starts_with("K/shift+"));
    }

    #[test]
    fn next_without_search_text_reports_nothing_to_search_for() {
        let mut app = search_app();
        let start_id = app.tree_widget.selected_id;

        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.tree_widget.selected_id, start_id);
        assert_eq!(status_text(&app), "nothing to search for");

        app.input_text = Some("/".to_string());
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.tree_widget.selected_id, start_id);
        assert_eq!(status_text(&app), "nothing to search for");
    }

    fn app_with_nested_study_instance_uid() -> App<'static> {
        use dicom_core::{DataElement, PrimitiveValue, value::DataSetSequence};
        use dicom_dictionary_std::tags;
        use dicom_object::InMemDicomObject;

        let item = InMemDicomObject::from_element_iter([DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("9.9.9"))]);
        let dataset = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3.4")),
            DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.1.1")),
            DataElement::new(tags::REQUEST_ATTRIBUTES_SEQUENCE, VR::SQ, DataSetSequence::from(vec![item])),
        ]);
        let file = dataset
            .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
            .unwrap();
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dcmtagger-nested-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nested.dcm");
        file.write_to_file(&path).unwrap();

        let dicom_data = DicomData::load(&path, None).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let tree_widget = dicom_data.tree_sorted_by_filename();
        App {
            dicom_data,
            tree_widget,
            ..Default::default()
        }
    }

    fn study_instance_uid_nodes(app: &App) -> Vec<tree_widget::Id> {
        let mut ids: Vec<_> = app
            .tree_widget
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.source
                    .as_ref()
                    .is_some_and(|s| s.tag == dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
            })
            .map(|(id, _)| id)
            .collect();
        ids.sort_by_key(|&id| app.tree_widget.nodes[id].text.contains("9.9.9"));
        ids
    }

    fn replace_edit_text(app: &mut App, text: &str) {
        assert!(matches!(app.mode, Mode::Edit(_)), "editor not open");
        for _ in 0..80 {
            press(app, KeyCode::Backspace);
        }
        app.handle_paste(text);
    }

    #[test]
    fn nested_element_is_edited_inside_its_item_and_undo_restores_the_sequence() {
        let mut app = app_with_nested_study_instance_uid();
        let original_sequence = app
            .dicom_data
            .dataset("nested.dcm")
            .unwrap()
            .element(tags::REQUEST_ATTRIBUTES_SEQUENCE)
            .unwrap()
            .clone();
        let builds = app.tree_builds;
        app.tree_widget.selected_id = study_instance_uid_nodes(&app)[1];

        press(&mut app, KeyCode::Char('i'));
        replace_edit_text(&mut app, "9.9.8");
        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::Browse));
        let dataset = app.dicom_data.dataset("nested.dcm").unwrap();
        assert_eq!(dataset.element(tags::STUDY_INSTANCE_UID).unwrap().to_str().unwrap(), "1.1.1");
        let path = app.element_path(study_instance_uid_nodes(&app)[1]).unwrap();
        assert_eq!(app.dicom_data.element_at(&path).unwrap().to_str().unwrap(), "9.9.8");
        assert_eq!(path.label(), "RequestAttributesSequence[1] › StudyInstanceUID");
        assert_eq!(status_text(&app), "Update: applied RequestAttributesSequence[1] › StudyInstanceUID");
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_filename()));
        assert_eq!(
            app.tree_builds, builds,
            "a nested StudyInstanceUID is no layout change, texts are refreshed in place"
        );
        assert!(app.modified_files.contains("nested.dcm"));

        app.undo_cmd();
        let restored = app
            .dicom_data
            .dataset("nested.dcm")
            .unwrap()
            .element(tags::REQUEST_ATTRIBUTES_SEQUENCE)
            .unwrap();
        assert_eq!(restored.value(), original_sequence.value());
        assert_eq!(restored.header().len.0, original_sequence.header().len.0);
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_filename()));
        app.redo_cmd();
        assert_eq!(app.dicom_data.element_at(&path).unwrap().to_str().unwrap(), "9.9.8");
    }

    fn sequence_dataset(sop_instance_uid: &str) -> InMemDicomObject {
        use dicom_core::{DataElement, PrimitiveValue, value::DataSetSequence};
        let reference = |uid: &str| {
            InMemDicomObject::from_element_iter([DataElement::new(
                tags::REFERENCED_SOP_INSTANCE_UID,
                VR::UI,
                PrimitiveValue::from(uid),
            )])
        };
        let code = InMemDicomObject::from_element_iter([DataElement::new(tags::CODE_VALUE, VR::SH, PrimitiveValue::from("A"))]);
        let mut second = reference("2.2");
        second.put(DataElement::new(
            tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE,
            VR::SQ,
            DataSetSequence::from(vec![code]),
        ));
        InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from(sop_instance_uid)),
            DataElement::new(
                tags::REFERENCED_IMAGE_SEQUENCE,
                VR::SQ,
                DataSetSequence::from(vec![reference("1.1"), second]),
            ),
            DataElement::new(tags::PATIENT_ID, VR::LO, PrimitiveValue::from("P1")),
            DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.1.1")),
            DataElement::new(tags::SERIES_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.1.2")),
        ])
    }

    /// Two files `a.dcm` and `b.dcm` of one series, each with a two-item sequence whose second item has a nested sequence.
    fn sequence_app() -> App<'static> {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("dcmtagger-sequences-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (name, uid) in [("a.dcm", "1.2.3.1"), ("b.dcm", "1.2.3.2")] {
            let file = sequence_dataset(uid)
                .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
                .unwrap();
            file.write_to_file(dir.join(name)).unwrap();
        }
        let app = new_app(dir.to_str().unwrap());
        let _ = fs::remove_dir_all(&dir);
        app
    }

    fn node_with(app: &App, filename: &str, tag: dicom_core::Tag, text: &str) -> tree_widget::Id {
        app.tree_widget
            .nodes
            .iter()
            .find(|(_, node)| node.source.as_ref().is_some_and(|s| s.tag == tag && &*s.filename == filename) && node.text.contains(text))
            .map(|(id, _)| id)
            .unwrap_or_else(|| panic!("no node {tag} {text:?} in {filename}"))
    }

    fn item_node(app: &App, filename: &str, item: usize) -> tree_widget::Id {
        let sq = element_node(app, filename, tags::REFERENCED_IMAGE_SEQUENCE);
        app.tree_widget.nodes[sq].children[item]
    }

    fn path(filename: &str, parents: &[(dicom_core::Tag, usize)], tag: dicom_core::Tag) -> ElementPath {
        ElementPath {
            filename: filename.into(),
            parents: parents.iter().map(|&(tag, item)| SeqStep { tag, item }).collect(),
            tag,
        }
    }

    fn value_at(app: &App, path: &ElementPath) -> String {
        app.dicom_data
            .element_at(path)
            .unwrap()
            .to_str()
            .unwrap()
            .trim_end_matches('\0')
            .to_string()
    }

    #[test]
    fn element_path_follows_items_and_nested_sequences() {
        let app = sequence_app();
        let sq = tags::REFERENCED_IMAGE_SEQUENCE;
        let cases = [
            (element_node(&app, "a.dcm", tags::PATIENT_ID), path("a.dcm", &[], tags::PATIENT_ID)),
            (element_node(&app, "a.dcm", sq), path("a.dcm", &[], sq)),
            (
                node_with(&app, "a.dcm", tags::REFERENCED_SOP_INSTANCE_UID, "1.1"),
                path("a.dcm", &[(sq, 0)], tags::REFERENCED_SOP_INSTANCE_UID),
            ),
            (
                node_with(&app, "b.dcm", tags::REFERENCED_SOP_INSTANCE_UID, "2.2"),
                path("b.dcm", &[(sq, 1)], tags::REFERENCED_SOP_INSTANCE_UID),
            ),
            (
                node_with(&app, "a.dcm", tags::CODE_VALUE, "A"),
                path("a.dcm", &[(sq, 1), (tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE, 0)], tags::CODE_VALUE),
            ),
        ];
        for (id, expected) in cases {
            assert_eq!(app.element_path(id).as_ref(), Some(&expected));
        }
        assert_eq!(app.element_path(item_node(&app, "a.dcm", 1)), None);
        assert_eq!(app.item_of(item_node(&app, "a.dcm", 1)), Some((path("a.dcm", &[], sq), 1)));
        assert_eq!(
            path("a.dcm", &[(sq, 1), (tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE, 0)], tags::CODE_VALUE).label(),
            "ReferencedImageSequence[2] › PurposeOfReferenceCodeSequence[1] › CodeValue"
        );
    }

    #[test]
    fn nested_edits_in_items_keep_all_trees_equal_to_a_fresh_build() {
        let mut app = sequence_app();
        visit_all_orders(&mut app);
        let sq = tags::REFERENCED_IMAGE_SEQUENCE;
        let second = path("a.dcm", &[(sq, 1)], tags::REFERENCED_SOP_INSTANCE_UID);
        let code = path("a.dcm", &[(sq, 1), (tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE, 0)], tags::CODE_VALUE);

        app.tree_widget.selected_id = node_with(&app, "a.dcm", tags::REFERENCED_SOP_INSTANCE_UID, "2.2");
        press(&mut app, KeyCode::Char('i'));
        replace_edit_text(&mut app, "2.5");
        press(&mut app, KeyCode::Enter);
        app.tree_widget.selected_id = node_with(&app, "a.dcm", tags::CODE_VALUE, "A");
        press(&mut app, KeyCode::Char('i'));
        replace_edit_text(&mut app, "B");
        press(&mut app, KeyCode::Enter);

        assert_eq!(value_at(&app, &second), "2.5");
        assert_eq!(value_at(&app, &path("a.dcm", &[(sq, 0)], tags::REFERENCED_SOP_INSTANCE_UID)), "1.1");
        assert_eq!(value_at(&app, &code), "B");
        assert_eq!(value_at(&app, &path("b.dcm", &[(sq, 1)], tags::REFERENCED_SOP_INSTANCE_UID)), "2.2");
        assert_matches_fresh_build(&app, "after nested edits");
        assert!(
            app.tree_cache.contains_key(&SortOrder::Study { all_levels: false }),
            "refreshed in place"
        );
        for key in ['2', '3', '4', '4', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_matches_fresh_build(&app, &format!("after {key}"));
        }
        app.undo_cmd();
        assert_eq!(value_at(&app, &code), "A");
        for key in ['4', '2', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_matches_fresh_build(&app, &format!("after undo and {key}"));
        }
    }

    #[test]
    fn adding_an_element_selects_it_and_undo_and_redo_match_a_fresh_build() {
        let mut app = sequence_app();
        let group = app.tree_widget.nodes[element_node(&app, "a.dcm", tags::PATIENT_ID)]
            .parent_id
            .unwrap();
        app.tree_widget.selected_id = group;

        press(&mut app, KeyCode::Char('a'));
        assert!(matches!(app.mode, Mode::AddElement(_)));
        app.handle_paste("Occupation");
        press(&mut app, KeyCode::Enter);
        app.handle_paste("hello");
        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::Browse));
        let comments = path("a.dcm", &[], tags::OCCUPATION);
        assert_eq!(value_at(&app, &comments), "hello");
        assert_eq!(app.element_path(app.tree_widget.selected_id), Some(comments.clone()));
        assert_eq!(status_text(&app), "Update: applied add (0010,2180)");
        assert_matches_fresh_build(&app, "after add");

        app.undo_cmd();
        assert!(app.dicom_data.element_at(&comments).is_none());
        assert_matches_fresh_build(&app, "after undo");
        app.redo_cmd();
        assert_eq!(value_at(&app, &comments), "hello");
        assert_matches_fresh_build(&app, "after redo");
    }

    #[test]
    fn added_element_may_keep_its_empty_value_and_existing_tags_are_refused() {
        let mut app = sequence_app();
        app.tree_widget.selected_id = element_node(&app, "a.dcm", tags::PATIENT_ID);

        press(&mut app, KeyCode::Char('a'));
        app.handle_paste("PatientID");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::AddElement(_)), "the tag exists, the popup stays open");
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Browse));

        press(&mut app, KeyCode::Char('a'));
        app.handle_paste("0009,1001 US");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let added = app
            .dicom_data
            .element_at(&path("a.dcm", &[], dicom_core::Tag(0x0009, 0x1001)))
            .unwrap();
        assert_eq!(added.vr(), VR::US);
        assert!(added.value().primitive().unwrap().calculate_byte_len() == 0);
        assert_matches_fresh_build(&app, "after adding an empty element");
    }

    #[test]
    fn items_are_added_to_sequences_and_elements_into_items() {
        let mut app = sequence_app();
        let sq = tags::REFERENCED_IMAGE_SEQUENCE;
        app.tree_widget.selected_id = element_node(&app, "a.dcm", sq);

        press(&mut app, KeyCode::Char('a'));
        let items = |app: &App| app.dicom_data.element_at(&path("a.dcm", &[], sq)).unwrap().items().unwrap().len();
        assert_eq!(items(&app), 3);
        assert_eq!(app.item_of(app.tree_widget.selected_id), Some((path("a.dcm", &[], sq), 2)));
        assert_eq!(app.tree_widget.nodes[app.tree_widget.selected_id].text, "Item 3");
        assert_matches_fresh_build(&app, "after adding an item");

        press(&mut app, KeyCode::Char('a'));
        assert!(matches!(app.mode, Mode::AddElement(_)));
        app.handle_paste("ReferencedSOPInstanceUID");
        press(&mut app, KeyCode::Enter);
        app.handle_paste("3.3");
        press(&mut app, KeyCode::Enter);
        let added = path("a.dcm", &[(sq, 2)], tags::REFERENCED_SOP_INSTANCE_UID);
        assert_eq!(value_at(&app, &added), "3.3");
        assert_eq!(app.element_path(app.tree_widget.selected_id), Some(added));
        assert_matches_fresh_build(&app, "after adding into the item");

        app.undo_cmd();
        app.undo_cmd();
        assert_eq!(items(&app), 2);
        assert_matches_fresh_build(&app, "after undo");
    }

    #[test]
    fn new_empty_sequence_gets_an_item_node_to_add_elements_to() {
        let mut app = sequence_app();
        app.tree_widget.selected_id = element_node(&app, "a.dcm", tags::PATIENT_ID);
        press(&mut app, KeyCode::Char('a'));
        app.handle_paste("ReferencedStudySequence");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse), "sequences are added without the value editor");
        let sequence = path("a.dcm", &[], tags::REFERENCED_STUDY_SEQUENCE);
        assert_eq!(app.element_path(app.tree_widget.selected_id), Some(sequence.clone()));
        assert!(app.tree_widget.nodes[app.tree_widget.selected_id].children.is_empty());

        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.tree_widget.nodes[app.tree_widget.selected_id].text, "Item 1");
        press(&mut app, KeyCode::Char('a'));
        app.handle_paste("ReferencedSOPClassUID");
        press(&mut app, KeyCode::Enter);
        app.handle_paste("1.2.3");
        press(&mut app, KeyCode::Enter);
        let added = path("a.dcm", &[(tags::REFERENCED_STUDY_SEQUENCE, 0)], tags::REFERENCED_SOP_CLASS_UID);
        assert_eq!(value_at(&app, &added), "1.2.3");
        assert_eq!(
            app.tree_widget.nodes[app.tree_widget.selected_id].parent_id,
            app.node_for_element(&sequence)
        );
        assert_matches_fresh_build(&app, "after filling the item");
    }

    #[test]
    fn deleting_elements_and_items_selects_a_neighbor_and_undo_restores_them() {
        let mut app = sequence_app();
        let sq = tags::REFERENCED_IMAGE_SEQUENCE;
        let original = app.dicom_data.element_at(&path("a.dcm", &[], sq)).unwrap().clone();

        app.tree_widget.selected_id = node_with(&app, "a.dcm", tags::CODE_VALUE, "A");
        press(&mut app, KeyCode::Char('d'));
        assert!(
            app.dicom_data
                .element_at(&path(
                    "a.dcm",
                    &[(sq, 1), (tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE, 0)],
                    tags::CODE_VALUE
                ))
                .is_none()
        );
        assert_eq!(
            app.tree_widget.nodes[app.tree_widget.selected_id].text, "Item 1",
            "the emptied item gets a node"
        );
        assert_matches_fresh_build(&app, "after deleting a nested element");

        app.tree_widget.selected_id = item_node(&app, "a.dcm", 0);
        press(&mut app, KeyCode::Char('d'));
        let items = app
            .dicom_data
            .element_at(&path("a.dcm", &[], sq))
            .unwrap()
            .items()
            .unwrap()
            .to_vec();
        assert_eq!(items.len(), 1);
        assert!(items[0].element(tags::PURPOSE_OF_REFERENCE_CODE_SEQUENCE).is_ok());
        assert_eq!(status_text(&app), "Update: applied delete item 1 of (0008,1140)");
        assert_matches_fresh_build(&app, "after deleting an item");

        app.tree_widget.selected_id = element_node(&app, "a.dcm", tags::PATIENT_ID);
        press(&mut app, KeyCode::Char('d'));
        assert!(app.dicom_data.element_at(&path("a.dcm", &[], tags::PATIENT_ID)).is_none());
        assert_eq!(
            selected_source(&app),
            Some((tags::STUDY_INSTANCE_UID, "a.dcm".to_string())),
            "next sibling"
        );
        assert_matches_fresh_build(&app, "after deleting a top-level element");

        for _ in 0..3 {
            app.undo_cmd();
        }
        let restored = app.dicom_data.element_at(&path("a.dcm", &[], sq)).unwrap();
        assert_eq!(
            format!("{restored:?}"),
            format!("{original:?}"),
            "exactly restored, header lengths included"
        );
        assert!(app.dicom_data.element_at(&path("a.dcm", &[], tags::PATIENT_ID)).is_some());
        assert_matches_fresh_build(&app, "after undo");
    }

    #[test]
    fn sop_uids_cannot_be_deleted_and_ctrl_d_still_scrolls() {
        let mut app = sequence_app();
        for tag in [tags::SOP_CLASS_UID, tags::SOP_INSTANCE_UID] {
            app.tree_widget.selected_id = element_node(&app, "a.dcm", tag);
            press(&mut app, KeyCode::Char('d'));
            assert!(app.dicom_data.element_at(&path("a.dcm", &[], tag)).is_some());
            assert_eq!(status_text(&app), "SOP Class UID and SOP Instance UID cannot be deleted");
        }
        app.tree_widget.selected_id = element_node(&app, "a.dcm", tags::PATIENT_ID);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.dicom_data.element_at(&path("a.dcm", &[], tags::PATIENT_ID)).is_some());
        assert!(app.undo_stack.is_empty());

        app.tree_widget.selected_id = app.tree_widget.root_id;
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(status_text(&app), "select an element or a sequence item to delete");
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(status_text(&app), "select a file, an element or a sequence item to add an element");
    }

    #[test]
    fn nested_edit_popup_shows_the_path() {
        let mut app = app_with_nested_study_instance_uid();
        app.tree_widget.selected_id = study_instance_uid_nodes(&app)[1];
        press(&mut app, KeyCode::Char('i'));
        let Mode::Edit(edit) = &app.mode else { panic!("editor not open") };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 160, 20));
        edit.render(buffer.area, &mut buffer);
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Path     RequestAttributesSequence[1] › StudyInstanceUID"), "{text}");
    }

    #[test]
    fn top_level_element_with_tag_also_nested_in_sequence_is_editable() {
        let mut app = app_with_nested_study_instance_uid();
        app.tree_widget.selected_id = study_instance_uid_nodes(&app)[0];

        app.switch_to_edit_mode();

        assert!(matches!(app.mode, Mode::Edit(_)));
    }

    fn app_with_elements(name: &str, elements: Vec<dicom::TagElement>) -> App<'static> {
        use dicom_core::{DataElement, PrimitiveValue};
        use dicom_object::InMemDicomObject;

        let mut dataset = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3.4")),
        ]);
        for elem in elements {
            dataset.put(elem);
        }
        let file = dataset
            .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
            .unwrap();
        let dir = std::env::temp_dir().join(format!("dcmtagger-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.dcm");
        file.write_to_file(&path).unwrap();

        let dicom_data = DicomData::load(&path, None).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let tree_widget = dicom_data.tree_sorted_by_filename();
        App {
            dicom_data,
            tree_widget,
            ..Default::default()
        }
    }

    fn select_tag(app: &mut App, tag: dicom_core::Tag) {
        app.tree_widget.selected_id = app
            .tree_widget
            .nodes
            .iter()
            .find(|(_, node)| node.source.as_ref().is_some_and(|s| s.tag == tag))
            .map(|(id, _)| id)
            .unwrap();
    }

    fn element_value(app: &App, tag: dicom_core::Tag) -> dicom_core::PrimitiveValue {
        app.dicom_data
            .dataset("file.dcm")
            .unwrap()
            .element(tag)
            .unwrap()
            .value()
            .primitive()
            .unwrap()
            .clone()
    }

    #[test]
    fn small_binary_elements_are_edited_as_hex() {
        use dicom_core::{DataElement, PrimitiveValue};
        let mut app = app_with_elements(
            "binary-edit",
            vec![DataElement::new(
                tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA,
                VR::OW,
                PrimitiveValue::U16([0x0102, 0xFFFF][..].into()),
            )],
        );
        select_tag(&mut app, tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA);
        assert!(app.tree_widget.nodes[app.tree_widget.selected_id].text.contains("0102 FFFF"));

        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::Edit(_)));
        for c in " a".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(
            element_value(&app, tags::RED_PALETTE_COLOR_LOOKUP_TABLE_DATA),
            PrimitiveValue::U16([0x0102, 0xFFFF, 0x000A][..].into())
        );
        assert!(app.tree_widget.nodes[app.tree_widget.selected_id].text.contains("0102 FFFF 000A"));
    }

    #[test]
    fn pixel_data_group_and_large_binary_values_are_not_editable() {
        use dicom_core::{DataElement, PrimitiveValue};
        let mut app = app_with_elements(
            "binary-refused",
            vec![
                DataElement::new(tags::EXTENDED_OFFSET_TABLE, VR::OV, PrimitiveValue::U64([0][..].into())),
                DataElement::new(tags::ICC_PROFILE, VR::OB, PrimitiveValue::U8(vec![0u8; 4098].into())),
            ],
        );
        select_tag(&mut app, tags::EXTENDED_OFFSET_TABLE);
        app.switch_to_edit_mode();
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(status_text(&app), "pixel data elements cannot be edited");

        select_tag(&mut app, tags::ICC_PROFILE);
        app.switch_to_edit_mode();
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(status_text(&app), "binary value too large to edit (4098 bytes, max 4096)");
    }

    #[test]
    fn text_edit_checks_the_specific_character_set_of_the_file() {
        use dicom_core::{DataElement, PrimitiveValue};
        for (charset, accepted) in [(None, false), (Some("ISO_IR 100"), true)] {
            let mut elements = vec![DataElement::new(tags::PATIENT_NAME, VR::PN, PrimitiveValue::from("M"))];
            if let Some(charset) = charset {
                elements.push(DataElement::new(tags::SPECIFIC_CHARACTER_SET, VR::CS, PrimitiveValue::from(charset)));
            }
            let mut app = app_with_elements("charset-edit", elements);
            select_tag(&mut app, tags::PATIENT_NAME);
            press(&mut app, KeyCode::Char('i'));
            for c in "üller".chars() {
                press(&mut app, KeyCode::Char(c));
            }
            press(&mut app, KeyCode::Enter);

            assert_eq!(matches!(app.mode, Mode::Browse), accepted, "{charset:?}");
            let expected = if accepted { "Müller" } else { "M" };
            assert_eq!(element_value(&app, tags::PATIENT_NAME).to_str(), expected, "{charset:?}");
        }
    }

    fn node_texts(tree: &tree_widget::TreeWidget) -> Vec<&str> {
        tree.nodes.values().map(|node| node.text.as_str()).collect()
    }

    fn patient_name_node(app: &App, filename: &str) -> tree_widget::Id {
        app.tree_widget
            .nodes
            .iter()
            .find(|(_, node)| {
                node.source
                    .as_ref()
                    .is_some_and(|s| s.tag == dicom_dictionary_std::tags::PATIENT_NAME && &*s.filename == filename)
            })
            .map(|(id, _)| id)
            .unwrap()
    }

    fn edit_patient_name_in_filename_order(app: &mut App) {
        let node_id = patient_name_node(app, "test.dcm");
        let source = app.tree_widget.nodes[node_id].source.as_ref().unwrap();
        let old_element = app
            .dicom_data
            .dicom_obj_for_source(source)
            .unwrap()
            .element(source.tag)
            .unwrap()
            .clone();
        let new_element = crate::dicom::TagElement::new(source.tag, VR::PN, dicom_core::PrimitiveValue::from("Edited^Name"));
        let cmd = BatchEditCmd::single(source.filename.to_string(), old_element, new_element);
        app.execute_cmd(Box::new(cmd));
    }

    #[test]
    fn undo_and_redo_after_sort_change_update_only_matching_nodes() {
        let mut app = single_series_search_app();
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");

        app.sort_by_tag(0);
        let before_undo: Vec<String> = node_texts(&app.tree_widget).iter().map(|t| t.to_string()).collect();
        app.undo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_tag(0)));
        let changed: Vec<_> = before_undo
            .iter()
            .zip(node_texts(&app.tree_widget))
            .filter(|(a, b)| a != b)
            .collect();
        assert_eq!(
            changed,
            [
                (&"0070 Manufacturer (LO)".to_string(), "0070 Manufacturer (LO, 4)"),
                (&"Edited[6] - test.dcm".to_string(), "NNT [4] - test.dcm"),
                (&"NNT   [4] - test2.dcm".to_string(), "NNT [4] - test2.dcm")
            ]
        );

        app.redo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_tag(0)));
        let node_id = element_node(&app, "test.dcm", tags::MANUFACTURER);
        assert!(app.tree_widget.nodes[node_id].text.starts_with("Edited"));

        app.sort_by_tag(1);
        app.redo_cmd();
        app.undo_cmd();
        app.redo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_tag(1)));
    }

    fn tag_texts(tree: &tree_widget::TreeWidget, tag: dicom_core::Tag) -> Vec<&str> {
        let element_ids: Vec<_> = tree
            .nodes
            .iter()
            .filter(|(_, node)| node.source.as_ref().is_some_and(|s| s.tag == tag))
            .map(|(id, _)| id)
            .collect();
        let header_id = element_ids.first().and_then(|&id| tree.nodes[id].parent_id);
        header_id
            .into_iter()
            .chain(element_ids)
            .map(|id| tree.nodes[id].text.as_str())
            .collect()
    }

    #[test]
    fn edits_update_differing_values_filter_on_rebuild() {
        fn manufacturer_texts(tree: &tree_widget::TreeWidget) -> Vec<&str> {
            tag_texts(tree, tags::MANUFACTURER)
        }
        let mut app = single_series_search_app();
        app.sort_by_tag(1);
        assert!(manufacturer_texts(&app.tree_widget).is_empty());

        app.sort_by_filename();
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        app.sort_by_tag(1);
        assert_eq!(
            manufacturer_texts(&app.tree_widget),
            ["0070 Manufacturer (LO)", "Edited[6] - test.dcm", "NNT   [4] - test2.dcm"]
        );

        app.undo_cmd();
        assert_eq!(
            manufacturer_texts(&app.tree_widget),
            manufacturer_texts(&app.dicom_data.tree_sorted_by_tag(0)),
            "nodes are kept until a rebuild, but their texts reflect the fresh statistics"
        );
        assert_eq!(
            manufacturer_texts(&app.tree_widget),
            ["0070 Manufacturer (LO, 4)", "NNT [4] - test.dcm", "NNT [4] - test2.dcm"]
        );
        app.sort_by_tag(1);
        assert!(manufacturer_texts(&app.tree_widget).is_empty());

        app.redo_cmd();
        assert!(manufacturer_texts(&app.tree_widget).is_empty(), "nodes are only added by a rebuild");
        app.sort_by_tag(1);
        assert_eq!(manufacturer_texts(&app.tree_widget).len(), 3);
    }

    #[test]
    fn undo_after_sort_round_trip_updates_the_edited_node() {
        let mut app = search_app();
        edit_patient_name_in_filename_order(&mut app);
        let node_id = patient_name_node(&app, "test.dcm");
        assert!(app.tree_widget.nodes[node_id].text.ends_with(": Edited^Name"));

        app.sort_by_tag(0);
        app.sort_by_filename();
        app.undo_cmd();

        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_filename()));
        let node_id = patient_name_node(&app, "test.dcm");
        assert!(!app.tree_widget.nodes[node_id].text.contains("Edited^Name"));
    }

    fn set_element(app: &mut App, filename: &str, tag: dicom_core::Tag, vr: VR, value: &str) {
        let source = TagSource {
            tag,
            filename: filename.into(),
        };
        let dataset = app.dicom_data.dicom_obj_for_source_mut(&source).unwrap();
        dataset.put(dicom_core::DataElement::new(tag, vr, dicom_core::PrimitiveValue::from(value)));
        mark_trees_outdated(app);
    }

    /// For data changed directly in tests, bypassing `refresh_after_batch`.
    fn mark_trees_outdated(app: &mut App) {
        app.tree_cache.clear();
        app.tree_needs_rebuild = true;
        app.prebuild.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn element_node(app: &App, filename: &str, tag: dicom_core::Tag) -> tree_widget::Id {
        app.tree_widget
            .nodes
            .iter()
            .find(|(id, node)| {
                node.source.as_ref().is_some_and(|s| s.tag == tag && &*s.filename == filename)
                    && !app.tree_widget.has_ancestor_with_source(*id)
            })
            .map(|(id, _)| id)
            .unwrap()
    }

    fn edit_element(app: &mut App, filename: &str, tag: dicom_core::Tag, vr: VR, value: &str) {
        let source = TagSource {
            tag,
            filename: filename.into(),
        };
        let old_element = app.dicom_data.dicom_obj_for_source(&source).unwrap().element(tag).unwrap().clone();
        let new_element = crate::dicom::TagElement::new(tag, vr, dicom_core::PrimitiveValue::from(value));
        app.execute_cmd(Box::new(BatchEditCmd::single(filename.to_string(), old_element, new_element)));
    }

    #[test]
    fn files_are_modified_only_while_they_differ_from_the_saved_state() {
        let mut app = new_app("testdata");
        let original = app
            .dicom_data
            .dataset("test.dcm")
            .unwrap()
            .element(tags::PATIENT_NAME)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        edit_element(&mut app, "test.dcm", tags::PATIENT_NAME, VR::PN, "Changed^Name");
        assert_eq!(app.modified_files, BTreeSet::from(["test.dcm".to_string()]));
        app.undo_cmd();
        assert!(app.modified_files.is_empty());
        app.redo_cmd();
        assert_eq!(app.modified_files.len(), 1);
        edit_element(&mut app, "test.dcm", tags::PATIENT_NAME, VR::PN, &original);
        assert!(app.modified_files.is_empty(), "editing the value back restores the saved state");
    }

    fn selected_source(app: &App) -> Option<(dicom_core::Tag, String)> {
        let node = app.tree_widget.nodes.get(app.tree_widget.selected_id)?;
        node.source.as_ref().map(|s| (s.tag, s.filename.to_string()))
    }

    /// Both test files in one patient, study and series (they differ in PatientID only).
    fn make_single_series(app: &mut App) {
        let patient_id = app
            .dicom_data
            .dataset("test.dcm")
            .unwrap()
            .element(tags::PATIENT_ID)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        set_element(app, "test2.dcm", tags::PATIENT_ID, VR::LO, &patient_id);
    }

    fn single_series_search_app() -> App<'static> {
        let mut app = search_app();
        make_single_series(&mut app);
        app
    }

    fn single_series_app() -> App<'static> {
        let mut app = single_series_search_app();
        press(&mut app, KeyCode::Char('4'));
        app
    }

    #[test]
    fn key_4_sorts_by_study_and_toggles_all_levels() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.sort_order, SortOrder::Study { all_levels: false });
        assert_eq!(app.sort_label(), "by patient/study/series");
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));

        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.sort_order, SortOrder::Study { all_levels: true });
        assert_eq!(app.sort_label(), "by patient/study/series · all levels");
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(false)));

        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.sort_order, SortOrder::Study { all_levels: false });
        press(&mut app, KeyCode::Char('4'));
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.sort_order, SortOrder::Study { all_levels: false });
    }

    #[test]
    fn footer_shows_sort_hint_for_all_orders() {
        let mut app = App::default();
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.contains("1-4 sort"), "{footer}");
    }

    #[test]
    fn refresh_in_study_order_uses_filename_texts() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('4'));
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");

        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));
        let node_id = element_node(&app, "test.dcm", tags::MANUFACTURER);
        assert!(
            app.tree_widget.nodes[node_id].text.ends_with(": Edited"),
            "{}",
            app.tree_widget.nodes[node_id].text
        );
    }

    #[test]
    fn editing_works_in_all_orders_and_tag_headers_open_the_multi_edit() {
        let mut app = single_series_search_app();
        press(&mut app, KeyCode::Char('4'));
        app.tree_widget.selected_id = element_node(&app, "test.dcm", tags::MANUFACTURER);
        app.switch_to_edit_mode();
        assert!(matches!(app.mode, Mode::Edit(_)));
        app.mode = Mode::Browse;

        for (min_diff, tag, value) in [(0, tags::MANUFACTURER, "Edited"), (1, tags::SOP_INSTANCE_UID, "1.2.3.4.5")] {
            app.sort_by_tag(min_diff);
            app.tree_widget.selected_id = element_node(&app, "test.dcm", tag);
            press(&mut app, KeyCode::Char('i'));
            replace_edit_text(&mut app, value);
            press(&mut app, KeyCode::Enter);
            assert!(matches!(app.mode, Mode::Browse));
            let dataset = app.dicom_data.dataset("test.dcm").unwrap();
            assert_eq!(dataset.element(tag).unwrap().to_str().unwrap(), value);
            assert_eq!(node_texts(&app.tree_widget), node_texts(&app.sort_order.build_tree(&app.dicom_data)));
            app.undo_cmd();
            assert_eq!(node_texts(&app.tree_widget), node_texts(&app.sort_order.build_tree(&app.dicom_data)));
            app.redo_cmd();

            let header_id = app.tree_widget.nodes[element_node(&app, "test.dcm", tag)].parent_id.unwrap();
            app.tree_widget.selected_id = header_id;
            press(&mut app, KeyCode::Char('i'));
            assert!(matches!(app.mode, Mode::MultiEdit(_)));
            press(&mut app, KeyCode::Esc);
        }
    }

    #[test]
    fn tag_edited_to_equal_values_stays_in_order_3_until_the_next_rebuild() {
        let mut app = single_series_search_app();
        app.sort_by_tag(1);
        for file in ["test.dcm", "test2.dcm"] {
            app.tree_widget.selected_id = element_node(&app, file, tags::SOP_INSTANCE_UID);
            press(&mut app, KeyCode::Char('i'));
            replace_edit_text(&mut app, "1.2.3.4.5");
            press(&mut app, KeyCode::Enter);
        }

        assert_eq!(selected_source(&app), Some((tags::SOP_INSTANCE_UID, "test2.dcm".to_string())));
        assert_eq!(tag_texts(&app.tree_widget, tags::SOP_INSTANCE_UID).len(), 3);
        press(&mut app, KeyCode::Char('3'));
        assert!(tag_texts(&app.tree_widget, tags::SOP_INSTANCE_UID).is_empty());
    }

    #[test]
    fn editing_series_uid_in_study_order_regroups_and_keeps_selection_and_open_nodes() {
        let mut app = single_series_app();
        let root_id = app.tree_widget.root_id;
        assert_eq!(app.tree_widget.nodes[root_id].children.len(), 1);
        let series_node = element_node(&app, "test.dcm", tags::SERIES_INSTANCE_UID);
        app.tree_widget.open(series_node);
        app.tree_widget.selected_id = series_node;

        edit_element(&mut app, "test.dcm", tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.999");

        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));
        let top_level = &app.tree_widget.nodes[root_id].children;
        assert_eq!(top_level.len(), 1);
        assert!(
            app.tree_widget.nodes[top_level[0]].text.ends_with("(2 series)"),
            "{}",
            app.tree_widget.nodes[top_level[0]].text
        );
        assert_eq!(selected_source(&app), Some((tags::SERIES_INSTANCE_UID, "test.dcm".to_string())));
        let selected = app.tree_widget.selected_id;
        assert!(app.tree_widget.nodes[selected].text.contains("1.2.3.999"));
        let new_group = app.tree_widget.nodes[selected].parent_id.unwrap();
        assert!(app.tree_widget.is_open(&new_group));
        let file_node = app.tree_widget.nodes[new_group].parent_id.unwrap();
        assert_eq!(app.tree_widget.nodes[file_node].text, "test.dcm");
        assert!(app.tree_widget.is_open(&file_node));
    }

    #[test]
    fn rebuild_in_study_order_keeps_selected_series_by_its_uid() {
        let mut app = single_series_app();
        let root_id = app.tree_widget.root_id;
        app.tree_widget.selected_id = app.tree_widget.nodes[root_id].children[0];

        edit_element(&mut app, "test.dcm", tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.999");

        let tree = &app.tree_widget;
        assert_eq!(tree.files_below(tree.selected_id), BTreeSet::from(["test2.dcm".to_string()]));
        assert!(tree.nodes[tree.selected_id].file.is_none());
    }

    #[test]
    fn undo_and_redo_of_layout_tags_across_sort_changes_match_a_fresh_build() {
        let mut app = single_series_app();
        app.sort_by_filename();
        edit_element(&mut app, "test.dcm", tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.999");

        press(&mut app, KeyCode::Char('4'));
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));
        app.undo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));
        assert_eq!(app.tree_widget.nodes[app.tree_widget.root_id].children.len(), 1);
        app.redo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(true)));

        press(&mut app, KeyCode::Char('4'));
        app.undo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_study(false)));

        app.sort_by_filename();
        app.redo_cmd();
        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_filename()));
    }

    #[test]
    fn series_and_tag_header_nodes_in_tag_order_show_the_image_of_their_series() {
        let mut app = image_app();
        app.sort_by_tag(0);
        let root_id = app.tree_widget.root_id;
        let series = app.tree_widget.nodes[root_id].children.clone();
        assert_eq!(series.len(), 2);

        for (series_id, file) in series.into_iter().zip(["test.dcm", "test2.dcm"]) {
            let group = app.tree_widget.nodes[series_id].children[0];
            let header = app.tree_widget.nodes[group].children[0];
            for id in [series_id, group, header] {
                app.invalidate_image();
                select_and_update(&mut app, id);
                assert_eq!(app.shown_image_file(), Some(file));
            }
        }
    }

    #[test]
    fn undo_and_redo_in_tag_order_with_several_series_match_a_fresh_build() {
        let mut app = search_app();
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        edit_element(&mut app, "test.dcm", tags::PATIENT_NAME, VR::PN, "Edited^Name");

        for min_diff in [0, 1] {
            app.sort_by_tag(min_diff);
            for _ in 0..2 {
                app.undo_cmd();
                assert_eq!(
                    node_texts(&app.tree_widget),
                    node_texts(&app.dicom_data.tree_sorted_by_tag(min_diff))
                );
            }
            for _ in 0..2 {
                app.redo_cmd();
                assert_eq!(
                    node_texts(&app.tree_widget),
                    node_texts(&app.dicom_data.tree_sorted_by_tag(min_diff))
                );
            }
        }
    }

    #[test]
    fn layout_tag_change_in_tag_order_regroups_and_keeps_the_selection() {
        let mut app = single_series_search_app();
        app.sort_by_filename();
        edit_element(&mut app, "test.dcm", tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.999");
        app.sort_by_tag(0);
        let root_id = app.tree_widget.root_id;
        assert_eq!(app.tree_widget.nodes[root_id].children.len(), 1, "study node with two series");
        let selected = element_node(&app, "test2.dcm", tags::MANUFACTURER);
        app.tree_widget.selected_id = selected;

        app.undo_cmd();

        assert_eq!(node_texts(&app.tree_widget), node_texts(&app.dicom_data.tree_sorted_by_tag(0)));
        let root_id = app.tree_widget.root_id;
        assert!(
            app.tree_widget.nodes[root_id].children.len() > 1,
            "single series without hierarchy nodes"
        );
        assert_eq!(selected_source(&app), Some((tags::MANUFACTURER, "test2.dcm".to_string())));
        let parent = app.tree_widget.nodes[app.tree_widget.selected_id].parent_id.unwrap();
        assert!(app.tree_widget.is_open(&parent));
    }

    #[test]
    fn study_header_nodes_show_the_image_of_their_first_instance() {
        let mut app = image_app();
        app.sort_by_study();
        app.sort_by_study();
        let root_id = app.tree_widget.root_id;
        let patient = app.tree_widget.nodes[root_id].children[0];
        let study = app.tree_widget.nodes[patient].children[0];
        let series = app.tree_widget.nodes[study].children[0];
        let first_file = app.tree_widget.nodes[series].children[0];
        let first_file = app.tree_widget.nodes[first_file].text.clone();

        for header in [patient, study, series] {
            app.invalidate_image();
            select_and_update(&mut app, header);
            assert_eq!(app.shown_image_file(), Some(&*first_file));
        }
        select_and_update(&mut app, root_id);
        assert_eq!(app.shown_image_file(), None);
    }

    #[test]
    fn selection_inside_file_subtree_is_kept_switching_between_filename_and_study_order() {
        let mut app = search_app();
        let node_id = element_node(&app, "test2.dcm", tags::MANUFACTURER);
        let group_id = app.tree_widget.nodes[node_id].parent_id.unwrap();
        app.tree_widget.open(group_id);
        app.tree_widget.selected_id = node_id;
        let expected = Some((tags::MANUFACTURER, "test2.dcm".to_string()));

        for key in ['4', '4', '1', '4', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(selected_source(&app), expected, "after {key}");
            let selected = app.tree_widget.selected_id;
            let group = app.tree_widget.nodes[selected].parent_id.unwrap();
            assert!(app.tree_widget.is_open(&group), "after {key}");
            assert_eq!(app.tree_widget.nearest_visible(selected), selected, "after {key}");
        }

        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tree_widget.selected_id, app.tree_widget.root_id);
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.tree_widget.selected_id, app.tree_widget.root_id);
    }

    #[test]
    fn header_selection_is_not_kept_when_switching_orders() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('4'));
        let root_id = app.tree_widget.root_id;
        app.tree_widget.selected_id = app.tree_widget.nodes[root_id].children[0];
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.tree_widget.selected_id, root_id);
    }

    #[test]
    fn study_order_shows_each_test_file_in_its_own_patient() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('4'));
        let tree = &app.tree_widget;
        let top_level: Vec<_> = tree.nodes[tree.root_id]
            .children
            .iter()
            .map(|&id| tree.nodes[id].text.as_str())
            .collect();
        assert_eq!(top_level.len(), 2);
        assert!(
            top_level
                .iter()
                .all(|text| text.contains(" · Series 81 CT · Atlas (ID ") && text.ends_with("(1 file)")),
            "{top_level:?}"
        );
    }

    fn fresh_texts(app: &App) -> Vec<String> {
        let tree = app.sort_order.build_tree(&app.dicom_data);
        node_texts(&tree).into_iter().map(String::from).collect()
    }

    fn assert_matches_fresh_build(app: &App, context: &str) {
        assert_eq!(node_texts(&app.tree_widget), fresh_texts(app), "{context} in {:?}", app.sort_order);
    }

    fn visit_all_orders(app: &mut App) {
        for key in ['2', '3', '4', '4', '1'] {
            press(app, KeyCode::Char(key));
        }
    }

    #[test]
    fn switching_to_a_visited_order_uses_the_cached_tree() {
        let mut app = search_app();
        visit_all_orders(&mut app);
        assert_eq!(app.tree_cache.len(), 4);
        let builds = app.tree_builds;

        for key in ['2', '3', '4', '4', '1', '4', '2', '2', '1', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_matches_fresh_build(&app, &format!("after {key}"));
        }
        assert_eq!(app.tree_builds, builds);
    }

    #[test]
    fn cached_tree_gets_the_view_of_a_fresh_build() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('2'));
        let fresh_open = app.tree_widget.open_count();
        app.tree_widget.expand_recursive(app.tree_widget.root_id);
        app.tree_widget.selected_id = *app.tree_widget.nodes[app.tree_widget.root_id].children.last().unwrap();

        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tree_widget.open_count(), fresh_open);
        assert_eq!(app.tree_widget.selected_id, app.tree_widget.root_id);
    }

    #[test]
    fn edits_keep_cached_trees_equal_to_a_fresh_build() {
        let mut app = search_app();
        visit_all_orders(&mut app);
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        assert!(app.tree_cache.contains_key(&SortOrder::Study { all_levels: false }));
        assert!(!app.tree_cache.contains_key(&SortOrder::Tag), "tag-sorted trees are dropped");
        edit_element(&mut app, "test.dcm", tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.999");
        assert!(!app.tree_cache.contains_key(&SortOrder::Study { all_levels: false }), "layout tag");

        for key in ['2', '3', '4', '4', '1', '4', '2', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_matches_fresh_build(&app, &format!("after {key}"));
        }
    }

    #[test]
    fn undo_and_redo_across_cached_orders_match_a_fresh_build() {
        let mut app = search_app();
        visit_all_orders(&mut app);
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        edit_element(&mut app, "test.dcm", tags::STUDY_DATE, VR::DA, "20260101");
        visit_all_orders(&mut app);

        let steps = [
            "u", "4", "u", "2", "r", "1", "r", "3", "u", "4", "4", "u", "1", "r", "2", "4", "r", "1",
        ];
        for step in steps {
            match step {
                "u" => app.undo_cmd(),
                "r" => app.redo_cmd(),
                key => press(&mut app, KeyCode::Char(key.chars().next().unwrap())),
            }
            if !app.sort_order.is_tag_sorted() || !matches!(step, "u" | "r") {
                assert_matches_fresh_build(&app, &format!("after {step}"));
            }
        }
    }

    #[test]
    fn outdated_or_superfluous_prebuilt_trees_are_discarded() {
        let mut app = search_app();
        let prebuilt = |app: &App, generation, order: SortOrder| PrebuiltTree {
            generation,
            order,
            tree: order.build_tree(&app.dicom_data),
        };
        let old_generation = app.prebuild.generation();
        let outdated = prebuilt(&app, old_generation, SortOrder::Tag);
        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        let generation = app.prebuild.generation();
        assert_ne!(generation, old_generation);

        assert!(!app.store_prebuilt_tree(outdated));
        assert!(app.tree_cache.is_empty());
        assert!(
            !app.store_prebuilt_tree(prebuilt(&app, generation, SortOrder::Filename)),
            "active order"
        );
        assert!(app.store_prebuilt_tree(prebuilt(&app, generation, SortOrder::Tag)));
        assert!(
            !app.store_prebuilt_tree(prebuilt(&app, generation, SortOrder::Tag)),
            "already cached"
        );

        let builds = app.tree_builds;
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.tree_builds, builds);
        assert_matches_fresh_build(&app, "prebuilt");
    }

    #[test]
    fn background_prebuild_builds_all_other_orders_once_per_generation() {
        let mut app = search_app();
        app.start_prebuild();
        assert!(app.prebuild.channel.is_none(), "disabled until the app runs");

        app.prebuild.enabled = true;
        app.start_prebuild();
        let generation = app.prebuild.generation();
        assert_eq!(app.prebuild.requested, SortOrder::ALL[1..].iter().copied().collect::<HashSet<_>>());
        let receiver = &app.prebuild.channel.as_ref().unwrap().1;
        let prebuilt: Vec<_> = (0..4).map(|_| receiver.recv().unwrap()).collect();
        assert_eq!(prebuilt.iter().map(|p| p.order).collect::<Vec<_>>(), SortOrder::ALL[1..]);
        for tree in prebuilt {
            assert!(app.store_prebuilt_tree(tree));
        }

        app.start_prebuild();
        assert!(app.prebuild.try_receive().is_none());
        let builds = app.tree_builds;
        visit_all_orders(&mut app);
        assert_eq!(app.tree_builds, builds);

        edit_element(&mut app, "test.dcm", tags::MANUFACTURER, VR::LO, "Edited");
        assert_eq!(app.prebuild.requested_generation, generation + 1);
        assert_eq!(
            app.prebuild.requested,
            HashSet::from([SortOrder::Tag, SortOrder::TagWithDiffs]),
            "dropped tag-sorted trees are rebuilt"
        );

        press(&mut app, KeyCode::Char('2'));
        app.undo_cmd();
        assert!(app.tree_needs_rebuild);
        press(&mut app, KeyCode::Char('1'));
        assert!(!app.tree_cache.contains_key(&SortOrder::Tag));
        assert!(
            app.prebuild.requested.contains(&SortOrder::Tag),
            "the outdated tree of the left order is rebuilt in the background"
        );
    }

    #[test]
    fn search_in_a_cached_tree_finds_text_changed_by_an_edit() {
        let mut app = search_app();
        press(&mut app, KeyCode::Char('4'));
        app.tree_widget.build_search_index();
        press(&mut app, KeyCode::Char('1'));
        edit_element(&mut app, "test2.dcm", tags::MANUFACTURER, VR::LO, "Zyxwv");

        press(&mut app, KeyCode::Char('4'));
        app.input_text = Some("/ZYXWV".to_string());
        let root_id = app.tree_widget.root_id;
        app.try_search(SearchDirection::Forward, root_id);
        assert_eq!(selected_source(&app), Some((tags::MANUFACTURER, "test2.dcm".to_string())));
        let selected = app.tree_widget.selected_id;
        assert_eq!(app.tree_widget.nearest_visible(selected), selected);

        app.try_search(SearchDirection::Forward, selected);
        assert_eq!(app.tree_widget.selected_id, selected);
        assert_eq!(status_text(&app), "No more matches for 'zyxwv'");
    }

    fn render_app(app: &mut App) -> Buffer {
        let area = Rect::new(0, 0, 80, 12);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf);
        buf
    }

    #[test]
    fn render_moves_selection_hidden_in_collapsed_node_to_its_visible_ancestor() {
        let mut app = search_app();
        let file_id = first_file_node(&app);
        let group_id = app.tree_widget.nodes[file_id].children[0];
        let element_id = app.tree_widget.nodes[group_id].children[0];
        app.tree_widget.open(group_id);
        app.tree_widget.close(file_id);
        app.tree_widget.selected_id = element_id;
        app.tree_widget.visible_start_id = group_id;

        render_app(&mut app);

        assert_eq!(app.tree_widget.selected_id, file_id);
        assert_eq!(app.tree_widget.visible_start_id, file_id);
    }

    #[test]
    fn render_falls_back_to_root_for_removed_ids() {
        let mut app = search_app();
        let file_id = first_file_node(&app);
        let stale_id = app.tree_widget.add_child("stale", file_id, None);
        app.tree_widget.nodes.remove(stale_id);
        app.tree_widget.selected_id = stale_id;
        app.tree_widget.visible_start_id = stale_id;

        render_app(&mut app);

        assert_eq!(app.tree_widget.selected_id, app.tree_widget.root_id);
        assert_eq!(app.tree_widget.visible_start_id, app.tree_widget.root_id);
    }

    #[test]
    fn render_scrolls_selection_into_view() {
        let mut app = search_app();
        app.tree_widget.expand_recursive(app.tree_widget.root_id);
        app.tree_widget.visible_start_id = app.tree_widget.root_id;
        press(&mut app, KeyCode::Char('G'));
        let last_id = app.tree_widget.selected_id;

        let buf = render_app(&mut app);

        let visible = app.tree_widget.visible_nodes();
        let start_idx = visible.iter().position(|&id| id == app.tree_widget.visible_start_id).unwrap();
        assert_eq!(app.tree_widget.selected_id, last_id);
        assert_eq!(start_idx + app.page_size, visible.len());
        let last_row: String = (0..buf.area.width).map(|x| buf[(x, app.page_size as u16)].symbol()).collect();
        assert!(last_row.contains(app.tree_widget.nodes[last_id].text.trim()));
    }

    #[test]
    fn render_of_empty_app_does_not_panic() {
        let mut app = App::default();
        render_app(&mut app);
        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Char('2'));
        render_app(&mut app);
    }

    fn write_frames_file(dir: &Path, name: &str, frames: u32, pixels: &[u8]) {
        use dicom_core::{DataElement, PrimitiveValue};
        use dicom_dictionary_std::tags;
        use dicom_object::InMemDicomObject;

        let dataset = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from(format!("1.2.3.{frames}"))),
            DataElement::new(tags::SAMPLES_PER_PIXEL, VR::US, PrimitiveValue::from(1u16)),
            DataElement::new(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
            DataElement::new(tags::NUMBER_OF_FRAMES, VR::IS, PrimitiveValue::from(frames.to_string())),
            DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(1u16)),
            DataElement::new(tags::COLUMNS, VR::US, PrimitiveValue::from(2u16)),
            DataElement::new(tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(8u16)),
            DataElement::new(tags::BITS_STORED, VR::US, PrimitiveValue::from(8u16)),
            DataElement::new(tags::HIGH_BIT, VR::US, PrimitiveValue::from(7u16)),
            DataElement::new(tags::PIXEL_REPRESENTATION, VR::US, PrimitiveValue::from(0u16)),
            DataElement::new(tags::PIXEL_DATA, VR::OB, PrimitiveValue::U8(pixels.into())),
        ]);
        let file = dataset
            .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
            .unwrap();
        file.write_to_file(dir.join(name)).unwrap();
    }

    /// `multi.dcm` has 3 frames of 1x2 pixels without a window; `single.dcm` has one frame; the pixel data of
    /// `broken.dcm` ends after its second of 3 frames.
    /// Removes the directory when dropped; the image of a file is read from disk when it is shown.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn frames_app() -> (App<'static>, TempDir) {
        static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("dcmtagger-frames-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_frames_file(&dir, "multi.dcm", 3, &[0, 100, 50, 200, 10, 20]);
        write_frames_file(&dir, "single.dcm", 1, &[0, 100]);
        write_frames_file(&dir, "broken.dcm", 3, &[0, 100, 50, 200]);
        let dicom_data = DicomData::load(&dir, None).unwrap();
        let tree_widget = dicom_data.tree_sorted_by_filename();
        let app = App {
            dicom_data,
            tree_widget,
            show_image: true,
            ..Default::default()
        };
        (app, TempDir(dir))
    }

    fn select_file_and_update(app: &mut App, filename: &str) {
        let id = tag_nodes_of(app, filename)[0];
        select_and_update(app, id);
    }

    fn update_frames_image(app: &mut App) -> String {
        let mut out = Vec::new();
        app.update_image(&mut out);
        String::from_utf8(out).unwrap()
    }

    fn press_and_update(app: &mut App, code: KeyCode) -> String {
        press(app, code);
        update_frames_image(app)
    }

    fn shown_frame(app: &App) -> Option<u32> {
        app.shown_image.as_ref().map(|key| key.frame)
    }

    fn frame_values(app: &App) -> Vec<f32> {
        app.decoded_image.as_ref().unwrap().frame.values.clone()
    }

    #[test]
    fn frame_keys_are_clamped_to_available_frames() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        assert_eq!(shown_frame(&app), Some(0));

        assert!(press_and_update(&mut app, KeyCode::Char(',')).is_empty());
        assert_eq!(shown_frame(&app), Some(0));

        for expected in [1, 2, 2] {
            press_and_update(&mut app, KeyCode::Char('.'));
            assert_eq!(shown_frame(&app), Some(expected));
        }
        assert_eq!(frame_values(&app), vec![10.0, 20.0]);

        press_and_update(&mut app, KeyCode::Char(','));
        assert_eq!(shown_frame(&app), Some(1));
        assert_eq!(frame_values(&app), vec![50.0, 200.0]);
    }

    fn compressed_app() -> (App<'static>, TempDir) {
        let dir = std::env::temp_dir().join(format!("dcmtagger-compressed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::copy("testdata-compressed/jpeg-lossless-sv1-signed16.dcm", dir.join("lossless.dcm")).unwrap();
        let dicom_data = DicomData::load(&dir, None).unwrap();
        let tree_widget = dicom_data.tree_sorted_by_filename();
        let app = App {
            dicom_data,
            tree_widget,
            show_image: true,
            ..Default::default()
        };
        (app, TempDir(dir))
    }

    fn cached_frames(app: &App) -> usize {
        app.image_dataset.as_ref().map_or(0, |cached| cached.frames.len())
    }

    #[test]
    fn compressed_frames_are_cached_until_an_edit() {
        let (mut app, _dir) = compressed_app();
        select_file_and_update(&mut app, "lossless.dcm");
        assert!(app.decoded_image.is_some(), "{:?}", app.image_status);
        assert_eq!(cached_frames(&app), 1);
        let first_frame = frame_values(&app);

        press_and_update(&mut app, KeyCode::Char('.'));
        assert_eq!(shown_frame(&app), Some(1));
        assert_eq!(frame_values(&app)[0] - first_frame[0], 8.0);
        assert_eq!(cached_frames(&app), 2);

        edit_element(&mut app, "lossless.dcm", tags::PATIENT_NAME, VR::PN, "Edited^Name");
        assert_eq!(cached_frames(&app), 0);
        update_frames_image(&mut app);
        assert!(app.decoded_image.is_some(), "{:?}", app.image_status);
        assert_eq!(cached_frames(&app), 2, "frame 1 and frame 0 for the min/max window");
    }

    #[test]
    fn home_and_end_jump_to_first_and_last_frame_in_image_mode() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        app.enter_image_mode();
        assert!(matches!(app.mode, Mode::Image));

        press_and_update(&mut app, KeyCode::End);
        assert_eq!(shown_frame(&app), Some(2));
        press_and_update(&mut app, KeyCode::Home);
        assert_eq!(shown_frame(&app), Some(0));
        press_and_update(&mut app, KeyCode::Char('.'));
        assert_eq!(shown_frame(&app), Some(1));
    }

    #[test]
    fn frame_change_reloads_and_keeps_window_and_zoom() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        let default_window = app.decoded_image.as_ref().unwrap().default_window;
        app.enter_image_mode();
        press(&mut app, KeyCode::Char('+'));
        press_and_update(&mut app, KeyCode::Char('H'));
        let window = app.decoded_image.as_ref().unwrap().window;
        let zoom = app.image_view.zoom;
        assert_ne!(window, default_window);
        assert!(zoom > 1.0);

        let out = press_and_update(&mut app, KeyCode::Char('.'));

        assert!(out.contains("a=t"), "{out:?}");
        let decoded = app.decoded_image.as_ref().unwrap();
        assert_eq!(decoded.frame.values, vec![50.0, 200.0]);
        assert_eq!(decoded.window, window);
        assert_eq!(decoded.default_window, default_window);
        assert_eq!(app.image_view.zoom, zoom);
    }

    #[test]
    fn failed_frame_keeps_window_and_zoom_for_the_next_frame() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "broken.dcm");
        app.enter_image_mode();
        press(&mut app, KeyCode::Char('+'));
        press_and_update(&mut app, KeyCode::Char('H'));
        let window = app.decoded_image.as_ref().unwrap().window;
        let zoom = app.image_view.zoom;
        assert!(zoom > 1.0);

        press_and_update(&mut app, KeyCode::End);
        assert_eq!(shown_frame(&app), Some(2));
        assert_eq!(app.decoded_image, None);
        assert!(app.image_status.is_some());

        press_and_update(&mut app, KeyCode::Char(','));
        assert_eq!(shown_frame(&app), Some(1));
        assert_eq!(frame_values(&app), vec![50.0, 200.0]);
        assert_eq!(app.decoded_image.as_ref().unwrap().window, window);
        assert_eq!(app.image_view.zoom, zoom);
    }

    #[test]
    fn edit_undo_and_redo_keep_zoom_and_pan_until_another_file_is_shown() {
        let mut app = shown_image_app();
        let node_id = app.tree_widget.selected_id;
        app.place_image(&mut Vec::new(), Rect::new(40, 0, 40, 40));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('+'));
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Tab);
        let view = app.image_view;
        assert!(view.zoom > 1.0 && view.pan_x > 0.0, "{view:?}");

        edit_without_change(&mut app, node_id);
        select_and_update(&mut app, node_id);
        assert_eq!(app.image_view, view);
        app.undo_cmd();
        select_and_update(&mut app, node_id);
        assert_eq!(app.image_view, view);
        app.redo_cmd();
        select_and_update(&mut app, node_id);
        assert_eq!(app.image_view, view);

        let other_file = tag_nodes_of(&app, "test2.dcm")[0];
        select_and_update(&mut app, other_file);
        assert_eq!(app.image_view, ImageView::default());
    }

    #[test]
    fn min_max_window_stays_stable_across_frames() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        let window = app.decoded_image.as_ref().unwrap().window;

        press_and_update(&mut app, KeyCode::Char('.'));
        app.invalidate_image();
        update_frames_image(&mut app);

        assert_eq!(shown_frame(&app), Some(1));
        assert_eq!(app.decoded_image.as_ref().unwrap().window, window);
    }

    #[test]
    fn switching_file_resets_frame() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        press_and_update(&mut app, KeyCode::Char('.'));
        press_and_update(&mut app, KeyCode::Char('.'));
        assert_eq!(shown_frame(&app), Some(2));

        select_file_and_update(&mut app, "single.dcm");
        assert_eq!(shown_frame(&app), Some(0));

        select_file_and_update(&mut app, "multi.dcm");
        assert_eq!(app.shown_image_file(), Some("multi.dcm"));
        assert_eq!(shown_frame(&app), Some(0));
        assert_eq!(frame_values(&app), vec![0.0, 100.0]);
    }

    #[test]
    fn showing_no_file_resets_frame_and_view() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        app.image_view.zoom = 2.0;
        press_and_update(&mut app, KeyCode::Char('.'));
        assert_eq!(shown_frame(&app), Some(1));

        let root_id = app.tree_widget.root_id;
        select_and_update(&mut app, root_id);
        assert_eq!(app.shown_image_file(), None);
        select_file_and_update(&mut app, "multi.dcm");
        assert_eq!(shown_frame(&app), Some(0));
        assert_eq!(frame_values(&app), vec![0.0, 100.0]);
        assert_eq!(app.image_view, ImageView::default());

        app.image_view.zoom = 2.0;
        press_and_update(&mut app, KeyCode::Char('.'));
        app.toggle_images();
        update_frames_image(&mut app);
        app.toggle_images();
        update_frames_image(&mut app);
        assert_eq!(shown_frame(&app), Some(0));
        assert_eq!(app.image_view, ImageView::default());
    }

    #[test]
    fn title_shows_frame_only_for_multi_frame_images() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        press_and_update(&mut app, KeyCode::Char('.'));
        assert!(app.image_title().contains("Frame 2/3"), "{}", app.image_title());

        select_file_and_update(&mut app, "single.dcm");
        assert!(!app.image_title().contains("Frame"), "{}", app.image_title());
    }

    #[test]
    fn frame_keys_do_nothing_for_single_frame_images() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "single.dcm");

        assert!(press_and_update(&mut app, KeyCode::Char('.')).is_empty());
        assert_eq!(shown_frame(&app), Some(0));
        assert_eq!(
            app.status.visible(false).map(|m| (m.level, m.text.as_str())),
            Some((StatusLevel::Info, "Single frame image"))
        );
    }

    #[test]
    fn cine_tick_waits_for_the_next_frame() {
        let start = Instant::now();
        let tick = cine_tick(start, start + Duration::from_millis(30), 10);
        assert_eq!(
            tick,
            CineTick {
                frames: 0,
                last_frame: start,
                timeout: Duration::from_millis(70),
            }
        );
    }

    #[test]
    fn cine_tick_advances_on_time_and_keeps_the_phase() {
        let start = Instant::now();
        let tick = cine_tick(start, start + Duration::from_millis(120), 10);
        assert_eq!(tick.frames, 1);
        assert_eq!(tick.last_frame, start + Duration::from_millis(100));
        assert_eq!(tick.timeout, Duration::from_millis(80));
    }

    #[test]
    fn cine_tick_skips_overdue_frames() {
        let start = Instant::now();
        let tick = cine_tick(start, start + Duration::from_millis(350), 10);
        assert_eq!(tick.frames, 3);
        assert_eq!(tick.last_frame, start + Duration::from_millis(300));
        assert_eq!(tick.timeout, Duration::from_millis(50));

        let tick = cine_tick(start, start - Duration::from_millis(10), 10);
        assert_eq!((tick.frames, tick.last_frame), (0, start));
    }

    fn playing_frames_app() -> (App<'static>, TempDir) {
        let (mut app, dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        app.enter_image_mode();
        press(&mut app, KeyCode::Char(' '));
        assert!(app.playback.is_some());
        (app, dir)
    }

    fn advance_one_frame(app: &mut App) {
        let last_frame = app.playback.unwrap().last_frame;
        let interval = Duration::from_secs(1) / app.cine_rate.fps();
        app.advance_playback(last_frame + interval);
        update_frames_image(app);
    }

    #[test]
    fn space_toggles_playback_only_in_image_mode_for_multi_frame_images() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.playback, None);

        app.enter_image_mode();
        press(&mut app, KeyCode::Char(' '));
        assert!(app.playback.is_some());
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.playback, None);

        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "single.dcm");
        app.enter_image_mode();
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.playback, None);
        assert_eq!(
            app.status.visible(false).map(|m| (m.level, m.text.as_str())),
            Some((StatusLevel::Info, "Single frame image"))
        );
    }

    #[test]
    fn playback_advances_and_loops_to_the_first_frame() {
        let (mut app, _dir) = playing_frames_app();
        for expected in [1, 2, 0, 1] {
            advance_one_frame(&mut app);
            assert_eq!(shown_frame(&app), Some(expected));
        }

        let last_frame = app.playback.unwrap().last_frame;
        app.advance_playback(last_frame + Duration::from_millis(40));
        assert_eq!(app.current_frame.as_ref().map(|key| key.frame), Some(1));
        app.advance_playback(last_frame + Duration::from_millis(500));
        assert_eq!(app.current_frame.as_ref().map(|key| key.frame), Some(0));
    }

    #[test]
    fn poll_timeout_follows_the_next_frame_while_playing() {
        let (mut app, _dir) = frames_app();
        let now = Instant::now();
        assert_eq!(app.poll_timeout(now), IDLE_POLL_TIMEOUT);

        app.playback = Some(Playback { last_frame: now });
        app.cine_rate = CineRate(app.cine_rate.0 + 5);
        assert_eq!(app.cine_rate.fps(), 40);
        assert_eq!(app.poll_timeout(now + Duration::from_millis(10)), Duration::from_millis(15));
        assert_eq!(app.poll_timeout(now + Duration::from_millis(30)), Duration::from_millis(20));

        app.cine_rate = CineRate(0);
        assert_eq!(app.poll_timeout(now), IDLE_POLL_TIMEOUT);
    }

    #[test]
    fn frame_keys_change_the_rate_while_playing_and_step_while_stopped() {
        let (mut app, _dir) = playing_frames_app();
        assert_eq!(app.cine_rate.fps(), 10);
        press_and_update(&mut app, KeyCode::Char('.'));
        assert_eq!(app.cine_rate.fps(), 15);
        assert_eq!(shown_frame(&app), Some(0));
        for _ in 0..20 {
            press(&mut app, KeyCode::Char('.'));
        }
        assert_eq!(app.cine_rate.fps(), 60);
        for _ in 0..20 {
            press(&mut app, KeyCode::Char(','));
        }
        assert_eq!(app.cine_rate.fps(), 1);
        assert_eq!(shown_frame(&app), Some(0));

        press_and_update(&mut app, KeyCode::End);
        assert_eq!(shown_frame(&app), Some(2));
        assert!(app.playback.is_some());

        press(&mut app, KeyCode::Char(' '));
        press_and_update(&mut app, KeyCode::Char(','));
        assert_eq!(shown_frame(&app), Some(1));
        assert_eq!(app.cine_rate.fps(), 1);

        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.cine_rate.fps(), 1, "rate is kept for the next playback");
    }

    #[test]
    fn playback_stops_when_leaving_image_mode() {
        for key in [KeyCode::Tab, KeyCode::Esc] {
            let (mut app, _dir) = playing_frames_app();
            press(&mut app, key);
            assert!(matches!(app.mode, Mode::Browse));
            assert_eq!(app.playback, None);
        }
    }

    #[test]
    fn playback_stops_when_images_are_toggled_off_or_help_opens() {
        let (mut app, _dir) = playing_frames_app();
        press(&mut app, KeyCode::Char('I'));
        assert_eq!(app.playback, None);

        let (mut app, _dir) = playing_frames_app();
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.playback, None);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Image));
        assert_eq!(app.playback, None);
    }

    #[test]
    fn playback_stops_when_the_shown_file_changes() {
        let (mut app, _dir) = playing_frames_app();
        advance_one_frame(&mut app);
        select_file_and_update(&mut app, "broken.dcm");
        assert_eq!(app.playback, None);
        assert_eq!(shown_frame(&app), Some(0));

        let (mut app, _dir) = playing_frames_app();
        app.mode = Mode::Browse;
        app.advance_playback(Instant::now() + Duration::from_secs(1));
        assert_eq!(app.playback, None);
        assert_eq!(app.current_frame.as_ref().map(|key| key.frame), Some(0));
    }

    #[test]
    fn title_and_footer_show_playback() {
        let (mut app, _dir) = frames_app();
        select_file_and_update(&mut app, "multi.dcm");
        app.enter_image_mode();
        assert!(!app.image_title().contains('▶'), "{}", app.image_title());
        let footer = render_footer_text(&mut app, 200);
        assert!(footer.contains("space play") && footer.contains("? help  Q quit"), "{footer}");

        press(&mut app, KeyCode::Char(' '));
        assert!(app.image_title().contains(" Frame 1/3  ▶ 10 fps "), "{}", app.image_title());
        press(&mut app, KeyCode::Char('.'));
        assert!(app.image_title().contains("▶ 15 fps"), "{}", app.image_title());
    }

    fn meter_with_frames(base: Instant, frames: u32, interval: Duration) -> FpsMeter {
        let mut meter = FpsMeter::default();
        for n in 0..frames {
            meter.record(base + interval * n);
        }
        meter
    }

    #[test]
    fn fps_meter_measures_the_last_second() {
        let base = Instant::now();
        let meter = meter_with_frames(base, 31, Duration::from_secs(1) / 30);
        let last = base + Duration::from_secs(1);
        assert!((meter.fps(last).unwrap() - 30.0).abs() < 0.01, "{:?}", meter.fps(last));

        let meter = meter_with_frames(base, 200, Duration::from_millis(25));
        let last = base + Duration::from_millis(25) * 199;
        assert!((meter.fps(last).unwrap() - 40.0).abs() < 0.01, "{:?}", meter.fps(last));
        assert!(meter.shown.len() <= 41, "old frames are dropped");

        assert_eq!(meter.fps(last + Duration::from_secs(2)), None, "stalled playback");
        assert_eq!(meter_with_frames(base, 1, Duration::ZERO).fps(base), None);
        assert_eq!(FpsMeter::default().fps(base), None);
    }

    #[test]
    fn title_shows_achieved_fps_only_when_clearly_below_the_target() {
        let (mut app, _dir) = playing_frames_app();
        let base = Instant::now();
        let interval = Duration::from_millis(100);
        app.fps_meter = meter_with_frames(base, 11, interval);
        let now = base + interval * 10;
        assert!(app.image_title_at(now).contains(" ▶ 10 fps  "), "{}", app.image_title_at(now));

        app.fps_meter = meter_with_frames(base, 6, interval * 2);
        assert!(app.image_title_at(now).contains(" ▶ 10 fps (5)  "), "{}", app.image_title_at(now));
        assert!(!app.image_title_at(now).contains(" · "), "{}", app.image_title_at(now));
    }

    #[test]
    fn debug_title_shows_achieved_fps_and_upload_stats() {
        let (mut app, _dir) = playing_frames_app();
        app.show_debug_info = true;
        let base = Instant::now();
        let interval = Duration::from_millis(100);
        app.fps_meter = meter_with_frames(base, 11, interval);
        app.last_upload = Some(UploadStats {
            width: 256,
            height: 128,
            raw_bytes: 98304,
            sent_bytes: 10000,
            compressed: true,
            prepare: Duration::from_micros(1500),
            write: Duration::from_millis(4),
        });
        let title = app.image_title_at(base + interval * 10);
        assert!(title.contains(" ▶ 10 fps (10.0) · 256x128 zlib 96→10 KB 1.5+4.0 ms "), "{title}");
    }

    fn upload_header(out: &str) -> &str {
        let start = out.find("\x1b_Ga=t,").unwrap_or_else(|| panic!("no upload in {out:?}"));
        let header = &out[start..];
        &header[..header.find(';').unwrap()]
    }

    #[test]
    fn playback_uploads_downscaled_frames_and_the_full_size_after_stopping() {
        let (mut app, _dir) = playing_frames_app();
        app.image_area = Rect::new(0, 0, 1, 1);
        app.cell_pixel_size = Some((1.0, 1.0));
        let last_frame = app.playback.unwrap().last_frame;
        app.advance_playback(last_frame + Duration::from_millis(100));
        let out = update_frames_image(&mut app);
        assert!(upload_header(&out).contains(",s=1,v=1,"), "{out:?}");
        assert!(app.image.is_downscaled());
        assert_eq!((app.image.width(), app.image.height()), (2, 1));
        assert_eq!(app.fps_meter.shown.len(), 1);
        assert!(update_frames_image(&mut app).is_empty());

        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.playback, None);
        let out = update_frames_image(&mut app);
        assert!(upload_header(&out).contains(",s=2,v=1,"), "{out:?}");
        assert!(!app.image.is_downscaled());
        assert!(update_frames_image(&mut app).is_empty(), "the full size is uploaded once");
    }

    #[test]
    fn playback_does_not_downscale_without_pixel_size_or_when_zoomed_in() {
        let (mut app, _dir) = playing_frames_app();
        app.image_area = Rect::new(0, 0, 1, 1);
        for (cell_pixel_size, zoom) in [(None, 1.0), (Some((1.0, 1.0)), 2.0)] {
            app.cell_pixel_size = cell_pixel_size;
            app.image_view.zoom = zoom;
            let last_frame = app.playback.unwrap().last_frame;
            app.advance_playback(last_frame + Duration::from_millis(100));
            let out = update_frames_image(&mut app);
            assert!(upload_header(&out).contains(",s=2,v=1,"), "{cell_pixel_size:?} {zoom}: {out:?}");
            assert!(!app.image.is_downscaled());
        }
    }

    #[test]
    fn image_transport_selects_zlib_or_direct_upload() {
        let mut app = image_app();
        let node_id = tag_nodes_of(&app, "test.dcm")[0];
        let out = String::from_utf8(select_and_update(&mut app, node_id)).unwrap();
        assert!(upload_header(&out).starts_with("\x1b_Ga=t,f=24,o=z,"), "{}", upload_header(&out));

        let mut app = image_app();
        app.image_transport = ImageTransport::Direct;
        let out = String::from_utf8(select_and_update(&mut app, node_id)).unwrap();
        assert!(upload_header(&out).starts_with("\x1b_Ga=t,f=24,s="), "{}", upload_header(&out));
    }

    /// `a/test.dcm`, `a/sub/test2.dcm` and `z/test.dcm`; the first file in directory order is `a/sub/test2.dcm`.
    fn nested_app(name: &str) -> (App<'static>, TempDir) {
        let dir = temp_copy_of_testdata(&format!("nested-{name}"));
        fs::create_dir_all(dir.join("a/sub")).unwrap();
        fs::create_dir_all(dir.join("z")).unwrap();
        fs::copy(dir.join("test.dcm"), dir.join("z/test.dcm")).unwrap();
        fs::rename(dir.join("test.dcm"), dir.join("a/test.dcm")).unwrap();
        fs::rename(dir.join("test2.dcm"), dir.join("a/sub/test2.dcm")).unwrap();
        let app = new_app(dir.to_str().unwrap());
        (app, TempDir(dir))
    }

    #[test]
    fn new_app_expands_only_the_top_level_and_selects_its_first_node() {
        let (app, _dir) = nested_app("first");
        let tree = &app.tree_widget;
        let texts = |ids: &[tree_widget::Id]| ids.iter().map(|&id| tree.nodes[id].text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&tree.nodes[tree.root_id].children), ["a/ (2 files)", "z/ (1 file)"]);
        assert_eq!(tree.nodes[tree.selected_id].text, "a/ (2 files)");
        assert!(tree.is_open(&tree.root_id));
        assert!(tree.nodes[tree.root_id].children.iter().all(|id| !tree.is_open(id)));
        assert_eq!(app.selected_file(), Some("a/sub/test2.dcm"));
    }

    #[test]
    fn selection_in_nested_file_is_kept_switching_between_directory_and_study_order() {
        let (mut app, _dir) = nested_app("anchor");
        let node_id = element_node(&app, "z/test.dcm", tags::MANUFACTURER);
        app.tree_widget.selected_id = node_id;
        let expected = Some((tags::MANUFACTURER, "z/test.dcm".to_string()));

        for key in ['4', '1', '4', '1'] {
            press(&mut app, KeyCode::Char(key));
            assert_eq!(selected_source(&app), expected, "after {key}");
            let selected = app.tree_widget.selected_id;
            assert_eq!(app.tree_widget.nearest_visible(selected), selected, "after {key}");
        }
    }

    #[test]
    fn nested_file_image_is_read_lazily_and_kept_across_edits() {
        let (mut app, dir) = nested_app("image");
        let file_node = app.tree_widget.file_node("a/sub/test2.dcm").unwrap();
        select_and_update(&mut app, file_node);
        assert!(app.decoded_image.is_some(), "{:?}", app.image_status);
        assert_eq!(
            app.image_dataset.as_ref().map(|cached| cached.file.as_str()),
            Some("a/sub/test2.dcm")
        );

        fs::remove_file(dir.0.join("a/sub/test2.dcm")).unwrap();
        edit_element(&mut app, "a/sub/test2.dcm", tags::PATIENT_NAME, VR::PN, "Edited^Name");
        select_and_update(&mut app, file_node);
        assert!(
            app.decoded_image.is_some(),
            "image is rebuilt from the cache: {:?}",
            app.image_status
        );
        let cached = &app.image_dataset.as_ref().unwrap().dataset;
        assert_eq!(dicom::trimmed_string(cached, tags::PATIENT_NAME).as_deref(), Some("Edited^Name"));

        let other_file = element_node(&app, "z/test.dcm", tags::MANUFACTURER);
        select_and_update(&mut app, other_file);
        select_and_update(&mut app, file_node);
        assert_eq!(app.decoded_image, None);
        let status = app.image_status.clone().unwrap_or_default();
        assert!(status.starts_with("Failed to read a/sub/test2.dcm"), "{status}");
    }

    #[test]
    fn save_writes_nested_files() {
        let (mut app, dir) = nested_app("save");
        edit_element(&mut app, "a/sub/test2.dcm", tags::PATIENT_NAME, VR::PN, "Saved^Name");
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(status_text(&app), "Saved 1 file(s)");
        assert!(app.modified_files.is_empty());
        let saved = crate::file_open::open_file(dir.0.join("a/sub/test2.dcm")).unwrap();
        assert_eq!(dicom::trimmed_string(&saved, tags::PATIENT_NAME).as_deref(), Some("Saved^Name"));
        assert!(saved.element(tags::PIXEL_DATA).is_ok());

        app.undo_cmd();
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(status_text(&app), "Saved 1 file(s)");
    }

    fn multi_edit_element(tag: dicom_core::Tag, vr: VR, value: &str) -> crate::dicom::TagElement {
        dicom_core::DataElement::new(tag, vr, dicom_core::PrimitiveValue::from(value))
    }

    /// Four files of one series: InstanceNumber 3, 1, 2 and none; SliceLocation in all but d.dcm.
    fn multi_edit_app() -> App<'static> {
        let file = |instance: Option<&str>, location: Option<&str>| {
            let item = InMemDicomObject::from_element_iter([multi_edit_element(tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, "9.9")]);
            let mut elements = vec![
                multi_edit_element(tags::PATIENT_ID, VR::LO, "P1"),
                multi_edit_element(tags::PATIENT_NAME, VR::PN, "Doe^John"),
                multi_edit_element(tags::STUDY_INSTANCE_UID, VR::UI, "1.1"),
                multi_edit_element(tags::SERIES_INSTANCE_UID, VR::UI, "1.1.1"),
                multi_edit_element(tags::MANUFACTURER, VR::LO, "Acme"),
                dicom_core::DataElement::new(
                    tags::REFERENCED_IMAGE_SEQUENCE,
                    VR::SQ,
                    dicom_core::value::DataSetSequence::from(vec![item]),
                ),
            ];
            elements.extend(instance.map(|value| multi_edit_element(tags::INSTANCE_NUMBER, VR::IS, value)));
            elements.extend(location.map(|value| multi_edit_element(tags::SLICE_LOCATION, VR::DS, value)));
            DicomData::test_dataset(elements)
        };
        let data = DicomData::from_datasets(
            true,
            vec![
                ("a.dcm", file(Some("3"), Some("5"))),
                ("b.dcm", file(Some("1"), Some("1"))),
                ("c.dcm", file(Some("2"), Some("1"))),
                ("d.dcm", file(None, None)),
            ],
        );
        let param = AppParameter {
            input_path: "dir".to_string(),
            debug: false,
            image_transport: ImageTransport::Auto,
        };
        App::new(param, data)
    }

    fn value_of(app: &App, file: &str, tag: dicom_core::Tag) -> Option<String> {
        dicom::trimmed_string(app.dicom_data.dataset(file).unwrap(), tag)
    }

    fn values_of(app: &App, tag: dicom_core::Tag) -> Vec<Option<String>> {
        ["a.dcm", "b.dcm", "c.dcm", "d.dcm"]
            .iter()
            .map(|file| value_of(app, file, tag))
            .collect()
    }

    fn select_element(app: &mut App, file: &str, tag: dicom_core::Tag) {
        let id = element_node(app, file, tag);
        app.tree_widget.selected_id = id;
        app.tree_widget.open(app.tree_widget.nodes[id].parent_id.unwrap());
    }

    fn replace_field_text(app: &mut App, text: &str) {
        for _ in 0..20 {
            press(app, KeyCode::Backspace);
        }
        type_text(app, text);
    }

    /// `i` on the selected element, then the Scope row widened to its series.
    fn open_series_multi_edit(app: &mut App) {
        press(app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::Edit(_)));
        press(app, KeyCode::Tab);
        press(app, KeyCode::Right);
        assert!(matches!(app.mode, Mode::MultiEdit(_)), "scope not widened");
    }

    fn edit_popup_text(app: &mut App) -> String {
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        match &mut app.mode {
            Mode::Edit(edit) => edit.render(area, &mut buf),
            Mode::MultiEdit(multi_edit) => multi_edit.render(area, &mut buf),
            _ => panic!("no edit popup open"),
        }
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n")
            .collect()
    }

    fn some(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|value| (!value.is_empty()).then(|| value.to_string())).collect()
    }

    #[test]
    fn multi_edit_renumbers_instance_numbers_with_one_rebuild_per_apply_undo_and_redo() {
        let mut app = multi_edit_app();
        press(&mut app, KeyCode::Char('4'));
        select_element(&mut app, "b.dcm", tags::INSTANCE_NUMBER);
        open_series_multi_edit(&mut app);
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Tab);
        replace_field_text(&mut app, "10");
        for _ in 0..3 {
            press(&mut app, KeyCode::Tab);
        }
        press(&mut app, KeyCode::Char(' '));
        let builds = app.tree_builds;
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(values_of(&app, tags::INSTANCE_NUMBER), some(&["12", "10", "11", ""]));
        assert_eq!(app.modified_files, ["a.dcm", "b.dcm", "c.dcm"].map(String::from).into());
        assert_eq!(app.undo_stack.len(), 1);
        assert_eq!(app.tree_builds, builds + 1);
        assert_eq!(status_text(&app), "Update: applied (0020,0013) in 3 files");
        assert_eq!(selected_source(&app), Some((tags::INSTANCE_NUMBER, "b.dcm".to_string())));
        assert_matches_fresh_build(&app, "after multi-edit");

        press(&mut app, KeyCode::Char('u'));
        assert_eq!(values_of(&app, tags::INSTANCE_NUMBER), some(&["3", "1", "2", ""]));
        assert_eq!(app.tree_builds, builds + 2);
        assert_eq!(status_text(&app), "Undo: reverted (0020,0013) in 3 files");
        assert_matches_fresh_build(&app, "after undo");

        press(&mut app, KeyCode::Char('r'));
        assert_eq!(values_of(&app, tags::INSTANCE_NUMBER), some(&["12", "10", "11", ""]));
        assert_eq!(app.tree_builds, builds + 3);
        assert_matches_fresh_build(&app, "after redo");
    }

    #[test]
    fn multi_edit_of_a_non_layout_tag_refreshes_active_and_cached_trees_in_place() {
        let mut app = multi_edit_app();
        visit_all_orders(&mut app);
        select_element(&mut app, "a.dcm", tags::MANUFACTURER);
        press(&mut app, KeyCode::Char('i'));
        replace_field_text(&mut app, "Other");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Right);
        assert!(matches!(app.mode, Mode::MultiEdit(_)));
        let builds = app.tree_builds;
        press(&mut app, KeyCode::Enter);
        assert_eq!(values_of(&app, tags::MANUFACTURER), some(&["Other"; 4]));
        assert_eq!(app.tree_builds, builds);
        assert_matches_fresh_build(&app, "after multi-edit");
        let study = SortOrder::Study { all_levels: false };
        let cached = app.tree_cache.get(&study).expect("study tree stays cached");
        let fresh = study.build_tree(&app.dicom_data);
        assert_eq!(node_texts(cached), node_texts(&fresh));
    }

    #[test]
    fn multi_edit_adds_missing_elements_and_undo_removes_them() {
        let mut app = multi_edit_app();
        select_element(&mut app, "a.dcm", tags::SLICE_LOCATION);
        let open_before = app.tree_widget.open_ids().count();
        open_series_multi_edit(&mut app);
        replace_field_text(&mut app, "7");
        let builds = app.tree_builds;
        press(&mut app, KeyCode::Enter);
        assert_eq!(values_of(&app, tags::SLICE_LOCATION), some(&["7"; 4]));
        assert_eq!(app.tree_builds, builds + 1);
        assert_eq!(app.undo_stack.len(), 1);
        assert_eq!(selected_source(&app), Some((tags::SLICE_LOCATION, "a.dcm".to_string())));
        assert_eq!(app.tree_widget.open_ids().count(), open_before);
        element_node(&app, "d.dcm", tags::SLICE_LOCATION);
        assert_matches_fresh_build(&app, "after adding");

        press(&mut app, KeyCode::Char('u'));
        assert_eq!(values_of(&app, tags::SLICE_LOCATION), some(&["5", "1", "1", ""]));
        assert!(
            !tag_nodes_of(&app, "d.dcm")
                .iter()
                .any(|&id| app.tree_widget.nodes[id].source.as_ref().unwrap().tag == tags::SLICE_LOCATION)
        );
        assert_eq!(selected_source(&app), Some((tags::SLICE_LOCATION, "a.dcm".to_string())));
        assert_matches_fresh_build(&app, "after undo");
    }

    #[test]
    fn multi_edit_from_a_tag_header_covers_the_whole_series() {
        let mut app = multi_edit_app();
        press(&mut app, KeyCode::Char('2'));
        let header = app
            .tree_widget
            .nodes
            .iter()
            .find(|(_, node)| node.source.is_none() && node.text.contains("SliceLocation"))
            .map(|(id, _)| id)
            .unwrap();
        app.tree_widget.selected_id = header;
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::MultiEdit(_)));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::BackTab);
        replace_field_text(&mut app, "3");
        let builds = app.tree_builds;
        press(&mut app, KeyCode::Enter);
        assert_eq!(values_of(&app, tags::SLICE_LOCATION), some(&["3", "3", "3", ""]));
        assert_eq!(app.tree_builds, builds);
        assert_matches_fresh_build(&app, "after multi-edit in tag order");
    }

    #[test]
    fn multi_edit_on_a_hierarchy_node_asks_for_the_tag() {
        let mut app = multi_edit_app();
        press(&mut app, KeyCode::Char('2'));
        app.tree_widget.selected_id = app.tree_widget.root_id;
        press(&mut app, KeyCode::Char('i'));
        let Mode::MultiEdit(multi_edit) = &mut app.mode else {
            panic!("multi-edit not opened");
        };
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        multi_edit.render(area, &mut buf);
        let text: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|pos| buf[pos].symbol().to_string())
            .collect();
        assert!(text.contains("enter a tag as (gggg,eeee) or a keyword"), "{text}");

        type_text(&mut app, "SliceThickness");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "2");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(values_of(&app, tags::SLICE_THICKNESS), some(&["2"; 4]));
        assert_matches_fresh_build(&app, "after adding in tag order");
    }

    #[test]
    fn person_name_is_edited_in_component_fields_and_applied() {
        let mut app = multi_edit_app();
        select_element(&mut app, "a.dcm", tags::PATIENT_NAME);
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::Edit(_)));
        press(&mut app, KeyCode::Tab);
        replace_field_text(&mut app, "Jane");
        press(&mut app, KeyCode::Down);
        type_text(&mut app, "Q");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(value_of(&app, "a.dcm", tags::PATIENT_NAME).as_deref(), Some("Doe^Jane^Q"));
        assert_eq!(value_of(&app, "b.dcm", tags::PATIENT_NAME).as_deref(), Some("Doe^John"));
    }

    #[test]
    fn sequences_and_their_elements_have_no_wider_scope() {
        let mut app = multi_edit_app();
        select_element(&mut app, "a.dcm", tags::REFERENCED_IMAGE_SEQUENCE);
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::Browse));

        let nested = app
            .tree_widget
            .nodes
            .iter()
            .find(|(id, node)| {
                node.source.as_ref().is_some_and(|s| s.tag == tags::REFERENCED_SOP_INSTANCE_UID)
                    && app.tree_widget.has_ancestor_with_source(*id)
            })
            .map(|(id, _)| id)
            .unwrap();
        app.tree_widget.selected_id = nested;
        press(&mut app, KeyCode::Char('i'));
        assert!(app.edit_target.as_ref().is_some_and(|target| target.scopes.is_empty()));
        assert!(!edit_popup_text(&mut app).contains("Scope"));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Right);
        assert!(matches!(app.mode, Mode::Edit(_)));
    }

    #[test]
    fn edit_scope_row_widens_to_the_series_with_the_typed_value_and_applies_as_one_step() {
        let mut app = multi_edit_app();
        select_element(&mut app, "b.dcm", tags::MANUFACTURER);
        press(&mut app, KeyCode::Char('i'));
        let text = edit_popup_text(&mut app);
        assert!(text.contains("Scope    This file   also: Series (4 files)"), "{text}");
        replace_field_text(&mut app, "Typed");
        press(&mut app, KeyCode::Tab);
        assert!(edit_popup_text(&mut app).contains("‹ This file ›"));
        press(&mut app, KeyCode::Char('l'));
        let text = edit_popup_text(&mut app);
        assert!(text.contains("Multi-Edit") && text.contains("Series (4 files)"), "{text}");
        type_text(&mut app, "X");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert!(app.edit_target.is_none());
        assert_eq!(values_of(&app, tags::MANUFACTURER), some(&["TypedX"; 4]));
        assert_eq!(app.undo_stack.len(), 1);
        press(&mut app, KeyCode::Char('u'));
        assert_eq!(values_of(&app, tags::MANUFACTURER), some(&["Acme"; 4]));
    }

    #[test]
    fn multi_edit_scope_back_to_this_file_returns_to_the_edit_popup() {
        let mut app = multi_edit_app();
        select_element(&mut app, "a.dcm", tags::PATIENT_NAME);
        press(&mut app, KeyCode::Char('i'));
        press(&mut app, KeyCode::Tab);
        replace_field_text(&mut app, "Jane");
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Right);
        assert!(matches!(app.mode, Mode::MultiEdit(_)));
        assert!(edit_popup_text(&mut app).contains("Jane"));
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Left);
        assert!(matches!(app.mode, Mode::Edit(_)));
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(value_of(&app, "a.dcm", tags::PATIENT_NAME).as_deref(), Some("Doe^Jane"));
        assert_eq!(value_of(&app, "b.dcm", tags::PATIENT_NAME).as_deref(), Some("Doe^John"));
    }

    #[test]
    fn edit_on_a_series_node_opens_the_multi_edit_with_a_typed_tag() {
        let mut app = multi_edit_app();
        press(&mut app, KeyCode::Char('4'));
        let series = app.tree_widget.nodes[app.tree_widget.root_id].children[0];
        app.tree_widget.selected_id = series;
        press(&mut app, KeyCode::Char('i'));
        let text = edit_popup_text(&mut app);
        assert!(text.contains("enter a tag as (gggg,eeee) or a keyword"), "{text}");
        type_text(&mut app, "StationName");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "S1");
        press(&mut app, KeyCode::Enter);
        assert_eq!(values_of(&app, tags::STATION_NAME), some(&["S1"; 4]));
    }

    #[test]
    fn m_no_longer_opens_the_multi_edit() {
        let mut app = multi_edit_app();
        select_element(&mut app, "a.dcm", tags::MANUFACTURER);
        press(&mut app, KeyCode::Char('m'));
        assert!(matches!(app.mode, Mode::Browse));
        app.tree_widget.selected_id = app.tree_widget.root_id;
        press(&mut app, KeyCode::Char('m'));
        assert!(matches!(app.mode, Mode::Browse));
    }

    #[test]
    fn multi_edit_popup_hides_image_placement() {
        let mut app = shown_image_app();
        app.tree_widget.selected_id = app.tree_widget.file_node("test.dcm").unwrap();
        place(&mut app);
        press(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::MultiEdit(_)));
        let hidden = place(&mut app);
        assert!(!hidden.contains("a=p") && hidden.contains("a=d,d=i,"), "{hidden:?}");

        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Browse));
        let restored = place(&mut app);
        assert!(restored.contains("a=p") && !restored.contains("a=t"), "{restored:?}");
    }
}

#[cfg(test)]
mod load_timing {
    use super::*;
    use std::path::Path;

    fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
        let start = Instant::now();
        let result = f();
        (result, start.elapsed())
    }

    fn press(app: &mut App, key: char) -> Duration {
        timed(|| app.handle_key_event(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))).1
    }

    fn last_node_in_tree_order(tree: &tree_widget::TreeWidget) -> tree_widget::Id {
        let mut id = tree.root_id;
        while let Some(&last) = tree.nodes[id].children.last() {
            id = last;
        }
        id
    }

    /// Prints switch, prebuild, search, sibling and edit times on the trees of a (large) directory, e.g.
    /// `DCMTAGGER_BENCH_DIR=/path/to/data cargo test --release load_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a directory in DCMTAGGER_BENCH_DIR"]
    fn tree_cache_timing() {
        let Some(path) = std::env::var_os("DCMTAGGER_BENCH_DIR").filter(|p| Path::new(p).exists()) else {
            println!("DCMTAGGER_BENCH_DIR not set or missing, skipping");
            return;
        };
        let dicom_data = DicomData::load(Path::new(&path), None).unwrap();
        let param = AppParameter {
            input_path: path.to_string_lossy().into_owned(),
            debug: false,
            image_transport: ImageTransport::Auto,
        };
        let (mut app, elapsed) = timed(|| App::new(param, dicom_data));
        println!("initial tree (order 1): {elapsed:?}");

        app.prebuild.enabled = true;
        let start = Instant::now();
        app.start_prebuild();
        let receiver = &app.prebuild.channel.as_ref().unwrap().1;
        let prebuilt: Vec<_> = (0..4).map(|_| receiver.recv().unwrap()).collect();
        println!("background prebuild of the 4 other orders incl. search index: {:?}", start.elapsed());
        for tree in prebuilt {
            app.store_prebuilt_tree(tree);
        }

        let builds = app.tree_builds;
        for key in ['4', '4', '1', '2', '3', '4', '1', '2', '1'] {
            let elapsed = press(&mut app, key);
            println!("switch with key {key} to cached {:?}: {elapsed:?}", app.sort_order);
        }
        assert_eq!(app.tree_builds, builds);

        let query = app.tree_widget.nodes[last_node_in_tree_order(&app.tree_widget)].text.to_lowercase();
        let root_id = app.tree_widget.root_id;
        let (_, walk) = timed(|| {
            let mut id = root_id;
            while let Some(next) = app.tree_widget.next(id, false) {
                if app.tree_widget.nodes[next].text.to_lowercase().contains(&query) {
                    break;
                }
                id = next;
            }
        });
        println!("search by tree walk with to_lowercase (before), hit at the end: {walk:?}");
        let (_, index_build) = timed(|| app.tree_widget.build_search_index());
        println!("search index build for the active tree (once, lazily): {index_build:?}");
        let mut per_key = Vec::new();
        for len in 1..=query.chars().count() {
            app.input_text = Some(format!("/{}", query.chars().take(len).collect::<String>()));
            per_key.push(timed(|| app.try_search(SearchDirection::Forward, root_id)).1);
        }
        println!(
            "search per keystroke while typing the text of the last node ({} keys): max {:?}",
            per_key.len(),
            per_key.iter().max().unwrap()
        );
        app.input_text = Some("/no such text in any node".to_string());
        let (_, no_hit) = timed(|| app.try_search(SearchDirection::Forward, root_id));
        println!("search without a hit (whole tree): {no_hit:?}");

        for key in ['1', '2'] {
            press(&mut app, key);
            let tree = &mut app.tree_widget;
            let (parent, _) = tree.nodes.iter().max_by_key(|(_, node)| node.children.len()).unwrap();
            let children = tree.nodes[parent].children.clone();
            tree.selected_id = children[0];
            let (_, elapsed) = timed(|| {
                for _ in 1..children.len() {
                    tree.select_next_sibling();
                }
            });
            assert_eq!(tree.selected_id, *children.last().unwrap());
            println!(
                "next sibling in {:?} over {} siblings: {:?} per step",
                app.sort_order,
                children.len(),
                elapsed / children.len() as u32
            );
        }

        press(&mut app, '1');
        app.receive_prebuilt_trees();
        for tag in [tags::MANUFACTURER, tags::SERIES_DESCRIPTION] {
            let file = app
                .dicom_data
                .dataset_keys()
                .find(|&key| app.dicom_data.dataset(key).unwrap().element(tag).is_ok());
            let Some(file) = file.map(str::to_string) else { continue };
            let element = app.dicom_data.dataset(&file).unwrap().element(tag).unwrap().clone();
            let cached = app.tree_cache.len();
            let (_, elapsed) = timed(|| app.execute_cmd(Box::new(BatchEditCmd::single(file, element.clone(), element))));
            println!(
                "edit {tag} in order 1 with {cached} cached trees: {elapsed:?}, {} trees still cached",
                app.tree_cache.len()
            );
        }
        let (_, elapsed) = timed(|| press(&mut app, '2'));
        println!("switch to order 2 after an edit (built in the foreground): {elapsed:?}");
        app.input_text = Some("/no such text in any node".to_string());
        let root_id = app.tree_widget.root_id;
        let (_, elapsed) = timed(|| app.try_search(SearchDirection::Forward, root_id));
        println!("first search in a newly built or edited tree (builds the index): {elapsed:?}");

        press(&mut app, '1');
        let root_id = app.tree_widget.root_id;
        app.tree_widget.invalidate_rows();
        let (_, elapsed) = timed(|| app.tree_widget.visible_count());
        println!("row counts of the active tree from scratch (once per build): {elapsed:?}");
        let (_, expand) = timed(|| app.tree_widget.expand_recursive(root_id));
        let (visible, elapsed) = timed(|| app.tree_widget.visible_nodes());
        println!(
            "E on the root incl. row counts: {expand:?}; full visible_nodes (old per-render cost): {elapsed:?} for {} nodes",
            visible.len()
        );
        let last_id = *visible.last().unwrap();
        app.tree_widget.selected_id = last_id;
        let (_, elapsed) = timed(|| app.tree_widget.scroll_to_selection(40));
        println!("scroll_to_selection with the last node selected: {elapsed:?}");
        app.tree_widget.selected_id = root_id;
        let (_, elapsed) = timed(|| app.tree_widget.scroll_to_selection(40));
        println!("scroll_to_selection with the first node selected: {elapsed:?}");
        app.tree_widget.selected_id = last_id;
        app.show_image = false;
        let area = Rect::new(0, 0, 160, 50);
        let mut buf = Buffer::empty(area);
        let (_, elapsed) = timed(|| app.render(area, &mut buf));
        println!("full render of the app after E: {elapsed:?}");
        let deep_id = app.tree_widget.nodes[last_id].parent_id.unwrap();
        for (name, id) in [("root", root_id), ("a deep node", deep_id)] {
            let (_, close) = timed(|| app.tree_widget.toggle(id));
            let (_, open) = timed(|| app.tree_widget.toggle(id));
            println!("toggle of {name} after E: close {close:?}, open {open:?}");
        }
        let (_, elapsed) = timed(|| app.tree_widget.reset_view());
        println!("reset_view after E (snapshot restore): {elapsed:?}");
        app.tree_widget.expand_recursive(root_id);
        app.tree_widget.collapse_recursive(root_id);

        app.modified_files = app.dicom_data.dataset_keys().map(str::to_string).collect();
        app.modified_tags = app
            .modified_files
            .iter()
            .map(|file| (file.clone(), HashSet::from([tags::MANUFACTURER])))
            .collect();
        for key in ['1', '2', '4'] {
            press(&mut app, key);
            app.modification_generation += 1;
            let (_, elapsed) = timed(|| app.update_highlighted_nodes());
            println!(
                "highlighted nodes with all files modified (one tag each) in {:?}: {elapsed:?}",
                app.sort_order
            );
        }
    }
}
