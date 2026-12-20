use std::collections::{BTreeMap, BTreeSet, HashMap};

use dicom_core::{DataElement, Tag, VR};
use dicom_dictionary_std::tags;

use crate::app_cmd::ElementChange;
use crate::dicom::{self, DicomData, TagElement, trimmed_string};

/// Patient module, PS3.3 C.7.1.1.
pub const PATIENT_MODULE_TAGS: [Tag; 28] = [
    tags::PATIENT_NAME,
    tags::PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID,
    tags::ISSUER_OF_PATIENT_ID_QUALIFIERS_SEQUENCE,
    tags::TYPE_OF_PATIENT_ID,
    tags::OTHER_PATIENT_I_DS_SEQUENCE,
    tags::OTHER_PATIENT_NAMES,
    tags::PATIENT_BIRTH_DATE,
    tags::PATIENT_BIRTH_TIME,
    tags::PATIENT_SEX,
    tags::QUALITY_CONTROL_SUBJECT,
    tags::REFERENCED_PATIENT_SEQUENCE,
    tags::REFERENCED_PATIENT_PHOTO_SEQUENCE,
    Tag(0x0010, 0x2160), // EthnicGroup, retired (deprecated constant)
    tags::ETHNIC_GROUP_CODE_SEQUENCE,
    tags::PATIENT_COMMENTS,
    tags::PATIENT_SPECIES_DESCRIPTION,
    tags::PATIENT_SPECIES_CODE_SEQUENCE,
    tags::PATIENT_BREED_DESCRIPTION,
    tags::PATIENT_BREED_CODE_SEQUENCE,
    tags::BREED_REGISTRATION_SEQUENCE,
    tags::RESPONSIBLE_PERSON,
    tags::RESPONSIBLE_PERSON_ROLE,
    tags::RESPONSIBLE_ORGANIZATION,
    tags::PATIENT_IDENTITY_REMOVED,
    tags::DEIDENTIFICATION_METHOD,
    tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE,
    tags::PATIENT_SEX_NEUTERED,
];

/// General Study (PS3.3 C.7.2.1) and Patient Study (C.7.2.2) modules.
pub const STUDY_MODULE_TAGS: [Tag; 43] = [
    tags::STUDY_INSTANCE_UID,
    tags::STUDY_DATE,
    tags::STUDY_TIME,
    tags::REFERRING_PHYSICIAN_NAME,
    tags::REFERRING_PHYSICIAN_IDENTIFICATION_SEQUENCE,
    tags::CONSULTING_PHYSICIAN_NAME,
    tags::CONSULTING_PHYSICIAN_IDENTIFICATION_SEQUENCE,
    tags::STUDY_ID,
    tags::ACCESSION_NUMBER,
    tags::ISSUER_OF_ACCESSION_NUMBER_SEQUENCE,
    tags::STUDY_DESCRIPTION,
    tags::PHYSICIANS_OF_RECORD,
    tags::PHYSICIANS_OF_RECORD_IDENTIFICATION_SEQUENCE,
    tags::NAME_OF_PHYSICIANS_READING_STUDY,
    tags::PHYSICIANS_READING_STUDY_IDENTIFICATION_SEQUENCE,
    tags::REQUESTING_SERVICE_CODE_SEQUENCE,
    tags::REFERENCED_STUDY_SEQUENCE,
    tags::PROCEDURE_CODE_SEQUENCE,
    tags::REASON_FOR_PERFORMED_PROCEDURE_CODE_SEQUENCE,
    tags::ADMITTING_DIAGNOSES_DESCRIPTION,
    tags::ADMITTING_DIAGNOSES_CODE_SEQUENCE,
    tags::PATIENT_AGE,
    tags::PATIENT_SIZE,
    tags::PATIENT_SIZE_CODE_SEQUENCE,
    tags::PATIENT_WEIGHT,
    tags::PATIENT_BODY_MASS_INDEX,
    tags::MEASURED_AP_DIMENSION,
    tags::MEASURED_LATERAL_DIMENSION,
    tags::MEDICAL_ALERTS,
    tags::ALLERGIES,
    tags::SMOKING_STATUS,
    tags::PREGNANCY_STATUS,
    tags::LAST_MENSTRUAL_DATE,
    tags::ADDITIONAL_PATIENT_HISTORY,
    tags::OCCUPATION,
    tags::PATIENT_STATE,
    tags::ADMISSION_ID,
    tags::ISSUER_OF_ADMISSION_ID_SEQUENCE,
    tags::SERVICE_EPISODE_ID,
    tags::SERVICE_EPISODE_DESCRIPTION,
    tags::ISSUER_OF_SERVICE_EPISODE_ID_SEQUENCE,
    tags::REASON_FOR_VISIT,
    tags::REASON_FOR_VISIT_CODE_SEQUENCE,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    /// Into the study of the target: patient and study attributes come from the reference file.
    IntoStudy,
    /// To the patient of the target as a new study: only the patient attributes come from the reference file.
    NewStudy,
}

