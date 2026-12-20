use super::*;
use dicom_core::Tag;
use dicom_core::header::Header;
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use std::fs;
use std::path::{Path, PathBuf};

const TEST_FILES: [&str; 2] = ["test.dcm", "test2.dcm"];

fn temp_copy_of_testdata(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let call = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("dcmtagger-anon-{name}-{}-{call}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for file in TEST_FILES {
        fs::copy(Path::new("testdata").join(file), dir.join(file)).unwrap();
    }
    dir
}

fn app(dir: &Path) -> App<'static> {
    let param = AppParameter {
        input_path: dir.display().to_string(),
        debug: false,
        image_transport: crate::kitty_image::ImageTransport::Auto,
    };
    App::new(param, DicomData::load(dir, None).unwrap())
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

fn value(app: &App, file: &str, tag: Tag) -> Option<String> {
    let elem = app.dicom_data.dataset(file)?.element(tag).ok()?;
    Some(elem.to_str().ok()?.trim_end_matches(['\0', ' ']).to_string())
}

/// Element-wise comparison via `Debug`, since float values may be NaN.
fn assert_same(actual: &InMemDicomObject, expected: &InMemDicomObject, context: &str) {
    let entries = |obj: &InMemDicomObject| obj.iter().map(|elem| format!("{elem:?}")).collect::<Vec<_>>();
    let (actual, expected) = (entries(actual), entries(expected));
    let differing: Vec<_> = actual.iter().zip(&expected).filter(|(a, e)| a != e).collect();
    assert!(actual.len() == expected.len() && differing.is_empty(), "{context}: {differing:#?}");
}

fn select_root(app: &mut App) {
    app.tree_widget.selected_id = app.tree_widget.root_id;
}

fn render_text(app: &mut App) -> String {
    app.show_image = false;
    let area = Rect::new(0, 0, 120, 40);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    (0..area.height)
        .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn shift_a_opens_the_popup_over_the_image_and_esc_closes_it() {
    let dir = temp_copy_of_testdata("open");
    let mut app = app(&dir);
    press(&mut app, KeyCode::Char('A'));
    assert!(matches!(app.mode, Mode::Anonymize(_)));
    assert!(app.image_covered_by_overlay());
    let screen = render_text(&mut app);
    assert!(screen.contains("Anonymize"), "{screen}");
    assert!(screen.contains("file test.dcm – 1 file"), "{screen}");
    assert!(screen.contains("Retain Safe Private"), "{screen}");
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Browse));
    assert!(app.modified_files.is_empty());
}

#[test]
fn enter_on_the_root_anonymizes_all_files_and_undo_redo_restore_exactly() {
    let dir = temp_copy_of_testdata("root");
    let mut app = app(&dir);
    app.prebuild.enabled = false;
    app.tree_cache.insert(SortOrder::Tag, SortOrder::Tag.build_tree(&app.dicom_data));
    select_root(&mut app);
    let originals: Vec<_> = TEST_FILES
        .iter()
        .map(|file| app.dicom_data.dataset(file).unwrap().clone())
        .collect();
    let generation = app.prebuild.generation();

    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);

    assert!(matches!(app.mode, Mode::Browse));
    assert_eq!(app.modified_files.len(), 2);
    assert!(app.prebuild.generation() > generation);
    assert!(app.tree_cache.is_empty());
    let status = app.status.visible(true).unwrap().text.clone();
    assert!(status.starts_with("Anonymized 2 files"), "{status}");
    let mut anonymized = Vec::new();
    for (file, original) in TEST_FILES.iter().zip(&originals) {
        assert_eq!(value(&app, file, tags::PATIENT_NAME).as_deref(), Some(""));
        assert_eq!(value(&app, file, tags::PATIENT_IDENTITY_REMOVED).as_deref(), Some("YES"));
        let uid = value(&app, file, tags::SOP_INSTANCE_UID).unwrap();
        assert!(uid.starts_with("2.25."), "{uid}");
        let dataset = app.dicom_data.dataset(file).unwrap();
        assert_eq!(dataset.meta().media_storage_sop_instance_uid, uid);
        assert_ne!(dataset.meta(), original.meta());
        assert!(app.dicom_data.tail_filter(file).is_some());
        anonymized.push(dataset.clone());
    }

    press(&mut app, KeyCode::Char('u'));
    for (file, original) in TEST_FILES.iter().zip(&originals) {
        let dataset = app.dicom_data.dataset(file).unwrap();
        assert_same(dataset, original, file);
        assert_eq!(dataset.meta(), original.meta(), "{file}");
        assert!(app.dicom_data.tail_filter(file).is_none());
    }

    press(&mut app, KeyCode::Char('r'));
    for (file, expected) in TEST_FILES.iter().zip(&anonymized) {
        let dataset = app.dicom_data.dataset(file).unwrap();
        assert_same(dataset, expected, file);
        assert_eq!(dataset.meta(), expected.meta(), "{file}");
    }
}

