use super::*;
use crate::app_cmd::ElementChange;
use crate::kitty_image::ImageTransport;
use dicom_core::header::Header;
use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_dictionary_std::tags;
use std::fs;
use std::path::{Path, PathBuf};

fn app_for(data: DicomData) -> App<'static> {
    let param = AppParameter {
        input_path: "dir".to_string(),
        debug: false,
        image_transport: ImageTransport::Auto,
    };
    let mut app = App::new(param, data);
    app.show_image = false;
    app.prebuild.enabled = false;
    app
}

/// Doe: study 1.1 with series 1.1.1 (a1, a2) and 1.1.2 (b1); Roe: study 2.1 with series 2.1.1 (c1, c2).
fn sample_app() -> App<'static> {
    app_for(move_files::tests::sample())
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

fn element(tag: dicom_core::Tag, vr: VR, value: &str) -> dicom::TagElement {
    DataElement::new(tag, vr, PrimitiveValue::from(value))
}

fn change(file: &str, tag: dicom_core::Tag, old: Option<dicom::TagElement>, new: Option<dicom::TagElement>) -> ElementChange {
    ElementChange {
        filename: file.to_string(),
        tag,
        old,
        new,
    }
}

fn edit(app: &mut App, file: &str, new: dicom::TagElement) {
    let old = app.dicom_data.dataset(file).unwrap().element(new.tag()).unwrap().clone();
    app.execute_cmd(Box::new(BatchEditCmd::single(file.to_string(), old, new)));
}

fn render_text(app: &mut App, height: u16) -> String {
    let area = Rect::new(0, 0, 140, height);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn status_text(app: &App) -> String {
    app.status.visible(true).map_or(String::new(), |m| m.text.clone())
}

fn selected_source(app: &App) -> Option<(dicom_core::Tag, String)> {
    let node = &app.tree_widget.nodes[app.tree_widget.selected_id];
    node.source.as_ref().map(|source| (source.tag, source.filename.to_string()))
}

fn assert_ancestors_open(app: &App) {
    let tree = &app.tree_widget;
    for id in tree.ancestors_and_self(tree.selected_id).into_iter().skip(1) {
        assert!(tree.is_open(&id), "closed ancestor {:?}", tree.nodes[id].text);
    }
}

fn temp_copy_of_testdata(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dcmtagger-modifications-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for file in ["test.dcm", "test2.dcm"] {
        fs::copy(Path::new("testdata").join(file), dir.join(file)).unwrap();
    }
    dir
}

#[test]
fn shift_d_without_changes_only_informs() {
    let mut app = sample_app();
    press(&mut app, KeyCode::Char('D'));
    assert!(matches!(app.mode, Mode::Browse));
    assert_eq!(status_text(&app), "No unsaved changes");
}

#[test]
fn shift_d_lists_an_edit_over_the_image_and_esc_closes() {
    let mut app = sample_app();
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));

    press(&mut app, KeyCode::Char('D'));

    assert!(matches!(app.mode, Mode::Modifications(_)));
    assert!(app.image_covered_by_overlay());
    let screen = render_text(&mut app, 40);
    assert!(screen.contains("Modifications 1 file · 1 changed"), "{screen}");
    assert!(screen.contains("~ (0008,0050) AccessionNumber"), "{screen}");
    assert!(screen.contains("\"A1\" → \"X9\""), "{screen}");
    assert!(screen.contains("t group by file/tag"), "{screen}");
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Browse));
}

#[test]
fn undo_back_to_the_saved_state_leaves_nothing_to_show() {
    let mut app = sample_app();
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));
    app.undo_cmd();
    press(&mut app, KeyCode::Char('D'));
    assert!(matches!(app.mode, Mode::Browse));
    assert_eq!(status_text(&app), "No unsaved changes");
}

#[test]
fn enter_jumps_to_the_element_in_sort_orders_1_2_and_4() {
    for order in ['1', '2', '4'] {
        let mut app = sample_app();
        press(&mut app, KeyCode::Char(order));
        edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));
        app.tree_widget.selected_id = app.tree_widget.root_id;

        press(&mut app, KeyCode::Char('D'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::Browse));
        assert_eq!(
            selected_source(&app),
            Some((tags::ACCESSION_NUMBER, "a2".to_string())),
            "order {order}"
        );
        assert_ancestors_open(&app);
    }
}

