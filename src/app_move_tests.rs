use super::*;
use crate::dicom::trimmed_string;
use dicom_dictionary_std::tags;
use std::fs;
use std::path::{Path, PathBuf};

fn parameter(input_path: &str) -> AppParameter {
    AppParameter {
        input_path: input_path.to_string(),
        debug: false,
        image_transport: crate::kitty_image::ImageTransport::Auto,
    }
}

/// Doe (ID 1): study 1.1 with series 1.1.1 (a1, a2) and 1.1.2 (b1); Roe (ID 2): study 2.1 with series 2.1.1 (c1, c2).
fn app() -> App<'static> {
    let mut app = App::new(parameter("dir"), move_files::tests::sample());
    app.show_image = false;
    press(&mut app, KeyCode::Char('4'));
    let tree = &mut app.tree_widget;
    let mut stack = tree.nodes[tree.root_id].children.clone();
    while let Some(id) = stack.pop() {
        if tree.nodes[id].file.is_none() {
            tree.set_open(id, true);
            stack.extend_from_slice(&tree.nodes[id].children);
        }
    }
    app
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE));
}

fn status_text(app: &App) -> String {
    app.status.visible(false).map_or(String::new(), |m| m.text.clone())
}

/// Selects the only node outside the file subtrees whose text contains `part`.
fn select(app: &mut App, part: &str) {
    let tree = &app.tree_widget;
    let ids: Vec<_> = tree
        .nodes
        .iter()
        .filter(|&(id, node)| node.text.contains(part) && (node.file.is_some() || tree.file_node_of(id).is_none()))
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids.len(), 1, "nodes containing {part}");
    app.tree_widget.selected_id = ids[0];
}

fn selected_text<'b>(app: &'b App) -> &'b str {
    &app.tree_widget.nodes[app.tree_widget.selected_id].text
}

fn value(app: &App, file: &str, tag: dicom_core::Tag) -> Option<String> {
    trimmed_string(app.dicom_data.dataset(file).unwrap(), tag)
}

fn all_values(app: &App) -> Vec<(String, Vec<(dicom_core::Tag, String)>)> {
    app.dicom_data
        .dataset_keys()
        .map(|key| {
            let dataset = app.dicom_data.dataset(key).unwrap();
            let values = dataset
                .iter()
                .map(|element| (element.header().tag, element.to_str().map(|v| v.to_string()).unwrap_or_default()))
                .collect();
            (key.to_string(), values)
        })
        .collect()
}

fn node_texts(tree: &tree_widget::TreeWidget) -> Vec<String> {
    let mut texts = Vec::new();
    let mut stack = vec![tree.root_id];
    while let Some(id) = stack.pop() {
        texts.push(tree.nodes[id].text.clone());
        stack.extend(tree.nodes[id].children.iter().rev());
    }
    texts
}

fn assert_matches_fresh_build(app: &App, context: &str) {
    let fresh = app.sort_order.build_tree(&app.dicom_data);
    assert_eq!(node_texts(&app.tree_widget), node_texts(&fresh), "{context} in {:?}", app.sort_order);
}

fn mark_roe_and_select_doe(app: &mut App) {
    select(app, "Roe^Jane");
    press(app, KeyCode::Char('x'));
    select(app, "Doe^John");
}

