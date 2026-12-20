use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::thumbnails::{ThumbnailCache, ThumbnailWorker, thumb_bytes};
use dicom_core::{DataElement, PrimitiveValue, VR};

const PANEL: Rect = Rect::new(30, 0, 50, 30);

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Series<'s> {
    uid: &'s str,
    number: &'s str,
    modality: &'s str,
    description: &'s str,
}

const CT: Series = Series {
    uid: "1.1.1",
    number: "1",
    modality: "CT",
    description: "Alpha",
};
const MR: Series = Series {
    uid: "1.1.2",
    number: "2",
    modality: "MR",
    description: "Beta",
};

fn write_file(dir: &Path, name: &str, series: &Series, instance: u32, with_pixels: bool) {
    let mut elements = vec![
        DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
        DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(format!("{}.{instance}", series.uid)),
        ),
        DataElement::new(tags::PATIENT_ID, VR::LO, PrimitiveValue::from("P1")),
        DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.1")),
        DataElement::new(tags::SERIES_INSTANCE_UID, VR::UI, PrimitiveValue::from(series.uid)),
        DataElement::new(tags::SERIES_NUMBER, VR::IS, PrimitiveValue::from(series.number)),
        DataElement::new(tags::MODALITY, VR::CS, PrimitiveValue::from(series.modality)),
        DataElement::new(tags::SERIES_DESCRIPTION, VR::LO, PrimitiveValue::from(series.description)),
        DataElement::new(tags::INSTANCE_NUMBER, VR::IS, PrimitiveValue::from(instance.to_string())),
    ];
    if with_pixels {
        elements.extend([
            DataElement::new(tags::SAMPLES_PER_PIXEL, VR::US, PrimitiveValue::from(1u16)),
            DataElement::new(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
            DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(4u16)),
            DataElement::new(tags::COLUMNS, VR::US, PrimitiveValue::from(4u16)),
            DataElement::new(tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(8u16)),
            DataElement::new(tags::BITS_STORED, VR::US, PrimitiveValue::from(8u16)),
            DataElement::new(tags::HIGH_BIT, VR::US, PrimitiveValue::from(7u16)),
            DataElement::new(tags::PIXEL_REPRESENTATION, VR::US, PrimitiveValue::from(0u16)),
            DataElement::new(tags::PIXEL_DATA, VR::OB, PrimitiveValue::U8((0..16u8).map(|v| v * 16).collect())),
        ]);
    }
    let file = InMemDicomObject::from_element_iter(elements)
        .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
        .unwrap();
    file.write_to_file(dir.join(name)).unwrap();
}