#[test]
fn a_file_node_target_changes_only_that_file_and_a_later_run_reuses_the_uid_mapping() {
    let dir = temp_copy_of_testdata("file");
    let mut app = app(&dir);
    let study = |app: &App, file| value(app, file, tags::STUDY_INSTANCE_UID).unwrap();
    let (study1, study2) = (study(&app, "test.dcm"), study(&app, "test2.dcm"));
    let untouched = app.dicom_data.dataset("test2.dcm").unwrap().clone();

    app.tree_widget.selected_id = app.tree_widget.file_node("test.dcm").unwrap();
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.modified_files, BTreeSet::from(["test.dcm".to_string()]));
    assert_same(app.dicom_data.dataset("test2.dcm").unwrap(), &untouched, "test2.dcm");
    let new_study1 = study(&app, "test.dcm");
    assert_ne!(new_study1, study1);

    app.tree_widget.selected_id = app.tree_widget.file_node("test2.dcm").unwrap();
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);
    let new_study2 = study(&app, "test2.dcm");
    assert_eq!(new_study1 == new_study2, study1 == study2);
    assert_eq!(app.deid_uids.remap(&study2), new_study2);
}

#[test]
fn a_toggles_the_target_to_all_files() {
    let dir = temp_copy_of_testdata("toggle");
    let mut app = app(&dir);
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Char('a'));
    let screen = render_text(&mut app);
    assert!(screen.contains("all loaded files – 2 files"), "{screen}");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.modified_files.len(), 2);
}

#[test]
fn saved_files_have_new_uids_no_patient_name_and_identical_pixel_data() {
    let dir = temp_copy_of_testdata("save");
    let mut app = app(&dir);
    let original = crate::file_open::open_file(dir.join("test.dcm")).unwrap();
    select_root(&mut app);
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);
    let new_uid = value(&app, "test.dcm", tags::SOP_INSTANCE_UID).unwrap();
    press(&mut app, KeyCode::Char('w'));
    assert!(app.modified_files.is_empty(), "{:?}", app.status.visible(true));

    let saved = crate::file_open::open_file(dir.join("test.dcm")).unwrap();
    let saved_uid = saved
        .element(tags::SOP_INSTANCE_UID)
        .unwrap()
        .to_str()
        .unwrap()
        .trim_end_matches('\0')
        .to_string();
    assert_eq!(saved_uid, new_uid);
    assert_eq!(saved.meta().media_storage_sop_instance_uid.trim_end_matches('\0'), new_uid);
    assert!(saved.element(tags::PATIENT_NAME).unwrap().to_str().unwrap().trim().is_empty());
    assert_eq!(
        saved.element(tags::PIXEL_DATA).unwrap().value(),
        original.element(tags::PIXEL_DATA).unwrap().value()
    );
    assert!(saved.iter().all(|elem| elem.tag().group() % 2 == 0));
}

#[test]
fn clean_descriptors_shows_the_review_list_after_applying() {
    let dir = temp_copy_of_testdata("review");
    let mut app = app(&dir);
    let source = TagSource {
        tag: tags::STUDY_DESCRIPTION,
        filename: "test.dcm".into(),
    };
    app.dicom_data
        .dicom_obj_for_source_mut(&source)
        .unwrap()
        .put(dicom_core::DataElement::new(
            tags::STUDY_DESCRIPTION,
            dicom_core::VR::LO,
            "CT Thorax",
        ));
    select_root(&mut app);
    press(&mut app, KeyCode::Char('A'));
    for _ in 0..8 {
        press(&mut app, KeyCode::Down);
    }
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Enter);

    assert!(matches!(app.mode, Mode::Anonymize(_)));
    assert_eq!(value(&app, "test.dcm", tags::STUDY_DESCRIPTION).as_deref(), Some("CT Thorax"));
    let screen = render_text(&mut app);
    assert!(screen.contains("Kept for manual review"), "{screen}");
    assert!(screen.contains("StudyDescription"), "{screen}");
    assert!(screen.contains("1 file"), "{screen}");
    press(&mut app, KeyCode::Char('x'));
    assert!(matches!(app.mode, Mode::Browse));
    assert_eq!(app.modified_files.len(), 2);
}

#[test]
fn undo_of_an_anonymization_leaves_no_file_modified() {
    let dir = temp_copy_of_testdata("undo-modified");
    let mut app = app(&dir);
    select_root(&mut app);
    press(&mut app, KeyCode::Char('A'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.modified_files.len(), 2);
    press(&mut app, KeyCode::Char('u'));
    assert!(app.modified_files.is_empty(), "{:?}", app.modified_files);
}