#[test]
fn x_then_p_twice_moves_the_files_into_the_selected_study() {
    let mut app = app();
    mark_roe_and_select_doe(&mut app);
    press(&mut app, KeyCode::Char('p'));
    assert!(
        status_text(&app).starts_with("Move 2 files (Study 2023-05-05"),
        "{}",
        status_text(&app)
    );
    assert!(status_text(&app).ends_with("Press p again to confirm"), "{}", status_text(&app));
    assert_eq!(value(&app, "c1", tags::PATIENT_ID).as_deref(), Some("2"));

    press(&mut app, KeyCode::Char('p'));
    for file in ["c1", "c2"] {
        assert_eq!(value(&app, file, tags::PATIENT_ID).as_deref(), Some("1"));
        assert_eq!(value(&app, file, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.1"));
    }
    assert_eq!(app.modified_files, BTreeSet::from(["c1".to_string(), "c2".to_string()]));
    assert!(app.move_mark.is_none());
    assert!(
        status_text(&app).starts_with("Moved 2 files into Study 2024-01-02"),
        "{}",
        status_text(&app)
    );
    assert_eq!(selected_text(&app), "Series 2.1.1 (2 files)");
    let root = &app.tree_widget.nodes[app.tree_widget.root_id];
    assert_eq!(root.children.len(), 1, "one patient/study left");
    assert_matches_fresh_build(&app, "after move");
}

#[test]
fn capital_p_moves_to_the_patient_as_a_new_study() {
    let mut app = app();
    select(&mut app, "Series 1.1.2");
    press(&mut app, KeyCode::Char('x'));
    select(&mut app, "Roe^Jane");
    press(&mut app, KeyCode::Char('P'));
    assert!(status_text(&app).contains("as a new study? Press P again"), "{}", status_text(&app));
    press(&mut app, KeyCode::Char('P'));
    assert_eq!(value(&app, "b1", tags::PATIENT_ID).as_deref(), Some("2"));
    let study_uid = value(&app, "b1", tags::STUDY_INSTANCE_UID).unwrap();
    assert!(study_uid.starts_with("2.25."), "{study_uid}");
    assert_eq!(value(&app, "b1", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.1.2"));
    assert_eq!(value(&app, "b1", tags::STUDY_DATE).as_deref(), Some("20240102"));
}

#[test]
fn p_once_only_warns_and_another_key_cancels() {
    let mut app = app();
    mark_roe_and_select_doe(&mut app);
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('P'));
    assert!(status_text(&app).contains("Press P again"), "{}", status_text(&app));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('p'));
    assert!(status_text(&app).contains("Press p again"), "{}", status_text(&app));
    assert_eq!(value(&app, "c1", tags::PATIENT_ID).as_deref(), Some("2"));
    assert!(app.modified_files.is_empty());
    assert!(app.undo_stack.is_empty());
}

#[test]
fn move_is_one_undo_step_and_redo_matches_fresh_builds() {
    let mut app = app();
    let before = all_values(&app);
    mark_roe_and_select_doe(&mut app);
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('p'));
    let after = all_values(&app);
    assert_eq!(app.undo_stack.len(), 1);

    press(&mut app, KeyCode::Char('u'));
    assert_eq!(all_values(&app), before);
    assert_matches_fresh_build(&app, "after undo");
    press(&mut app, KeyCode::Char('r'));
    assert_eq!(all_values(&app), after);
    assert_matches_fresh_build(&app, "after redo");
    for key in ['2', '3', '4', '4', '1', '4'] {
        press(&mut app, KeyCode::Char(key));
        assert_matches_fresh_build(&app, &format!("after {key}"));
    }
}

#[test]
fn moving_into_the_own_study_changes_nothing() {
    let mut app = app();
    select(&mut app, "Series 1.1.2");
    press(&mut app, KeyCode::Char('x'));
    select(&mut app, "Doe^John");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(status_text(&app), "nothing to change");
    press(&mut app, KeyCode::Char('p'));
    assert!(app.undo_stack.is_empty());
}

#[test]
fn target_inside_the_marked_files_is_refused() {
    let mut app = app();
    select(&mut app, "Doe^John");
    press(&mut app, KeyCode::Char('x'));
    select(&mut app, "Series 1.1.2");
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(status_text(&app), "select a target outside the marked files");
}

#[test]
fn move_is_refused_without_mark_in_tag_order_and_for_a_single_file() {
    let mut app = app();
    press(&mut app, KeyCode::Char('p'));
    assert!(status_text(&app).starts_with("no files marked for moving"), "{}", status_text(&app));

    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(status_text(&app), "moving currently only possible in sort orders '1' and '4'");
    assert!(app.move_mark.is_none());

    let mut single = App::new(
        parameter("file.dcm"),
        DicomData::from_datasets(false, vec![("file.dcm", DicomData::test_dataset(vec![]))]),
    );
    press(&mut single, KeyCode::Char('x'));
    assert_eq!(status_text(&single), "moving needs a directory");
}

#[test]
fn x_again_on_the_same_files_and_esc_clear_the_mark() {
    let mut app = app();
    select(&mut app, "Roe^Jane");
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(app.move_mark.as_ref().unwrap().files, ["c1", "c2"]);
    press(&mut app, KeyCode::Char('x'));
    assert!(app.move_mark.is_none());
    press(&mut app, KeyCode::Char('x'));
    press(&mut app, KeyCode::Esc);
    assert!(app.move_mark.is_none());
    assert_eq!(status_text(&app), "Move mark cleared");
}

#[test]
fn file_node_in_filename_order_marks_one_file() {
    let mut app = app();
    press(&mut app, KeyCode::Char('1'));
    select(&mut app, "c2");
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(app.move_mark.as_ref().unwrap().files, ["c2"]);
    select(&mut app, "a1");
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(value(&app, "c2", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.1"));
    assert_eq!(value(&app, "c1", tags::STUDY_INSTANCE_UID).as_deref(), Some("2.1"));
    assert_ne!(value(&app, "c2", tags::SERIES_INSTANCE_UID).as_deref(), Some("2.1.1"));
    assert_eq!(selected_text(&app), "a1", "a file selection is kept");
}

fn title_text(app: &mut App) -> String {
    let area = Rect::new(0, 0, 120, 12);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    (0..area.width).map(|x| buf[(x, 0)].symbol()).collect()
}

fn footer_text(app: &mut App) -> String {
    let area = Rect::new(0, 0, 200, 1);
    let mut buf = Buffer::empty(area);
    app.render_footer(area, &mut buf);
    buf.content().iter().map(|cell| cell.symbol()).collect()
}

#[test]
fn title_and_footer_show_the_mark() {
    let mut app = app();
    assert!(!title_text(&mut app).contains('✂'));
    assert!(footer_text(&mut app).contains("x cut"));
    assert!(!footer_text(&mut app).contains("into study"));
    select(&mut app, "Roe^Jane");
    press(&mut app, KeyCode::Char('x'));
    assert!(title_text(&mut app).contains(" ✂ 2 files marked "), "{}", title_text(&mut app));
    let footer = footer_text(&mut app);
    assert!(footer.trim_start().starts_with("p into study  P new study  esc unmark"), "{footer}");
}

fn temp_copy_of_testdata(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dcmtagger-move-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for file in ["test.dcm", "test2.dcm"] {
        fs::copy(Path::new("testdata").join(file), dir.join(file)).unwrap();
    }
    dir
}

#[test]
fn moved_files_save_and_reload() {
    let dir = temp_copy_of_testdata("save");
    let mut app = App::new(parameter(dir.to_str().unwrap()), DicomData::load(&dir, None).unwrap());
    app.show_image = false;
    press(&mut app, KeyCode::Char('4'));
    let target_id = value(&app, "test.dcm", tags::PATIENT_ID).unwrap();
    let moved_id = value(&app, "test2.dcm", tags::PATIENT_ID).unwrap();
    select(&mut app, &moved_id);
    press(&mut app, KeyCode::Char('x'));
    select(&mut app, &target_id);
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('w'));
    let modified = app.modified_files.clone();
    let reloaded = DicomData::load(&dir, None);
    fs::remove_dir_all(&dir).unwrap();

    assert!(modified.is_empty(), "{modified:?}");
    let reloaded = reloaded.unwrap();
    let test2 = reloaded.dataset("test2.dcm").unwrap();
    assert_eq!(trimmed_string(test2, tags::PATIENT_ID), Some(target_id));
    let series_uid = trimmed_string(test2, tags::SERIES_INSTANCE_UID).unwrap();
    assert!(series_uid.starts_with("2.25."), "split series gets a new UID: {series_uid}");
}

fn is_open_containing(app: &App, part: &str) -> bool {
    let tree = &app.tree_widget;
    let (id, _) = tree
        .nodes
        .iter()
        .find(|(id, node)| node.text.contains(part) && tree.file_node_of(*id).is_none())
        .unwrap_or_else(|| panic!("no node containing {part}"));
    tree.is_open(&id)
}

#[test]
fn move_keeps_collapsed_nodes_and_the_screen_row_of_the_selection() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    app.tree_widget.close(app.tree_widget.selected_id);
    select(&mut app, "Roe^Jane");
    app.tree_widget.close(app.tree_widget.selected_id);
    select(&mut app, "Series 1.1.2");
    press(&mut app, KeyCode::Char('x'));
    select(&mut app, "Roe^Jane");
    app.tree_widget.visible_start_id = app.tree_widget.root_id;
    let row = app.selection_row();
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(value(&app, "b1", tags::STUDY_INSTANCE_UID).as_deref(), Some("2.1"));

    assert!(selected_text(&app).starts_with("Series 1.1.2"), "{}", selected_text(&app));
    let index = app.tree_widget.visible_index(app.tree_widget.selected_id);
    assert_eq!((row, index), (5, 3));
    assert_eq!(
        app.tree_widget.visible_start_id, app.tree_widget.root_id,
        "as close to the old row as the tree allows"
    );
    assert!(!is_open_containing(&app, "Series 1.1.1"), "collapsed series stays collapsed");
    assert!(!is_open_containing(&app, "Series 2.1.1"), "collapsed target series stays collapsed");
    assert!(is_open_containing(&app, "Series 1.1.2"), "moved series keeps its open state");
    assert!(
        is_open_containing(&app, "(2 series)"),
        "target study opens to reveal the moved series"
    );

    let row = app.selection_row();
    press(&mut app, KeyCode::Char('u'));
    assert!(selected_text(&app).starts_with("Series 1.1.2"), "{}", selected_text(&app));
    assert_eq!(app.selection_row(), row);
    assert!(!is_open_containing(&app, "Series 1.1.1"));
    assert!(!is_open_containing(&app, "Roe^Jane"));
}

#[test]
fn keep_selection_row_scrolls_the_selection_to_the_row() {
    let mut app = app();
    select(&mut app, "b1");
    app.keep_selection_row(2);
    assert_eq!(app.selection_row(), 2);
    assert!(app.tree_widget.visible_start_id != app.tree_widget.root_id);
    app.keep_selection_row(0);
    assert_eq!(app.tree_widget.visible_start_id, app.tree_widget.selected_id);
}

fn press_char(app: &mut App, c: char) {
    press(app, KeyCode::Char(c));
}

fn visual_texts(app: &App) -> Vec<String> {
    let mut texts: Vec<String> = app.visual.nodes.iter().map(|&id| app.tree_widget.nodes[id].text.clone()).collect();
    texts.sort();
    texts
}

fn open_node(app: &mut App, part: &str) {
    select(app, part);
    let id = app.tree_widget.selected_id;
    app.tree_widget.set_open(id, true);
}

#[test]
fn v_toggles_the_selected_node() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'v');
    select(&mut app, "Series 1.1.2");
    press_char(&mut app, 'v');
    assert_eq!(visual_texts(&app), ["Series 1.1.1 (2 files)", "Series 1.1.2 (1 file)"]);
    assert!(status_text(&app).contains("2 selected"), "{}", status_text(&app));
    press_char(&mut app, 'v');
    assert_eq!(visual_texts(&app), ["Series 1.1.1 (2 files)"]);
}

