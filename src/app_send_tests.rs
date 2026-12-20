use super::*;
use crate::dimse::test_scp::{self, ScpConfig};
use crate::send_popup::ScopeKind;
use crate::send_popup::tests::fake_job;
use crate::{dimse, receivers};
use std::fs;
use std::path::{Path, PathBuf};

fn app() -> App<'static> {
    let param = AppParameter {
        input_path: "testdata".to_string(),
        debug: false,
        image_transport: crate::kitty_image::ImageTransport::Auto,
    };
    App::new(param, DicomData::load(Path::new("testdata"), None).unwrap())
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

fn scope_counts(app: &App) -> Vec<(ScopeKind, usize, usize)> {
    app.send_scopes()
        .into_iter()
        .map(|scope| (scope.kind, scope.keys.len(), scope.unsaved))
        .collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dcmtagger-send-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn top_row(app: &mut App) -> String {
    app.show_image = false;
    let area = Rect::new(0, 0, 100, 12);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    (0..area.width).map(|x| buf[(x, 0)].symbol()).collect()
}

fn select_node_with_files(app: &mut App, count: usize) {
    let tree = &app.tree_widget;
    let id = tree
        .nodes
        .keys()
        .find(|&id| id != tree.root_id && tree.files_below(id).len() == count)
        .expect("node with the wanted number of files");
    app.tree_widget.selected_id = id;
}

#[test]
fn s_opens_the_send_popup_and_hides_the_image() {
    let mut app = app();
    press(&mut app, KeyCode::Char('s'));
    assert!(matches!(app.mode, Mode::Send(_)));
    assert!(app.image_covered_by_overlay());
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Browse));
}

#[test]
fn scopes_follow_the_selection_in_all_orders() {
    let mut app = app();
    assert_eq!(scope_counts(&app), [(ScopeKind::SelectedFile, 1, 0), (ScopeKind::All, 2, 0)]);
    app.tree_widget.selected_id = app.tree_widget.root_id;
    assert_eq!(scope_counts(&app), [(ScopeKind::SelectedNode, 2, 0), (ScopeKind::All, 2, 0)]);

    app.modified_files.insert("test2.dcm".to_string());
    press(&mut app, KeyCode::Char('2'));
    select_node_with_files(&mut app, 1);
    let counts = scope_counts(&app);
    assert_eq!(counts[0].0, ScopeKind::SelectedFile);
    assert_eq!(counts[1..], [(ScopeKind::Modified, 1, 1), (ScopeKind::All, 2, 1)]);

    press(&mut app, KeyCode::Char('4'));
    app.tree_widget.selected_id = app.tree_widget.root_id;
    assert_eq!(
        scope_counts(&app),
        [(ScopeKind::SelectedNode, 2, 1), (ScopeKind::Modified, 1, 1), (ScopeKind::All, 2, 1)]
    );
}

#[test]
fn tag_header_of_a_series_with_several_files_offers_the_node_scope() {
    let mut app = app();
    let patient_id = dicom::trimmed_string(app.dicom_data.dataset("test.dcm").unwrap(), tags::PATIENT_ID).unwrap();
    let source = TagSource {
        tag: tags::PATIENT_ID,
        filename: "test2.dcm".into(),
    };
    let old_element = app
        .dicom_data
        .dicom_obj_for_source(&source)
        .unwrap()
        .element(tags::PATIENT_ID)
        .unwrap()
        .clone();
    let new_element = dicom_core::DataElement::new(tags::PATIENT_ID, dicom_core::VR::LO, dicom_core::PrimitiveValue::from(patient_id));
    app.execute_cmd(Box::new(BatchEditCmd::single("test2.dcm".to_string(), old_element, new_element)));
    press(&mut app, KeyCode::Char('2'));
    select_node_with_files(&mut app, 2);
    let kinds: Vec<ScopeKind> = scope_counts(&app).into_iter().map(|(kind, _, _)| kind).collect();
    assert_eq!(
        kinds,
        [
            ScopeKind::SelectedFile,
            ScopeKind::SelectedNode,
            ScopeKind::Modified,
            ScopeKind::All
        ]
    );
}