fn temp_dir(name: &str) -> PathBuf {
    static NEXT_DIR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("dcmtagger-grid-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn load(dir: &Path) -> App<'static> {
    let param = AppParameter {
        input_path: dir.to_string_lossy().into_owned(),
        debug: false,
        image_transport: ImageTransport::Direct,
    };
    let mut app = App::new(param, DicomData::load(dir, None).unwrap());
    app.thumbs.worker = ThumbnailWorker::synchronous();
    app.grid.debounce = Duration::ZERO;
    app
}

/// Series CT (a1–a3) and MR (b1, b2) of one study, all files in one directory.
fn two_series_app(name: &str) -> (App<'static>, TempDir) {
    let dir = temp_dir(name);
    for instance in 1..=3 {
        write_file(&dir, &format!("a{instance}.dcm"), &CT, instance, true);
    }
    for instance in 1..=2 {
        write_file(&dir, &format!("b{instance}.dcm"), &MR, instance, true);
    }
    let mut app = load(&dir);
    app.sort_by_study();
    (app, TempDir(dir))
}

fn file_node(app: &App, key: &str) -> tree_widget::Id {
    app.tree_widget.file_node(key).unwrap()
}

fn parent(app: &App, id: tree_widget::Id) -> tree_widget::Id {
    app.tree_widget.nodes[id].parent_id.unwrap()
}

fn study_node(app: &App) -> tree_widget::Id {
    parent(app, parent(app, file_node(app, "a1.dcm")))
}

fn draw(app: &mut App) -> String {
    let mut out = Vec::new();
    app.update_image(&mut out);
    app.thumbs.receive();
    app.layout_grid(PANEL);
    app.place_image(&mut out, PANEL);
    String::from_utf8(out).unwrap()
}

fn select_and_draw(app: &mut App, id: tree_widget::Id) -> String {
    app.tree_widget.selected_id = id;
    draw(app)
}

fn select_study(app: &mut App) -> String {
    let id = study_node(app);
    select_and_draw(app, id)
}

fn select_file(app: &mut App, key: &str) -> String {
    let id = file_node(app, key);
    select_and_draw(app, id)
}

fn grid_keys(app: &App, id: tree_widget::Id) -> Vec<Option<String>> {
    match app.node_preview(id) {
        Some(Preview::Grid(grid)) => grid.series.iter().map(|series| series.image.clone().map(|key| key.file)).collect(),
        other => panic!("no grid: {other:?}"),
    }
}

fn panel_text(app: &App) -> String {
    let mut buf = Buffer::empty(Rect::new(0, 0, 80, 30));
    app.render_image_panel(PANEL, &mut buf);
    (PANEL.y..PANEL.bottom())
        .map(|y| (PANEL.x..PANEL.right()).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::from(code));
}

#[test]
fn nodes_with_several_series_show_a_grid_in_every_sort_order() {
    let (mut app, _dir) = two_series_app("orders");
    let study = study_node(&app);
    let series = parent(&app, file_node(&app, "a1.dcm"));

    assert_eq!(grid_keys(&app, study), [Some("a2.dcm".to_string()), Some("b2.dcm".to_string())]);
    assert!(matches!(app.node_preview(series), Some(Preview::Single(key)) if key.file == "a2.dcm"));
    assert!(matches!(app.node_preview(file_node(&app, "b1.dcm")), Some(Preview::Single(key)) if key.file == "b1.dcm"));
    assert_eq!(app.node_preview(app.tree_widget.root_id), None);

    app.sort_by_tag(0);
    let study = app.tree_widget.nodes[app.tree_widget.root_id].children[0];
    assert_eq!(grid_keys(&app, study), [Some("a2.dcm".to_string()), Some("b2.dcm".to_string())]);

    let dir = temp_dir("orders-dirs");
    fs::create_dir_all(dir.join("x")).unwrap();
    write_file(&dir, "x/a1.dcm", &CT, 1, true);
    write_file(&dir, "x/b1.dcm", &MR, 1, true);
    write_file(&dir, "y.dcm", &MR, 2, true);
    let app = load(&dir);
    let x = app.tree_widget.nodes[app.tree_widget.root_id].children[0];
    assert_eq!(grid_keys(&app, x), [Some("x/a1.dcm".to_string()), Some("x/b1.dcm".to_string())]);
    drop(TempDir(dir));
}

#[test]
fn grid_uploads_and_places_one_thumbnail_per_series_and_hides_the_main_image() {
    let (mut app, _dir) = two_series_app("upload");
    let out = select_file(&mut app, "a1.dcm");
    assert!(out.contains("a=t,f=24,s=4,v=4,i=100,"), "main image uploaded: {out:?}");

    let out = select_study(&mut app);
    assert_eq!(out.matches("a=t,").count(), 2, "{out:?}");
    assert!(
        out.contains("a=t,f=24,s=4,v=4,i=1000,") && out.contains("a=t,f=24,s=4,v=4,i=1001,"),
        "{out:?}"
    );
    assert_eq!(
        out.matches("a=p,i=1000,p=1,").count() + out.matches("a=p,i=1001,p=1,").count(),
        2,
        "{out:?}"
    );
    assert!(out.contains("\x1b_Ga=d,d=i,i=100,p=100\x1b\\"), "main placement hidden: {out:?}");
    assert!(!out.contains("a=d,d=I,i=100\x1b"), "main image is kept: {out:?}");
    assert!(app.image_title().contains("Study · 2 series"), "{}", app.image_title());

    let out = draw(&mut app);
    assert_eq!(out.matches("a=t,").count(), 0, "no re-upload: {out:?}");
    assert_eq!(out.matches("a=p,").count(), 2, "{out:?}");

    let out = select_file(&mut app, "a1.dcm");
    assert!(
        out.contains("\x1b_Ga=d,d=i,i=1000,p=1\x1b\\") && out.contains("\x1b_Ga=d,d=i,i=1001,p=1\x1b\\"),
        "{out:?}"
    );
    assert!(!out.contains("a=t,"), "main image placed again without upload: {out:?}");
    assert!(out.contains("a=p,i=100,p=100,"), "{out:?}");
}

#[test]
fn grid_cells_show_labels_and_placeholders() {
    let (mut app, dir) = two_series_app("labels");
    write_file(
        &dir.0,
        "c1.dcm",
        &Series {
            uid: "1.1.3",
            number: "3",
            modality: "SR",
            description: "Report",
        },
        1,
        false,
    );
    let mut app2 = load(&dir.0);
    app2.sort_by_study();
    app2.grid.debounce = Duration::from_secs(3600);
    select_study(&mut app2);

    let text = panel_text(&app2);
    assert!(text.contains("#1 CT Alpha · 3 img"), "{text}");
    assert!(text.contains("#2 MR Beta · 2 img"), "{text}");
    assert!(text.contains("#3 SR Report · 1 img"), "{text}");
    assert!(text.contains("no image"), "{text}");
    assert_eq!(text.matches('…').count(), 2, "pending until the debounce passed: {text}");
    assert_eq!(app2.thumbs.cache.len(), 0);

    select_study(&mut app);
    assert!(!panel_text(&app).contains('…'));
}

#[test]
fn debounce_delays_reading_until_the_selection_stays() {
    let (mut app, _dir) = two_series_app("debounce");
    app.grid.debounce = Duration::from_secs(3600);
    let out = select_study(&mut app);
    assert!(!out.contains("a=t,"), "{out:?}");

    app.grid.since = Some(Instant::now() - Duration::from_secs(3601));
    let out = draw(&mut app);
    assert_eq!(out.matches("a=t,").count(), 2, "{out:?}");
}

#[test]
fn overlays_hide_the_thumbnails_and_restore_them_without_upload() {
    let (mut app, _dir) = two_series_app("overlay");
    select_study(&mut app);

    app.show_help();
    let out = draw(&mut app);
    assert!(out.contains("a=d,d=i,i=1000,p=1") && out.contains("a=d,d=i,i=1001,p=1"), "{out:?}");
    assert!(!out.contains("a=p,"), "{out:?}");

    app.hide_help();
    let out = draw(&mut app);
    assert_eq!(out.matches("a=p,").count(), 2, "{out:?}");
    assert!(!out.contains("a=t,"), "{out:?}");

    app.open_multi_edit();
    assert!(matches!(app.mode, Mode::MultiEdit(_)));
    let out = draw(&mut app);
    assert!(!out.contains("a=p,"), "{out:?}");
}

#[test]
fn tab_l_enter_selects_the_second_series_and_shows_its_image() {
    let (mut app, _dir) = two_series_app("enter");
    select_study(&mut app);
    press(&mut app, KeyCode::Tab);
    assert!(matches!(app.mode, Mode::Image));
    draw(&mut app);
    assert!(panel_text(&app).contains("#1 CT Alpha"));

    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.grid.cursor, 1);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.grid.cursor, 1, "clamped at the last series");
    press(&mut app, KeyCode::Char('+'));
    assert_eq!(status_text(&app), GRID_KEY_INFO);
    press(&mut app, KeyCode::Enter);

    assert_eq!(app.tree_widget.selected_id, parent(&app, file_node(&app, "b1.dcm")));
    assert!(matches!(app.mode, Mode::Image));
    let out = draw(&mut app);
    assert_eq!(app.shown_image.as_ref().map(|key| key.file.as_str()), Some("b2.dcm"));
    assert!(out.contains("a=d,d=i,i=1000,p=1"), "{out:?}");
}