#[test]
fn v_is_refused_inside_a_file_and_in_tag_order() {
    let mut app = app();
    open_node(&mut app, "a1");
    press_char(&mut app, 'j');
    press_char(&mut app, 'v');
    assert!(app.visual.nodes.is_empty());
    assert!(status_text(&app).contains("not nodes inside a file"), "{}", status_text(&app));

    press_char(&mut app, '2');
    press_char(&mut app, 'v');
    assert!(app.visual.nodes.is_empty());
    assert_eq!(status_text(&app), "moving currently only possible in sort orders '1' and '4'");
}

#[test]
fn block_selection_with_j_adds_the_range() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'V');
    for _ in 0..3 {
        press_char(&mut app, 'j');
    }
    assert!(app.visual.nodes.is_empty(), "only added by the second V");
    press_char(&mut app, 'V');
    assert!(app.visual.block_anchor.is_none());
    assert_eq!(visual_texts(&app), ["Series 1.1.1 (2 files)", "Series 1.1.2 (1 file)", "a1", "a2"]);
}

#[test]
fn block_selection_backward_skips_nodes_inside_an_open_file() {
    let mut app = app();
    open_node(&mut app, "a2");
    select(&mut app, "Series 1.1.2");
    press_char(&mut app, 'V');
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'V');
    assert_eq!(visual_texts(&app), ["Series 1.1.1 (2 files)", "Series 1.1.2 (1 file)", "a1", "a2"]);
}