impl MoveKind {
    pub fn key(self) -> char {
        match self {
            MoveKind::IntoStudy => 'p',
            MoveKind::NewStudy => 'P',
        }
    }
}

/// The reference file of the target: the first of `target_files` (files below the target node minus the marked files)
/// in study order. All of them must belong to one study (`IntoStudy`) or one patient (`NewStudy`).
pub fn resolve_target(data: &DicomData, kind: MoveKind, target_files: &BTreeSet<String>) -> Result<String, String> {
    if target_files.is_empty() {
        return Err("select a target outside the marked files".to_string());
    }
    let datasets = || target_files.iter().filter_map(|key| data.dataset(key));
    match kind {
        MoveKind::IntoStudy => {
            let uids: BTreeSet<_> = datasets().map(|ds| trimmed_string(ds, tags::STUDY_INSTANCE_UID)).collect();
            if uids.len() > 1 {
                return Err("select a single study as target".to_string());
            }
            if uids.contains(&None) {
                return Err("target study has no StudyInstanceUID".to_string());
            }
        }
        MoveKind::NewStudy => {
            let patients: BTreeSet<_> = datasets().map(|ds| dicom::patient_key(ds)).collect();
            if patients.len() > 1 {
                return Err("select a single patient as target".to_string());
            }
            if patients.contains(&None) {
                return Err("target patient has no PatientID/PatientName".to_string());
            }
        }
    }
    let keys: Vec<&str> = target_files.iter().map(String::as_str).collect();
    data.series_files_of(&keys)
        .into_iter()
        .find(|key| target_files.contains(key))
        .ok_or_else(|| "select a target outside the marked files".to_string())
}

