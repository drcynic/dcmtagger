use super::*;
use crate::dicom::TagElement;
use dicom_core::VR;
use dicom_dictionary_std::tags;

fn element(tag: dicom_core::Tag, vr: VR, value: &str) -> TagElement {
    dicom_core::DataElement::new(
        tag,
        vr,
        dicom_core::PrimitiveValue::Strs(value.split('\\').map(String::from).collect()),
    )
}

/// A file of patient P1, study 1.1 and the series `series` with `extra` elements.
fn file(series: &str, extra: Vec<TagElement>) -> FileDicomObject<InMemDicomObject> {
    let mut elements = vec![
        element(tags::PATIENT_ID, VR::LO, "P1"),
        element(tags::STUDY_INSTANCE_UID, VR::UI, "1.1"),
        element(tags::SERIES_INSTANCE_UID, VR::UI, series),
        dicom_core::DataElement::new(tags::ROWS, VR::US, dicom_core::PrimitiveValue::from(1u16)),
        dicom_core::DataElement::new(tags::COLUMNS, VR::US, dicom_core::PrimitiveValue::from(1u16)),
        dicom_core::DataElement::new(tags::BITS_ALLOCATED, VR::US, dicom_core::PrimitiveValue::from(8u16)),
    ];
    elements.extend(extra);
    DicomData::test_dataset(elements)
}

fn instance(number: &str) -> Vec<TagElement> {
    vec![element(tags::INSTANCE_NUMBER, VR::IS, number)]
}

fn at_z(z: &str) -> Vec<TagElement> {
    vec![
        element(tags::IMAGE_POSITION_PATIENT, VR::DS, &format!("0\\0\\{z}")),
        element(tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
    ]
}

fn app(files: Vec<(&str, FileDicomObject<InMemDicomObject>)>) -> App<'static> {
    let param = AppParameter {
        input_path: "dir".to_string(),
        debug: false,
        image_transport: crate::kitty_image::ImageTransport::Auto,
    };
    App::new(param, DicomData::from_datasets(true, files))
}

fn file_node(app: &App, key: &str) -> tree_widget::Id {
    app.tree_widget.file_node(key).unwrap()
}

fn parent(app: &App, id: tree_widget::Id) -> tree_widget::Id {
    app.tree_widget.nodes[id].parent_id.unwrap()
}

fn image_of(app: &App, id: tree_widget::Id) -> Option<(String, u32)> {
    match app.node_preview(id)? {
        Preview::Single(key) => Some((key.file, key.frame)),
        Preview::Grid(_) => panic!("grid instead of one image"),
    }
}

fn grid_of(app: &App, id: tree_widget::Id) -> Vec<Option<(String, u32)>> {
    match app.node_preview(id) {
        Some(Preview::Grid(grid)) => grid
            .series
            .iter()
            .map(|series| series.image.clone().map(|key| (key.file, key.frame)))
            .collect(),
        other => panic!("no grid: {other:?}"),
    }
}

fn shown(file: &str, frame: u32) -> Option<(String, u32)> {
    Some((file.to_string(), frame))
}

#[test]
fn series_node_shows_the_middle_file_by_instance_number() {
    let mut app = app(vec![
        ("a.dcm", file("1.1.1", instance("5"))),
        ("b.dcm", file("1.1.1", instance("1"))),
        ("c.dcm", file("1.1.1", instance("4"))),
        ("d.dcm", file("1.1.1", instance("2"))),
        ("e.dcm", file("1.1.1", instance("3"))),
        ("z.dcm", file("1.1.2", instance("1"))),
    ]);
    app.sort_by_study();
    let series = parent(&app, file_node(&app, "a.dcm"));
    let study = parent(&app, series);

    assert_eq!(image_of(&app, series), shown("e.dcm", 0));
    assert_eq!(
        grid_of(&app, study),
        [shown("e.dcm", 0), shown("z.dcm", 0)],
        "middle file of each series"
    );
    assert_eq!(image_of(&app, file_node(&app, "a.dcm")), shown("a.dcm", 0));
    assert_eq!(image_of(&app, app.tree_widget.root_id), None);
}

#[test]
fn even_count_shows_the_upper_middle() {
    let app = app(vec![
        ("s/a.dcm", file("1.1.1", instance("4"))),
        ("s/b.dcm", file("1.1.1", instance("3"))),
        ("s/c.dcm", file("1.1.1", instance("2"))),
        ("s/d.dcm", file("1.1.1", instance("1"))),
    ]);
    let dir = parent(&app, file_node(&app, "s/a.dcm"));

    assert_eq!(image_of(&app, dir), shown("s/b.dcm", 0));
}