#[test]
fn enter_on_a_series_split_over_directories_selects_its_middle_file() {
    let dir = temp_dir("split");
    fs::create_dir_all(dir.join("x")).unwrap();
    fs::create_dir_all(dir.join("y")).unwrap();
    write_file(&dir, "x/a1.dcm", &CT, 1, true);
    write_file(&dir, "y/a2.dcm", &CT, 2, true);
    write_file(&dir, "y/b1.dcm", &MR, 1, true);
    let _dir = TempDir(dir.clone());
    let mut app = load(&dir);
    assert_eq!(app.node_preview(app.tree_widget.root_id), None, "the root shows no grid");
    let y = app.tree_widget.nodes[app.tree_widget.root_id].children[1];
    select_and_draw(&mut app, y);
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.tree_widget.selected_id, file_node(&app, "y/a2.dcm"));

    select_and_draw(&mut app, y);
    press(&mut app, KeyCode::Char('l'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.tree_widget.selected_id, file_node(&app, "y/b1.dcm"));
}

#[test]
fn an_edit_invalidates_the_thumbnail_of_the_edited_file() {
    let (mut app, _dir) = two_series_app("edit");
    select_study(&mut app);
    let old = app.dicom_data.dataset("b2.dcm").unwrap().element(tags::MODALITY).unwrap().clone();
    let new = DataElement::new(tags::MODALITY, VR::CS, PrimitiveValue::from("OT"));
    app.execute_cmd(Box::new(BatchEditCmd::single("b2.dcm".into(), old, new)));

    let key = |file: &str| ImageKey {
        file: file.into(),
        frame: 0,
    };
    assert!(!app.thumbs.is_available(&key("b2.dcm")));
    assert!(app.thumbs.is_available(&key("a2.dcm")));
    let out = select_study(&mut app);
    assert!(out.contains("\x1b_Ga=d,d=I,i=1001\x1b\\"), "{out:?}");
    assert_eq!(out.matches("a=t,").count(), 1, "{out:?}");
}