/// The element changes that move `files` to the target of `reference`. Attributes of the target are copied from the
/// reference file (or removed if it lacks them). With `NewStudy` a study keeps its StudyInstanceUID only if all its loaded
/// files move; a series that moves only partly gets a new SeriesInstanceUID. Unchanged elements are left out.
pub fn plan_move(
    data: &DicomData,
    files: &[String],
    kind: MoveKind,
    reference: &str,
    new_uid: &mut dyn FnMut() -> String,
) -> Result<Vec<ElementChange>, String> {
    let reference_ds = data
        .dataset(reference)
        .ok_or_else(|| format!("reference file {reference} not loaded"))?;
    let moved: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut copied_tags: Vec<Tag> = PATIENT_MODULE_TAGS.to_vec();
    if kind == MoveKind::IntoStudy {
        copied_tags.extend(STUDY_MODULE_TAGS);
    }

    let study_uids = match kind {
        MoveKind::IntoStudy => HashMap::new(),
        MoveKind::NewStudy => uids_for_partly_moved(data, &moved, tags::STUDY_INSTANCE_UID, true, new_uid),
    };
    let series_uids = uids_for_partly_moved(data, &moved, tags::SERIES_INSTANCE_UID, false, new_uid);

    let reference_charset = trimmed_string(reference_ds, tags::SPECIFIC_CHARACTER_SET);
    let mut changes = Vec::new();
    for file in files {
        let Some(dataset) = data.dataset(file) else { continue };
        let mut wanted: Vec<(Tag, Option<TagElement>)> = copied_tags
            .iter()
            .map(|&tag| (tag, reference_ds.element(tag).ok().cloned()))
            .collect();
        if kind == MoveKind::NewStudy {
            let source_uid = trimmed_string(dataset, tags::STUDY_INSTANCE_UID);
            if let Some(uid) = study_uids.get(&source_uid) {
                wanted.push((tags::STUDY_INSTANCE_UID, Some(uid_element(tags::STUDY_INSTANCE_UID, uid))));
            }
        }
        if let Some(source_uid) = trimmed_string(dataset, tags::SERIES_INSTANCE_UID)
            && let Some(uid) = series_uids.get(&Some(source_uid))
        {
            wanted.push((tags::SERIES_INSTANCE_UID, Some(uid_element(tags::SERIES_INSTANCE_UID, uid))));
        }

        let file_changes: Vec<ElementChange> = wanted
            .into_iter()
            .filter_map(|(tag, new)| {
                let old = dataset.element(tag).ok().cloned();
                (!same_element(old.as_ref(), new.as_ref())).then(|| ElementChange {
                    filename: file.clone(),
                    tag,
                    old,
                    new,
                })
            })
            .collect();

        let charset = trimmed_string(dataset, tags::SPECIFIC_CHARACTER_SET);
        let needs_charset =
            charset != reference_charset && file_changes.iter().any(|change| change.new.as_ref().is_some_and(is_non_ascii_text));
        if needs_charset {
            if charset.as_deref().is_some_and(|charset| charset != "ISO_IR 6") {
                return Err(format!(
                    "character sets differ ({} vs {}) in {file}",
                    reference_charset.as_deref().unwrap_or("default"),
                    charset.unwrap_or_default()
                ));
            }
            changes.push(ElementChange {
                filename: file.clone(),
                tag: tags::SPECIFIC_CHARACTER_SET,
                old: dataset.element(tags::SPECIFIC_CHARACTER_SET).ok().cloned(),
                new: reference_ds.element(tags::SPECIFIC_CHARACTER_SET).ok().cloned(),
            });
        }
        changes.extend(file_changes);
    }
    Ok(changes)
}

/// One new UID per value of `tag` that only some of its loaded files have among `moved`; with `missing_too`, also one
/// shared UID for moved files without the tag.
fn uids_for_partly_moved(
    data: &DicomData,
    moved: &BTreeSet<&str>,
    tag: Tag,
    missing_too: bool,
    new_uid: &mut dyn FnMut() -> String,
) -> HashMap<Option<String>, String> {
    let mut counts: BTreeMap<Option<String>, (usize, usize)> = BTreeMap::new();
    for key in data.dataset_keys() {
        let Some(dataset) = data.dataset(key) else { continue };
        let (total, marked) = counts.entry(trimmed_string(dataset, tag)).or_default();
        *total += 1;
        *marked += usize::from(moved.contains(key));
    }
    counts
        .into_iter()
        .filter(|(uid, (total, marked))| *marked > 0 && if uid.is_some() { marked < total } else { missing_too })
        .map(|(uid, _)| (uid, new_uid()))
        .collect()
}

fn uid_element(tag: Tag, uid: &str) -> TagElement {
    DataElement::new(tag, VR::UI, uid)
}

fn same_element(a: Option<&TagElement>, b: Option<&TagElement>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.vr() == b.vr()
                && (a.value() == b.value()
                    || a.value().primitive().is_some()
                        && b.value().primitive().is_some()
                        && matches!((a.to_str(), b.to_str()), (Ok(x), Ok(y)) if trim_padding(&x) == trim_padding(&y)))
        }
        _ => false,
    }
}

fn trim_padding(value: &str) -> &str {
    value.trim_end_matches([' ', '\0'])
}