#[test]
fn without_instance_numbers_the_slice_position_orders_the_files() {
    let app = app(vec![
        ("s/a.dcm", file("1.1.1", at_z("30"))),
        ("s/b.dcm", file("1.1.1", at_z("10"))),
        ("s/c.dcm", file("1.1.1", at_z("20"))),
        ("s/d.dcm", file("1.1.1", at_z("40"))),
        ("t/x.dcm", file("1.1.2", vec![])),
    ]);
    let dir = parent(&app, file_node(&app, "s/a.dcm"));

    assert_eq!(image_of(&app, dir), shown("s/a.dcm", 0));
}

#[test]
fn without_instance_number_and_position_in_every_file_the_tree_order_is_used() {
    let app = app(vec![
        ("s/a.dcm", file("1.1.1", vec![])),
        ("s/b.dcm", file("1.1.1", [instance("1"), at_z("10")].concat())),
        ("s/c.dcm", file("1.1.1", [instance("3"), at_z("30")].concat())),
        ("s/d.dcm", file("1.1.1", [instance("2"), at_z("20")].concat())),
        ("t/x.dcm", file("1.1.2", vec![])),
    ]);
    let dir = parent(&app, file_node(&app, "s/a.dcm"));

    assert_eq!(image_of(&app, dir), shown("s/c.dcm", 0));
}

#[test]
fn directory_with_several_series_shows_the_middle_of_each_series_below_it() {
    let app = app(vec![
        ("x/a1.dcm", file("1.1.1", instance("1"))),
        ("x/a2.dcm", file("1.1.1", instance("2"))),
        ("x/b1.dcm", file("1.1.2", instance("1"))),
        ("x/b2.dcm", file("1.1.2", instance("2"))),
        ("x/b3.dcm", file("1.1.2", instance("3"))),
        ("x/sub/a3.dcm", file("1.1.1", instance("3"))),
        ("y/a4.dcm", file("1.1.1", instance("4"))),
    ]);
    let x = parent(&app, file_node(&app, "x/a1.dcm"));
    let sub = parent(&app, file_node(&app, "x/sub/a3.dcm"));

    assert_eq!(
        grid_of(&app, x),
        [shown("x/a2.dcm", 0), shown("x/b2.dcm", 0)],
        "a1..a3 below x, a4 is not"
    );
    assert_eq!(image_of(&app, sub), shown("x/sub/a3.dcm", 0));
}

#[test]
fn single_multi_frame_file_below_a_node_shows_its_middle_frame() {
    let frames = vec![element(tags::NUMBER_OF_FRAMES, VR::IS, "7")];
    let mut app = app(vec![("m/f.dcm", file("1.1.1", frames.clone())), ("n/g.dcm", file("1.1.2", frames))]);
    let dir = parent(&app, file_node(&app, "m/f.dcm"));
    let group = app.tree_widget.nodes[file_node(&app, "m/f.dcm")].children[0];

    assert_eq!(image_of(&app, dir), shown("m/f.dcm", 3));
    assert_eq!(image_of(&app, file_node(&app, "m/f.dcm")), shown("m/f.dcm", 0));
    assert_eq!(image_of(&app, group), shown("m/f.dcm", 0));

    app.show_image = true;
    app.tree_widget.selected_id = dir;
    app.update_image(&mut Vec::new());
    assert_eq!(
        app.current_frame,
        Some(ImageKey {
            file: "m/f.dcm".into(),
            frame: 3
        })
    );
    app.step_frame(1);
    assert_eq!(
        app.current_frame,
        Some(ImageKey {
            file: "m/f.dcm".into(),
            frame: 4
        })
    );
}

#[test]
fn chosen_image_follows_data_changes() {
    let mut app = app(vec![
        ("s/a.dcm", file("1.1.1", instance("1"))),
        ("s/b.dcm", file("1.1.1", instance("2"))),
        ("s/c.dcm", file("1.1.1", instance("3"))),
        ("t/x.dcm", file("1.1.2", vec![])),
    ]);
    app.tree_widget.selected_id = parent(&app, file_node(&app, "s/a.dcm"));
    assert_eq!(app.selected_image().map(|key| key.file), Some("s/b.dcm".to_string()));

    let old = app
        .dicom_data
        .dataset("s/c.dcm")
        .unwrap()
        .element(tags::INSTANCE_NUMBER)
        .unwrap()
        .clone();
    let new = element(tags::INSTANCE_NUMBER, VR::IS, "0");
    app.execute_cmd(Box::new(BatchEditCmd::single("s/c.dcm".into(), old, new)));

    assert_eq!(app.selected_image().map(|key| key.file), Some("s/a.dcm".to_string()));
}