#[test]
fn x_marks_the_union_of_the_selection_and_p_moves_it() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'v');
    select(&mut app, "a1");
    press_char(&mut app, 'v');
    select(&mut app, "Series 1.1.2");
    press_char(&mut app, 'v');
    press_char(&mut app, 'x');
    let mark = app.move_mark.as_ref().unwrap();
    assert_eq!(mark.files, ["a1", "a2", "b1"]);
    assert_eq!(mark.label, "3 nodes");
    assert!(!app.visual.is_active());

    select(&mut app, "Roe^Jane");
    press_char(&mut app, 'p');
    press_char(&mut app, 'p');
    for file in ["a1", "a2", "b1"] {
        assert_eq!(value(&app, file, tags::PATIENT_ID).as_deref(), Some("2"));
        assert_eq!(value(&app, file, tags::STUDY_INSTANCE_UID).as_deref(), Some("2.1"));
    }
    assert_eq!(value(&app, "b1", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.1.2"));
    assert_matches_fresh_build(&app, "after moving a selection");
}

#[test]
fn x_with_an_active_block_adds_it_first() {
    let mut app = app();
    select(&mut app, "Series 1.1.2");
    press_char(&mut app, 'V');
    press_char(&mut app, 'x');
    let mark = app.move_mark.as_ref().unwrap();
    assert_eq!(mark.files, ["b1"]);
    assert_eq!(mark.label, "Series 1.1.2 (1 file)");
    assert!(!app.visual.is_active());
}

#[test]
fn esc_clears_block_then_selection_then_mark() {
    let mut app = app();
    select(&mut app, "Roe^Jane");
    press_char(&mut app, 'x');
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'v');
    press_char(&mut app, 'V');
    press(&mut app, KeyCode::Esc);
    assert!(app.visual.block_anchor.is_none());
    assert_eq!(app.visual.nodes.len(), 1);
    press(&mut app, KeyCode::Esc);
    assert!(app.visual.nodes.is_empty());
    assert!(app.move_mark.is_some());
    press(&mut app, KeyCode::Esc);
    assert!(app.move_mark.is_none());
}