#[test]
fn overlay_toggle_invalidates_all_thumbnails() {
    let (mut app, _dir) = two_series_app("overlay-toggle");
    select_study(&mut app);
    app.toggle_overlays();
    assert_eq!(app.thumbs.cache.len(), 0);
    let out = draw(&mut app);
    assert!(out.contains("a=d,d=I,i=1000") && out.contains("a=d,d=I,i=1001"), "{out:?}");
    assert_eq!(out.matches("a=t,").count(), 2, "{out:?}");
}

#[test]
fn large_files_get_a_placeholder_instead_of_a_thumbnail() {
    let (mut app, _dir) = two_series_app("large");
    app.thumbs.worker.set_max_file_bytes(16);
    let out = select_study(&mut app);
    assert!(!out.contains("a=t,"), "{out:?}");
    assert!(panel_text(&app).contains("large file"), "{}", panel_text(&app));
}

#[test]
fn images_off_hide_the_grid_and_cancel_reading() {
    let (mut app, _dir) = two_series_app("off");
    select_study(&mut app);
    app.toggle_images();
    let out = draw(&mut app);
    assert!(out.contains("a=d,d=i,i=1000,p=1"), "{out:?}");
    assert!(app.shown_grid().is_none());
    assert!(app.grid.node.is_none());
}

#[test]
fn pages_hold_what_fits_and_page_keys_move_the_cursor() {
    let dir = temp_dir("pages");
    for n in 1..=80u32 {
        let uid = format!("1.1.{n}");
        let number = n.to_string();
        let series = Series {
            uid: &uid,
            number: &number,
            modality: "CT",
            description: "S",
        };
        write_file(&dir, &format!("s{n:02}.dcm"), &series, 1, true);
    }
    let _dir = TempDir(dir.clone());
    let mut app = load(&dir);
    app.sort_by_study();
    let study = parent(&app, parent(&app, file_node(&app, "s01.dcm")));
    select_and_draw(&mut app, study);
    let per_page = app.grid.layout.per_page;
    assert!(per_page < 80 && app.grid.layout.cells.len() == per_page + 1, "{:?}", app.grid.layout);
    assert!(panel_text(&app).contains(&format!("+{}", 80 - per_page)));
    assert!(app.image_title().contains(&format!("page 1/{}", 80usize.div_ceil(per_page))));

    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::PageDown);
    assert_eq!(app.grid.cursor, per_page);
    let out = draw(&mut app);
    assert!(app.image_title().contains("page 2/"), "{}", app.image_title());
    assert!(out.contains("a=p,"), "{out:?}");
    press(&mut app, KeyCode::PageUp);
    assert_eq!(app.grid.cursor, 0);
    press(&mut app, KeyCode::PageUp);
    assert_eq!(app.grid.cursor, 0);
}

fn status_text<'b>(app: &'b App) -> &'b str {
    app.status.visible(true).map_or("", |message| message.text.as_str())
}

#[test]
fn enter_in_tag_order_selects_the_series_node() {
    let (mut app, _dir) = two_series_app("tag-enter");
    app.sort_by_tag(0);
    let study = app.tree_widget.nodes[app.tree_widget.root_id].children[0];
    select_and_draw(&mut app, study);
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);

    assert_eq!(app.tree_widget.selected_id, app.tree_widget.nodes[study].children[1]);
    draw(&mut app);
    assert_eq!(app.shown_image.as_ref().map(|key| key.file.as_str()), Some("b2.dcm"));
}

fn image_key(file: &str) -> ImageKey {
    ImageKey {
        file: file.into(),
        frame: 0,
    }
}

fn prefetch(app: &mut App) {
    app.thumbs.prefetch_enabled = true;
    app.prefetch_thumbnails();
    app.thumbs.receive();
}

