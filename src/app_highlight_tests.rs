use super::*;
use crate::app_cmd::ElementChange;
use crate::kitty_image::ImageTransport;
use dicom_core::header::Header;
use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, PrimitiveValue, VR};
use std::fs;
use std::path::Path;

fn app_for(data: DicomData) -> App<'static> {
    let param = AppParameter {
        input_path: "dir".to_string(),
        debug: false,
        image_transport: ImageTransport::Auto,
    };
    let mut app = App::new(param, data);
    app.show_image = false;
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

fn edit(app: &mut App, file: &str, new: dicom::TagElement) {
    let old = app.dicom_data.dataset(file).unwrap().element(new.tag()).unwrap().clone();
    app.execute_cmd(Box::new(BatchEditCmd::single(file.to_string(), old, new)));
}

/// Opens all nodes, renders the whole app and returns the texts of the tree rows drawn in the modified color.
fn highlighted_rows(app: &mut App) -> Vec<String> {
    let tree = &mut app.tree_widget;
    tree.expand_recursive(tree.root_id);
    tree.selected_id = tree.root_id;
    tree.visible_start_id = tree.root_id;
    let height = tree.visible_count() as u16 + 3;
    let area = Rect::new(0, 0, 160, height);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    (1..height - 2)
        .filter(|&y| (0..area.width).any(|x| buf[(x, y)].fg == theme::YELLOW))
        .map(|y| {
            let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
            row.trim_matches(|c: char| c == '│' || c.is_whitespace()).to_string()
        })
        .collect()
}

fn assert_rows(rows: &[String], expected: &[&str]) {
    assert_eq!(rows.len(), expected.len(), "{rows:#?}");
    for (row, part) in rows.iter().zip(expected) {
        assert!(row.contains(part), "{part:?} not in {row:?}, rows: {rows:#?}");
    }
}

#[test]
fn edited_element_and_its_ancestors_are_highlighted_in_filename_order() {
    let mut app = sample_app();
    assert!(highlighted_rows(&mut app).is_empty());

    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));

    assert_rows(&highlighted_rows(&mut app), &["dir", "a2", "0008", "AccessionNumber"]);
}

#[test]
fn edited_element_and_its_ancestors_are_highlighted_in_study_order() {
    let mut app = sample_app();
    press(&mut app, KeyCode::Char('4'));
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));

    let rows = highlighted_rows(&mut app);

    assert_rows(&rows, &["dir", "Doe^John", "1.1.1", "a2", "0008", "AccessionNumber"]);
}

#[test]
fn edited_element_its_tag_header_and_series_are_highlighted_in_tag_order() {
    let mut app = sample_app();
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));
    press(&mut app, KeyCode::Char('2'));

    let rows = highlighted_rows(&mut app);

    assert_rows(&rows, &["dir", "Doe^John", "1.1.1", "0008", "AccessionNumber", "X9"]);
    assert!(rows[5].ends_with("a2"), "{rows:#?}");
}

#[test]
fn undo_back_to_the_saved_state_clears_the_highlight() {
    let mut app = sample_app();
    edit(&mut app, "a2", element(tags::ACCESSION_NUMBER, VR::SH, "X9"));
    edit(&mut app, "c1", element(tags::PATIENT_SEX, VR::CS, "M"));
    assert_eq!(highlighted_rows(&mut app).len(), 7);

    app.undo_cmd();
    assert_rows(&highlighted_rows(&mut app), &["dir", "a2", "0008", "AccessionNumber"]);
    app.undo_cmd();
    assert!(highlighted_rows(&mut app).is_empty());
    app.redo_cmd();
    assert_eq!(highlighted_rows(&mut app).len(), 4);
}

#[test]
fn inserted_element_is_highlighted_and_removed_element_marks_its_file() {
    let mut app = sample_app();
    let change = |file: &str, tag, old, new| ElementChange {
        filename: file.to_string(),
        tag,
        old,
        new,
    };
    let sex = app.dicom_data.dataset("c2").unwrap().element(tags::PATIENT_SEX).unwrap().clone();
    app.execute_cmd(Box::new(BatchEditCmd::new(
        "insert and remove".to_string(),
        vec![
            change("a1", tags::PATIENT_SEX, None, Some(element(tags::PATIENT_SEX, VR::CS, "M"))),
            change("c2", tags::PATIENT_SEX, Some(sex), None),
        ],
    )));

    let rows = highlighted_rows(&mut app);

    assert_rows(&rows, &["dir", "a1", "0010", "PatientSex", "c2"]);
    assert_eq!(app.modified_tags["c2"], HashSet::from([tags::PATIENT_SEX]));
}

#[test]
fn only_the_changed_element_inside_a_sequence_is_highlighted() {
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

    edit(&mut app, "file.dcm", sequence(vec![item("1.1"), item("9.9"), item("1.3")]));

    let rows = highlighted_rows(&mut app);
    assert_rows(
        &rows,
        &[
            "file.dcm",
            "0008",
            "ReferencedImageSequence",
            "Item 2",
            "9.9",
            "Item 3",
            "1.2.840",
            "1.3",
        ],
    );
}

#[test]
fn saving_clears_the_highlight() {
    let dir = std::env::temp_dir().join(format!("dcmtagger-highlight-save-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for file in ["test.dcm", "test2.dcm"] {
        fs::copy(Path::new("testdata").join(file), dir.join(file)).unwrap();
    }
    let mut app = app_for(DicomData::load(&dir, None).unwrap());
    edit(&mut app, "test.dcm", element(tags::PATIENT_NAME, VR::PN, "Changed^Name"));
    assert_eq!(highlighted_rows(&mut app).len(), 4);

    app.save_modified_files();

    assert!(app.modified_files.is_empty(), "{:?}", app.status.visible(true));
    assert!(highlighted_rows(&mut app).is_empty());
    fs::remove_dir_all(&dir).unwrap();
}