#[test]
fn sort_switch_clears_the_selection() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'v');
    press_char(&mut app, 'V');
    press_char(&mut app, '1');
    assert!(!app.visual.is_active());
    press_char(&mut app, 'v');
    press_char(&mut app, '4');
    assert!(!app.visual.is_active());
}

#[test]
fn selected_rows_are_highlighted_and_the_title_shows_the_count() {
    let mut app = app();
    select(&mut app, "Series 1.1.1");
    press_char(&mut app, 'v');
    press_char(&mut app, 'j');
    press_char(&mut app, 'V');
    press_char(&mut app, 'j');
    assert!(title_text(&mut app).contains(" V · 1 selected "), "{}", title_text(&mut app));
    assert!(footer_text(&mut app).contains("V add block"), "{}", footer_text(&mut app));

    let area = Rect::new(0, 0, 120, 12);
    let mut buf = Buffer::empty(area);
    app.render(area, &mut buf);
    let row_of = |text: &str| {
        (0..area.height)
            .find(|&y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>().contains(text))
            .unwrap()
    };
    let bg = |y: u16| buf[(area.width / 3, y)].bg;
    assert_eq!(bg(row_of("Series 1.1.1")), theme::visual_selection().bg.unwrap());
    assert_eq!(bg(row_of("▸ a1")), theme::visual_selection().bg.unwrap(), "block anchor");
    assert_eq!(
        bg(row_of("▸ a2")),
        theme::visual_selection_cursor().bg.unwrap(),
        "cursor in the block"
    );
    assert_ne!(bg(row_of("Series 1.1.2")), theme::visual_selection().bg.unwrap());

    press_char(&mut app, 'V');
    assert!(title_text(&mut app).contains(" 3 selected "), "{}", title_text(&mut app));
}

#[test]
fn title_shows_no_input_path() {
    let mut app = app();
    let title = title_text(&mut app);
    assert!(!title.contains("dir"), "{title}");
    assert!(title.contains("dcmtagger"), "{title}");
}

#[test]
fn undo_of_a_move_leaves_no_file_modified_and_redo_marks_them_again() {
    let mut app = app();
    mark_roe_and_select_doe(&mut app);
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('p'));
    assert_eq!(app.modified_files.len(), 2);
    press(&mut app, KeyCode::Char('u'));
    assert!(app.modified_files.is_empty(), "{:?}", app.modified_files);
    press(&mut app, KeyCode::Char('r'));
    assert_eq!(app.modified_files.len(), 2);
}