#[test]
fn jump_opens_closed_directory_ancestors() {
    let data = move_files::tests::sample();
    let datasets = ["a1", "c1"]
        .into_iter()
        .map(|key| (key, data.dataset(key).unwrap().clone()))
        .collect::<Vec<_>>();
    let nested = DicomData::from_datasets(true, vec![("x/y/a1", datasets[0].1.clone()), ("z/c1", datasets[1].1.clone())]);
    let mut app = app_for(nested);
    edit(&mut app, "x/y/a1", element(tags::PATIENT_NAME, VR::PN, "New^Name"));
    let file_id = app.tree_widget.file_node("x/y/a1").unwrap();
    let dir_id = app.tree_widget.nodes[file_id].parent_id.unwrap();
    app.tree_widget.close(dir_id);

    press(&mut app, KeyCode::Char('D'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);

    assert_eq!(selected_source(&app), Some((tags::PATIENT_NAME, "x/y/a1".to_string())));
    assert_ancestors_open(&app);
}

#[test]
fn nested_change_is_found_through_its_item_node() {
    let item = |uid: &str| {
        InMemDicomObject::from_element_iter([
            element(tags::REFERENCED_SOP_CLASS_UID, VR::UI, "1.2.840.10008.5.1.4.1.1.7"),
            element(tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, uid),
        ])
    };
    let sequence = |items: Vec<InMemDicomObject>| DataElement::new(tags::REFERENCED_IMAGE_SEQUENCE, VR::SQ, DataSetSequence::from(items));
    let data = DicomData::from_datasets(
        false,
        vec![("file.dcm", DicomData::test_dataset(vec![sequence(vec![item("1.1"), item("1.2")])]))],
    );
    let mut app = app_for(data);
    edit(&mut app, "file.dcm", sequence(vec![item("1.1"), item("9.9")]));

    press(&mut app, KeyCode::Char('D'));
    let screen = render_text(&mut app, 40);
    assert!(screen.contains("(0008,1140)[2] › (0008,1155) ReferencedSOPInstanceUID"), "{screen}");
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);

    let path = app.element_path(app.tree_widget.selected_id).unwrap();
    assert_eq!(path.tag, tags::REFERENCED_SOP_INSTANCE_UID);
    assert_eq!(
        path.parents,
        [SeqStep {
            tag: tags::REFERENCED_IMAGE_SEQUENCE,
            item: 1
        }]
    );
    assert_ancestors_open(&app);
}

#[test]
fn removed_element_selects_its_file_node() {
    let mut app = sample_app();
    let sex = app.dicom_data.dataset("c2").unwrap().element(tags::PATIENT_SEX).unwrap().clone();
    app.execute_cmd(Box::new(BatchEditCmd::new(
        "insert and remove".to_string(),
        vec![
            change("a1", tags::PATIENT_SEX, None, Some(element(tags::PATIENT_SEX, VR::CS, "M"))),
            change("c2", tags::PATIENT_SEX, Some(sex), None),
        ],
    )));

    press(&mut app, KeyCode::Char('D'));
    let screen = render_text(&mut app, 40);
    assert!(screen.contains("+ (0010,0040) PatientSex"), "{screen}");
    assert!(screen.contains("- (0010,0040) PatientSex"), "{screen}");
    for _ in 0..3 {
        press(&mut app, KeyCode::Char('j'));
    }
    press(&mut app, KeyCode::Enter);

    assert_eq!(Some(app.tree_widget.selected_id), app.tree_widget.file_node("c2"));
    assert!(status_text(&app).contains("was removed from c2"), "{}", status_text(&app));
}