#[test]
fn title_shows_the_progress_chip_while_sending() {
    let mut app = app();
    let (job, tx, _) = fake_job("Orthanc", 2);
    app.send.job = Some(job);
    assert!(top_row(&mut app).contains("⇡ 0/2 → Orthanc"));
    tx.send(dimse::SendEvent::FileResult {
        key: "test.dcm".to_string(),
        outcome: dimse::FileOutcome::Ok,
    })
    .unwrap();
    app.receive_send_events();
    assert!(top_row(&mut app).contains("⇡ 1/2 → Orthanc"));
    tx.send(dimse::SendEvent::Finished {
        cancelled: false,
        error: None,
    })
    .unwrap();
    app.receive_send_events();
    assert!(!top_row(&mut app).contains("⇡"));
    assert_eq!(app.status.visible(false).unwrap().text, "Sent 1 of 2 file(s) to Orthanc");
}

#[test]
fn quit_and_save_are_guarded_while_sending() {
    let mut app = app();
    let (job, _tx, cancel) = fake_job("Orthanc", 2);
    app.send.job = Some(job);
    app.modified_files.insert("test.dcm".to_string());

    press(&mut app, KeyCode::Char('w'));
    assert_eq!(
        app.status.visible(false).unwrap().text,
        "Wait for the send to finish (s shows progress)"
    );
    assert!(app.modified_files.contains("test.dcm"));

    press(&mut app, KeyCode::Char('Q'));
    assert!(!app.exit);
    assert_eq!(
        app.status.visible(false).unwrap().text,
        "Sending in progress, press Q again to cancel and quit"
    );
    press(&mut app, KeyCode::Char('Q'));
    assert!(app.exit);
    assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn s_while_sending_reopens_the_progress_view_and_x_cancels() {
    let mut app = app();
    let (job, _tx, cancel) = fake_job("Orthanc", 2);
    app.send.job = Some(job);
    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Char('x'));
    assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Browse));
}

#[test]
fn enter_sends_to_the_configured_receiver_and_remembers_it() {
    let scp = test_scp::spawn(ScpConfig::default());
    let dir = temp_dir("e2e");
    let config = dir.join("config.toml");
    fs::write(
        &config,
        format!(
            "[[receiver]]\nname = \"Other\"\nae_title = \"OTHER\"\nhost = \"127.0.0.1\"\nport = 9\n\n\
             [[receiver]]\nname = \"Test\"\nae_title = \"TEST-SCP\"\nhost = \"127.0.0.1\"\nport = {}\ntimeout_secs = 5\n",
            scp.port
        ),
    )
    .unwrap();
    let paths = ConfigPaths::for_config(config);
    receivers::save_state(
        &paths.state,
        &receivers::State {
            last_receiver: Some("Test".to_string()),
        },
    )
    .unwrap();
    let mut app = app().with_config_paths(Some(paths.clone()));
    app.tree_widget.selected_id = app.tree_widget.root_id;

    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Enter);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.send.is_sending() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        app.receive_send_events();
    }
    assert_eq!(app.status.visible(false).unwrap().text, "Sent 2 file(s) to Test");
    assert_eq!(scp.stored().len(), 2);
    assert_eq!(receivers::load_state(&paths.state).last_receiver.as_deref(), Some("Test"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn receivers_are_added_from_the_send_popup_with_paste() {
    let dir = temp_dir("add-receiver");
    let paths = receivers::ConfigPaths::for_config(dir.join("config.toml"));
    let mut app = app().with_config_paths(Some(paths.clone()));
    press(&mut app, KeyCode::Char('s'));
    press(&mut app, KeyCode::Char('a'));
    for field in ["Orthanc", "ORTHANC", "127.0.0.1", "4242"] {
        app.handle_paste(field);
        press(&mut app, KeyCode::Tab);
    }
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Send(_)));
    assert_eq!(
        app.status.visible(false).unwrap().text,
        format!("Added receiver 'Orthanc' in {}", paths.config.display())
    );
    assert_eq!(receivers::load(&paths.config).receivers[0].port, 4242);
    fs::remove_dir_all(&dir).unwrap();
}