#[test]
fn startup_prefetch_shows_a_study_grid_without_reading_and_uploads_only_when_shown() {
    let (mut app, dir) = two_series_app("prefetch");
    let out = select_file(&mut app, "a1.dcm");
    assert!(!out.contains("i=1000"), "{out:?}");
    prefetch(&mut app);
    assert!(app.thumbs.is_available(&image_key("a2.dcm")) && app.thumbs.is_available(&image_key("b2.dcm")));
    let out = draw(&mut app);
    assert!(
        !out.contains("a=t,"),
        "prefetched thumbnails are not uploaded before they are shown: {out:?}"
    );

    for file in ["a1.dcm", "a2.dcm", "a3.dcm", "b1.dcm", "b2.dcm"] {
        fs::remove_file(dir.0.join(file)).unwrap();
    }
    app.grid.debounce = Duration::from_secs(3600);
    let out = select_study(&mut app);
    assert_eq!(out.matches("a=t,").count(), 2, "{out:?}");
    assert!(!panel_text(&app).contains('…'), "{}", panel_text(&app));
}

#[test]
fn prefetch_does_not_evict_and_stops_at_the_cache_budget() {
    let (mut app, _dir) = two_series_app("prefetch-budget");
    prefetch(&mut app);
    let one = thumb_bytes(app.thumbs.cache.peek(&image_key("a2.dcm")).unwrap());

    let (mut app, _dir2) = two_series_app("prefetch-budget2");
    app.thumbs.cache = ThumbnailCache::with_budget(2 * one + one / 2);
    app.thumbs.cache.insert(image_key("other"), Err("x".repeat(one - 64)));
    prefetch(&mut app);

    assert!(app.thumbs.cache.peek(&image_key("other")).is_some(), "not evicted");
    assert_eq!(app.thumbs.cache.len(), 2);
    assert!(app.thumbs.is_available(&image_key("a2.dcm")));
    assert!(!app.thumbs.is_available(&image_key("b2.dcm")));
    assert!(
        !app.thumbs.needs_prefetch(app.prebuild.generation()),
        "not queued again in the same epoch"
    );
}

#[test]
fn prefetch_skips_series_without_pixels_and_does_not_read_large_files() {
    let (_, dir) = two_series_app("prefetch-skip");
    write_file(
        &dir.0,
        "c1.dcm",
        &Series {
            uid: "1.1.3",
            number: "3",
            modality: "SR",
            description: "Report",
        },
        1,
        false,
    );
    let mut app = load(&dir.0);
    app.thumbs.worker.set_max_file_bytes(16);
    prefetch(&mut app);

    assert_eq!(app.thumbs.cache.len(), 2);
    for file in ["a2.dcm", "b2.dcm"] {
        assert!(
            matches!(app.thumbs.cache.peek(&image_key(file)), Some(Err(message)) if message.contains("large file")),
            "{file}"
        );
    }
}

#[test]
fn prefetch_is_queued_again_after_a_data_change_or_the_overlay_toggle() {
    let (mut app, _dir) = two_series_app("prefetch-requeue");
    prefetch(&mut app);
    let old = app.dicom_data.dataset("b2.dcm").unwrap().element(tags::MODALITY).unwrap().clone();
    let new = DataElement::new(tags::MODALITY, VR::CS, PrimitiveValue::from("OT"));
    app.execute_cmd(Box::new(BatchEditCmd::single("b2.dcm".into(), old, new)));
    assert!(!app.thumbs.is_available(&image_key("b2.dcm")));
    assert!(app.thumbs.needs_prefetch(app.prebuild.generation()));
    prefetch(&mut app);
    assert!(app.thumbs.is_available(&image_key("b2.dcm")));

    app.toggle_overlays();
    assert_eq!(app.thumbs.cache.len(), 0);
    prefetch(&mut app);
    assert_eq!(app.thumbs.cache.len(), 2);
}

#[test]
fn prefetch_pauses_while_images_are_off_and_skips_a_single_series() {
    let (mut app, _dir) = two_series_app("prefetch-off");
    app.toggle_images();
    prefetch(&mut app);
    assert_eq!(app.thumbs.cache.len(), 0);
    app.toggle_images();
    prefetch(&mut app);
    assert_eq!(app.thumbs.cache.len(), 2);

    let dir = temp_dir("prefetch-single");
    write_file(&dir, "a1.dcm", &CT, 1, true);
    write_file(&dir, "a2.dcm", &CT, 2, true);
    let _dir = TempDir(dir.clone());
    let mut app = load(&dir);
    prefetch(&mut app);
    assert_eq!(app.thumbs.cache.len(), 0, "no grid without several series");
}