#[test]
fn change_hidden_in_sort_order_3_selects_a_node_of_the_file_and_warns() {
    let mut app = sample_app();
    let changes = ["a1", "a2"]
        .into_iter()
        .map(|file| {
            let old = app
                .dicom_data
                .dataset(file)
                .unwrap()
                .element(tags::ACCESSION_NUMBER)
                .unwrap()
                .clone();
            change(
                file,
                tags::ACCESSION_NUMBER,
                Some(old),
                Some(element(tags::ACCESSION_NUMBER, VR::SH, "X9")),
            )
        })
        .collect();
    app.execute_cmd(Box::new(BatchEditCmd::new("both".to_string(), changes)));
    press(&mut app, KeyCode::Char('3'));

    press(&mut app, KeyCode::Char('D'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);

    assert_eq!(selected_source(&app).map(|(_, file)| file).as_deref(), Some("a1"));
    assert!(
        status_text(&app).contains("not shown in this sort order, press 1 or 4"),
        "{}",
        status_text(&app)
    );
}

#[test]
fn reopening_keeps_the_view_until_the_data_changes() {
    let mut app = sample_app();
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));
    press(&mut app, KeyCode::Char('D'));
    press(&mut app, KeyCode::Char('t'));
    press(&mut app, KeyCode::Esc);

    press(&mut app, KeyCode::Char('D'));
    assert!(render_text(&mut app, 40).contains("· by tag"));
    press(&mut app, KeyCode::Esc);

    edit(&mut app, "a1", element(tags::ACCESSION_NUMBER, VR::SH, "X8"));
    press(&mut app, KeyCode::Char('D'));
    let screen = render_text(&mut app, 40);
    assert!(screen.contains("· by file"), "{screen}");
    assert!(screen.contains("2 files"), "{screen}");
}

#[test]
fn anonymized_files_show_meta_and_tail_rows_and_saving_clears_them() {
    let dir = temp_copy_of_testdata("anon");
    let mut app = app_for(DicomData::load(&dir, None).unwrap());
    app.tree_widget.selected_id = app.tree_widget.root_id;
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.modified_files.len(), 2);

    press(&mut app, KeyCode::Char('D'));
    let screen = render_text(&mut app, 400);
    assert!(screen.contains("meta (0002,0003) MediaStorageSOPInstanceUID"), "{screen}");
    assert!(screen.contains("elements after PixelData"), "{screen}");
    assert!(screen.contains("anonymized on save (not shown)"), "{screen}");
    assert!(screen.contains("~ (0010,0010) PatientName"), "{screen}");
    press(&mut app, KeyCode::Esc);

    press(&mut app, KeyCode::Char('w'));
    assert!(app.modified_files.is_empty(), "{}", status_text(&app));
    press(&mut app, KeyCode::Char('D'));
    assert!(matches!(app.mode, Mode::Browse));
    assert!(app.modifications_view.is_none());
    fs::remove_dir_all(&dir).unwrap();
}

/// Prints the time to anonymize, diff and group all files of a (large) directory, e.g.
/// `DCMTAGGER_BENCH_DIR=/path/to/data cargo test --release modifications_timing -- --ignored --nocapture`.
#[test]
#[ignore = "needs a directory in DCMTAGGER_BENCH_DIR"]
fn modifications_timing() {
    let Some(path) = std::env::var_os("DCMTAGGER_BENCH_DIR").filter(|p| Path::new(p).exists()) else {
        println!("DCMTAGGER_BENCH_DIR not set or missing, skipping");
        return;
    };
    let mut app = app_for(DicomData::load(Path::new(&path), None).unwrap());
    app.tree_widget.selected_id = app.tree_widget.root_id;
    press(&mut app, KeyCode::Char('A'));
    let start = std::time::Instant::now();
    press(&mut app, KeyCode::Enter);
    println!("anonymize {} files: {:?}", app.modified_files.len(), start.elapsed());

    let start = std::time::Instant::now();
    press(&mut app, KeyCode::Char('D'));
    let screen = render_text(&mut app, 50);
    println!("open + first render: {:?}", start.elapsed());
    let start = std::time::Instant::now();
    let mut loops = 0;
    while matches!(&app.mode, Mode::Modifications(view) if view.has_pending()) {
        app.advance_modifications();
        loops += 1;
    }
    println!("diff all in {loops} UI loops: {:?}", start.elapsed());
    let start = std::time::Instant::now();
    press(&mut app, KeyCode::Char('t'));
    println!("group by tag: {:?}", start.elapsed());
    let start = std::time::Instant::now();
    render_text(&mut app, 50);
    println!("render by tag: {:?}", start.elapsed());
    let start = std::time::Instant::now();
    press(&mut app, KeyCode::Char('/'));
    press(&mut app, KeyCode::Char('x'));
    println!("filter keystroke: {:?}", start.elapsed());
    assert!(screen.contains("Modifications"));
}