fn is_non_ascii_text(element: &TagElement) -> bool {
    matches!(element.vr(), VR::PN | VR::LO | VR::SH | VR::LT | VR::ST | VR::UT | VR::UC)
        && element.to_str().is_ok_and(|value| !value.is_ascii())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::app_cmd::ElementChange;
    use crate::dicom::TagSource;
    use crate::tree_widget::{Id, TreeWidget};
    use dicom_core::PrimitiveValue;
    use dicom_core::dictionary::{DataDictionary, DataDictionaryEntry};
    use dicom_dictionary_std::StandardDataDictionary;

    fn element(tag: Tag, value: &str) -> TagElement {
        let vr = StandardDataDictionary.by_tag(tag).map_or(VR::LO, |entry| entry.vr().relaxed());
        DataElement::new(tag, vr, PrimitiveValue::from(value))
    }

    fn file(values: &[(Tag, &str)]) -> dicom_object::FileDicomObject<dicom_object::InMemDicomObject> {
        DicomData::test_dataset(values.iter().map(|&(tag, value)| element(tag, value)).collect())
    }

    /// Doe (ID 1): study 1.1 (date 20240102, accession A1) with series 1.1.1 (a1, a2) and 1.1.2 (b1);
    /// Roe (ID 2): study 2.1 (no accession) with series 2.1.1 (c1, c2).
    pub fn sample() -> DicomData {
        use tags::*;
        let file_of = |patient: (&str, &str), study: &str, extra: &[(Tag, &str)], series: &str, number: &str| {
            let mut values = vec![
                (PATIENT_ID, patient.0.to_string()),
                (PATIENT_NAME, patient.1.to_string()),
                (STUDY_INSTANCE_UID, study.to_string()),
                (SERIES_INSTANCE_UID, series.to_string()),
                (INSTANCE_NUMBER, number.to_string()),
            ];
            values.extend(extra.iter().map(|&(tag, value)| (tag, value.to_string())));
            let values: Vec<(Tag, &str)> = values.iter().map(|(tag, value)| (*tag, value.as_str())).collect();
            file(&values)
        };
        let doe = ("1", "Doe^John");
        let roe = ("2", "Roe^Jane");
        let doe_study: &[(Tag, &str)] = &[(STUDY_DATE, "20240102"), (ACCESSION_NUMBER, "A1"), (PATIENT_BIRTH_DATE, "19700101")];
        let roe_study: &[(Tag, &str)] = &[(STUDY_DATE, "20230505"), (PATIENT_SEX, "F")];
        DicomData::from_datasets(
            true,
            vec![
                ("a1", file_of(doe, "1.1", doe_study, "1.1.1", "1")),
                ("a2", file_of(doe, "1.1", doe_study, "1.1.1", "2")),
                ("b1", file_of(doe, "1.1", doe_study, "1.1.2", "1")),
                ("c1", file_of(roe, "2.1", roe_study, "2.1.1", "1")),
                ("c2", file_of(roe, "2.1", roe_study, "2.1.1", "2")),
            ],
        )
    }

    fn uids() -> impl FnMut() -> String {
        let mut next = 0;
        move || {
            next += 1;
            format!("1.2.3.{next}")
        }
    }

    fn keys(files: &[&str]) -> Vec<String> {
        files.iter().map(|file| file.to_string()).collect()
    }

    fn plan(data: &DicomData, files: &[&str], kind: MoveKind, reference: &str) -> Result<Vec<ElementChange>, String> {
        plan_move(data, &keys(files), kind, reference, &mut uids())
    }

    fn apply(data: &mut DicomData, changes: &[ElementChange]) {
        for change in changes {
            let source = TagSource {
                tag: change.tag,
                filename: change.filename.as_str().into(),
            };
            let dataset = data.dicom_obj_for_source_mut(&source).unwrap();
            match &change.new {
                Some(element) => {
                    dataset.put_element(element.clone());
                }
                None => {
                    dataset.remove_element(change.tag);
                }
            }
        }
    }

    fn value(data: &DicomData, file: &str, tag: Tag) -> Option<String> {
        trimmed_string(data.dataset(file).unwrap(), tag)
    }

    fn outline(tree: &TreeWidget) -> Vec<String> {
        fn walk(tree: &TreeWidget, id: Id, depth: usize, out: &mut Vec<String>) {
            for &child in &tree.nodes[id].children {
                out.push(format!("{}{}", "  ".repeat(depth), tree.nodes[child].text));
                if tree.nodes[child].file.is_none() {
                    walk(tree, child, depth + 1, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(tree, tree.root_id, 0, &mut out);
        out
    }

    #[test]
    fn new_uid_is_valid() {
        let (a, b) = (crate::uid::new_uid(), crate::uid::new_uid());
        assert!(a.starts_with("2.25."), "{a}");
        assert!(a.len() <= 64, "{a}");
        assert!(a["2.25.".len()..].bytes().all(|b| b.is_ascii_digit()), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn into_study_copies_patient_and_study_attributes_and_removes_missing_ones() {
        let mut data = sample();
        let changes = plan(&data, &["c1", "c2"], MoveKind::IntoStudy, "a1").unwrap();
        apply(&mut data, &changes);
        for file in ["c1", "c2"] {
            assert_eq!(value(&data, file, tags::PATIENT_ID).as_deref(), Some("1"));
            assert_eq!(value(&data, file, tags::PATIENT_NAME).as_deref(), Some("Doe^John"));
            assert_eq!(value(&data, file, tags::PATIENT_BIRTH_DATE).as_deref(), Some("19700101"));
            assert_eq!(value(&data, file, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.1"));
            assert_eq!(value(&data, file, tags::STUDY_DATE).as_deref(), Some("20240102"));
            assert_eq!(value(&data, file, tags::ACCESSION_NUMBER).as_deref(), Some("A1"));
            assert_eq!(value(&data, file, tags::PATIENT_SEX), None);
            assert_eq!(value(&data, file, tags::SERIES_INSTANCE_UID).as_deref(), Some("2.1.1"));
        }
        assert!(changes.iter().any(|change| change.tag == tags::PATIENT_SEX && change.new.is_none()));
        assert!(
            changes
                .iter()
                .any(|change| change.tag == tags::ACCESSION_NUMBER && change.old.is_none())
        );
        assert_eq!(
            outline(&data.tree_sorted_by_study(false)),
            [
                "Patient Doe^John (ID 1) (1 study)",
                "  Study 2024-01-02 (3 series)",
                "    Series 1.1.1 (2 files)",
                "      a1",
                "      a2",
                "    Series 1.1.2 (1 file)",
                "      b1",
                "    Series 2.1.1 (2 files)",
                "      c1",
                "      c2",
            ]
        );
    }

    #[test]
    fn into_the_same_study_changes_nothing() {
        let data = sample();
        assert!(plan(&data, &["b1"], MoveKind::IntoStudy, "a1").unwrap().is_empty());
    }

    #[test]
    fn unchanged_elements_are_skipped() {
        let data = sample();
        let changes = plan(&data, &["c1", "c2"], MoveKind::IntoStudy, "a1").unwrap();
        assert!(changes.iter().all(|change| change.tag != tags::SERIES_INSTANCE_UID));
        let changed_tags: BTreeSet<Tag> = changes.iter().map(|change| change.tag).collect();
        assert_eq!(
            changed_tags,
            BTreeSet::from([
                tags::PATIENT_ID,
                tags::PATIENT_NAME,
                tags::PATIENT_BIRTH_DATE,
                tags::PATIENT_SEX,
                tags::STUDY_INSTANCE_UID,
                tags::STUDY_DATE,
                tags::ACCESSION_NUMBER,
            ])
        );
        assert_eq!(changes.len(), 2 * changed_tags.len());
    }

    #[test]
    fn new_study_keeps_the_uid_of_a_complete_study_and_only_copies_patient_attributes() {
        let mut data = sample();
        let changes = plan(&data, &["c1", "c2"], MoveKind::NewStudy, "a1").unwrap();
        apply(&mut data, &changes);
        for file in ["c1", "c2"] {
            assert_eq!(value(&data, file, tags::PATIENT_ID).as_deref(), Some("1"));
            assert_eq!(value(&data, file, tags::PATIENT_SEX), None);
            assert_eq!(value(&data, file, tags::STUDY_INSTANCE_UID).as_deref(), Some("2.1"));
            assert_eq!(value(&data, file, tags::STUDY_DATE).as_deref(), Some("20230505"));
            assert_eq!(value(&data, file, tags::ACCESSION_NUMBER), None);
        }
    }

    #[test]
    fn new_study_generates_one_uid_per_partly_moved_study() {
        let mut data = sample();
        let changes = plan(&data, &["a1", "a2"], MoveKind::NewStudy, "c1").unwrap();
        apply(&mut data, &changes);
        for file in ["a1", "a2"] {
            assert_eq!(value(&data, file, tags::PATIENT_ID).as_deref(), Some("2"));
            assert_eq!(value(&data, file, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3.1"));
            assert_eq!(value(&data, file, tags::SERIES_INSTANCE_UID).as_deref(), Some("1.1.1"));
            assert_eq!(value(&data, file, tags::STUDY_DATE).as_deref(), Some("20240102"));
        }
        assert_eq!(value(&data, "b1", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.1"));
    }

    #[test]
    fn partly_moved_series_gets_a_new_series_uid() {
        let mut data = sample();
        let changes = plan(&data, &["a2"], MoveKind::IntoStudy, "c1").unwrap();
        apply(&mut data, &changes);
        assert_eq!(value(&data, "a2", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.2.3.1"));
        assert_eq!(value(&data, "a2", tags::STUDY_INSTANCE_UID).as_deref(), Some("2.1"));
        assert_eq!(value(&data, "a1", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.1.1"));
    }

    #[test]
    fn new_study_keeps_the_grouping_of_several_source_studies() {
        let mut data = sample();
        let mut uid = uids();
        let changes = plan_move(&data, &keys(&["a1", "c1"]), MoveKind::NewStudy, "b1", &mut uid).unwrap();
        apply(&mut data, &changes);
        assert_eq!(value(&data, "a1", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3.1"));
        assert_eq!(value(&data, "c1", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3.2"));
        assert_eq!(value(&data, "a1", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.2.3.3"));
        assert_eq!(value(&data, "c1", tags::SERIES_INSTANCE_UID).as_deref(), Some("1.2.3.4"));
        assert_eq!(value(&data, "c1", tags::PATIENT_ID).as_deref(), Some("1"));
    }

    #[test]
    fn files_without_study_uid_share_one_new_uid() {
        let mut data = DicomData::from_datasets(
            true,
            vec![
                ("x1", file(&[(tags::PATIENT_ID, "9")])),
                ("x2", file(&[(tags::PATIENT_ID, "9")])),
                ("t", file(&[(tags::PATIENT_ID, "1"), (tags::STUDY_INSTANCE_UID, "1.1")])),
            ],
        );
        let changes = plan(&data, &["x1", "x2"], MoveKind::NewStudy, "t").unwrap();
        apply(&mut data, &changes);
        assert_eq!(value(&data, "x1", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3.1"));
        assert_eq!(value(&data, "x2", tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3.1"));
    }

    fn charset_data(target_charset: Option<&str>, moved_charset: Option<&str>) -> DicomData {
        let with_charset = |charset: Option<&str>, values: &[(Tag, &str)]| {
            let mut values = values.to_vec();
            values.extend(charset.map(|charset| (tags::SPECIFIC_CHARACTER_SET, charset)));
            file(&values)
        };
        DicomData::from_datasets(
            true,
            vec![
                (
                    "m",
                    with_charset(moved_charset, &[(tags::PATIENT_ID, "2"), (tags::STUDY_INSTANCE_UID, "2.1")]),
                ),
                (
                    "t",
                    with_charset(
                        target_charset,
                        &[
                            (tags::PATIENT_ID, "1"),
                            (tags::PATIENT_NAME, "Müller"),
                            (tags::STUDY_INSTANCE_UID, "1.1"),
                        ],
                    ),
                ),
            ],
        )
    }

    #[test]
    fn differing_charsets_with_non_ascii_values_are_refused() {
        let data = charset_data(Some("ISO_IR 192"), Some("ISO_IR 100"));
        assert_eq!(
            plan(&data, &["m"], MoveKind::IntoStudy, "t").unwrap_err(),
            "character sets differ (ISO_IR 192 vs ISO_IR 100) in m"
        );
    }

    #[test]
    fn charset_is_copied_if_the_destination_has_the_default_one() {
        for moved_charset in [None, Some("ISO_IR 6")] {
            let mut data = charset_data(Some("ISO_IR 192"), moved_charset);
            let changes = plan(&data, &["m"], MoveKind::IntoStudy, "t").unwrap();
            assert_eq!(changes[0].tag, tags::SPECIFIC_CHARACTER_SET);
            apply(&mut data, &changes);
            assert_eq!(value(&data, "m", tags::SPECIFIC_CHARACTER_SET).as_deref(), Some("ISO_IR 192"));
            assert_eq!(value(&data, "m", tags::PATIENT_NAME).as_deref(), Some("Müller"));
        }
    }

    #[test]
    fn ascii_values_need_no_charset_change() {
        let mut data = charset_data(Some("ISO_IR 192"), Some("ISO_IR 100"));
        let source = TagSource {
            tag: tags::PATIENT_NAME,
            filename: "t".into(),
        };
        data.dicom_obj_for_source_mut(&source)
            .unwrap()
            .put_element(element(tags::PATIENT_NAME, "Mueller"));
        let changes = plan(&data, &["m"], MoveKind::IntoStudy, "t").unwrap();
        assert!(changes.iter().all(|change| change.tag != tags::SPECIFIC_CHARACTER_SET));
    }

    #[test]
    fn copied_charset_survives_saving() {
        let dir = std::env::temp_dir().join(format!("dcmtagger-move-charset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = charset_data(Some("ISO_IR 100"), None);
        for key in ["m", "t"] {
            source.dataset(key).unwrap().write_to_file(dir.join(key)).unwrap();
        }
        let mut data = DicomData::load(&dir, None).unwrap();
        let changes = plan(&data, &["m"], MoveKind::IntoStudy, "t").unwrap();
        apply(&mut data, &changes);
        let saved = data.save_file("m");
        let reloaded = crate::file_open::open_file(dir.join("m"));
        let raw = std::fs::read(dir.join("m")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        saved.unwrap();
        let reloaded = reloaded.unwrap();
        assert_eq!(trimmed_string(&reloaded, tags::PATIENT_NAME).as_deref(), Some("Müller"));
        assert_eq!(
            trimmed_string(&reloaded, tags::SPECIFIC_CHARACTER_SET).as_deref(),
            Some("ISO_IR 100")
        );
        assert!(raw.windows(6).any(|w| w == b"M\xfcller"), "Latin-1 encoded on disk");
    }

    #[test]
    fn target_must_be_one_study_or_one_patient() {
        let data = sample();
        let set = |files: &[&str]| files.iter().map(|file| file.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(resolve_target(&data, MoveKind::IntoStudy, &set(&["b1", "a2"])).unwrap(), "a2");
        assert_eq!(resolve_target(&data, MoveKind::IntoStudy, &set(&["c2", "c1"])).unwrap(), "c1");
        assert_eq!(
            resolve_target(&data, MoveKind::IntoStudy, &set(&["a1", "c1"])).unwrap_err(),
            "select a single study as target"
        );
        assert_eq!(
            resolve_target(&data, MoveKind::NewStudy, &set(&["a1", "c1"])).unwrap_err(),
            "select a single patient as target"
        );
        assert_eq!(
            resolve_target(&data, MoveKind::NewStudy, &set(&[])).unwrap_err(),
            "select a target outside the marked files"
        );
        let unknown = DicomData::from_datasets(true, vec![("u", file(&[]))]);
        assert_eq!(
            resolve_target(&unknown, MoveKind::IntoStudy, &set(&["u"])).unwrap_err(),
            "target study has no StudyInstanceUID"
        );
        assert_eq!(
            resolve_target(&unknown, MoveKind::NewStudy, &set(&["u"])).unwrap_err(),
            "target patient has no PatientID/PatientName"
        );
    }
}
