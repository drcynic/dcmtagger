//! De-identification per DICOM PS3.15 Annex E (Basic Application Level Confidentiality Profile and options).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dicom_core::header::Header;
use dicom_core::value::{DataSetSequence, Value};
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::{FileDicomObject, InMemDicomObject};

use crate::app_cmd::{BatchEditCmd, ElementChange, FileChange};
use crate::deid_table::{EDITION, MASKED_RULES, RULES, SAFE_PRIVATE};
use crate::dicom::{DicomData, TagElement};
use crate::uid::new_uid;

type Dataset = FileDicomObject<InMemDicomObject>;

/// An action code as listed in Table E.1-1; composites are resolved by `resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawAction {
    D,
    Z,
    X,
    K,
    C,
    U,
    ZOrD,
    XOrZ,
    XOrD,
    XOrZOrD,
    XOrZOrUStar,
}

/// The supported action columns of Table E.1-1, in table order; Clean Structured Content and Clean Graphics follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Basic,
    SafePrivate,
    Uids,
    DeviceIdentity,
    InstitutionIdentity,
    PatientCharacteristics,
    FullDates,
    ModifiedDates,
    CleanDescriptors,
}

const COLUMNS: usize = 11;

#[derive(Debug)]
pub struct Rule {
    pub tag: u32,
    pub mask: u32,
    pub actions: [Option<RawAction>; COLUMNS],
}

impl Rule {
    pub const fn exact(tag: u32, actions: [Option<RawAction>; COLUMNS]) -> Self {
        Self {
            tag,
            mask: u32::MAX,
            actions,
        }
    }

    pub const fn masked(tag: u32, mask: u32, actions: [Option<RawAction>; COLUMNS]) -> Self {
        Self { tag, mask, actions }
    }

    fn matches(&self, tag: u32) -> bool {
        tag & self.mask == self.tag
    }

    pub fn action(&self, column: Column) -> Option<RawAction> {
        self.actions[column as usize]
    }
}

/// A private element known to be safe: `(group,xxEE)` in the block reserved by `creator`.
#[derive(Debug)]
pub struct SafePrivate {
    pub group: u16,
    pub element: u8,
    pub creator: &'static str,
}

impl SafePrivate {
    pub const fn new(group: u16, element: u8, creator: &'static str) -> Self {
        Self { group, element, creator }
    }
}

fn tag_value(tag: Tag) -> u32 {
    (u32::from(tag.group()) << 16) | u32::from(tag.element())
}

pub fn rule_for(tag: Tag) -> Option<&'static Rule> {
    let value = tag_value(tag);
    match RULES.binary_search_by_key(&value, |rule| rule.tag) {
        Ok(index) => Some(&RULES[index]),
        Err(_) => MASKED_RULES.iter().find(|rule| rule.matches(value)),
    }
}

fn is_safe_private(group: u16, element: u8, creator: &str) -> bool {
    let start = SAFE_PRIVATE.partition_point(|safe| (safe.group, safe.element) < (group, element));
    SAFE_PRIVATE[start..]
        .iter()
        .take_while(|safe| (safe.group, safe.element) == (group, element))
        .any(|safe| safe.creator == creator)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DateMode {
    #[default]
    Remove,
    Full,
    /// Shift dates by this many days.
    Shift(i32),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeidOptions {
    pub retain_safe_private: bool,
    pub retain_uids: bool,
    pub retain_device_identity: bool,
    pub retain_institution_identity: bool,
    pub retain_patient_characteristics: bool,
    pub dates: DateMode,
    pub clean_descriptors: bool,
    /// Used for PatientName and PatientID instead of an empty or dummy value.
    pub pseudonym: Option<String>,
}

/// CID 7050 code value and meaning of each supported column.
fn method_code(column: Column) -> (&'static str, &'static str) {
    match column {
        Column::Basic => ("113100", "Basic Application Confidentiality Profile"),
        Column::SafePrivate => ("113111", "Retain Safe Private Option"),
        Column::Uids => ("113110", "Retain UIDs Option"),
        Column::DeviceIdentity => ("113109", "Retain Device Identity Option"),
        Column::InstitutionIdentity => ("113112", "Retain Institution Identity Option"),
        Column::PatientCharacteristics => ("113108", "Retain Patient Characteristics Option"),
        Column::FullDates => ("113106", "Retain Longitudinal Temporal Information Full Dates Option"),
        Column::ModifiedDates => ("113107", "Retain Longitudinal Temporal Information Modified Dates Option"),
        Column::CleanDescriptors => ("113105", "Clean Descriptors Option"),
    }
}

impl DeidOptions {
    /// The enabled option columns, in table order.
    pub fn columns(&self) -> Vec<Column> {
        [
            (self.retain_safe_private, Column::SafePrivate),
            (self.retain_uids, Column::Uids),
            (self.retain_device_identity, Column::DeviceIdentity),
            (self.retain_institution_identity, Column::InstitutionIdentity),
            (self.retain_patient_characteristics, Column::PatientCharacteristics),
            (self.dates == DateMode::Full, Column::FullDates),
            (matches!(self.dates, DateMode::Shift(_)), Column::ModifiedDates),
            (self.clean_descriptors, Column::CleanDescriptors),
        ]
        .into_iter()
        .filter_map(|(enabled, column)| enabled.then_some(column))
        .collect()
    }

    /// Values of DeidentificationMethod: the profile with the table edition, then one value per option.
    pub fn method_values(&self) -> Vec<String> {
        let mut values = vec![format!("dcmtagger PS3.15 E Basic Profile {EDITION}")];
        values.extend(self.columns().into_iter().map(|column| method_code(column).1.to_string()));
        values
    }
}

/// A resolved action for one element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Remove,
    Empty,
    Dummy,
    Keep,
    Uid,
    ShiftDate,
    /// Keep, but list for manual review (C of an option whose cleaning cannot be automated).
    Review,
    /// Keep only if listed in the safe private attributes.
    SafePrivate,
}

/// The basic action, overridden by enabled options (K before C before others); composites resolve to their
/// IOD-safest member (X/Z → Z, Z/D, X/D, X/Z/D → D, X/Z/U* → U).
pub fn resolve(rule: &Rule, options: &DeidOptions) -> Action {
    let rank = |action: RawAction| match action {
        RawAction::K => 3,
        RawAction::C => 2,
        _ => 1,
    };
    let mut chosen = (rule.action(Column::Basic).unwrap_or(RawAction::X), Column::Basic);
    let mut chosen_rank = 0;
    for column in options.columns() {
        if let Some(action) = rule.action(column)
            && rank(action) > chosen_rank
        {
            chosen = (action, column);
            chosen_rank = rank(action);
        }
    }
    match chosen {
        (RawAction::D | RawAction::ZOrD | RawAction::XOrD | RawAction::XOrZOrD, _) => Action::Dummy,
        (RawAction::Z | RawAction::XOrZ, _) => Action::Empty,
        (RawAction::X, _) => Action::Remove,
        (RawAction::K, _) => Action::Keep,
        (RawAction::U | RawAction::XOrZOrUStar, _) => Action::Uid,
        (RawAction::C, Column::ModifiedDates) => Action::ShiftDate,
        (RawAction::C, Column::SafePrivate) => Action::SafePrivate,
        (RawAction::C, _) => Action::Review,
    }
}

const DUMMY_TEXT: &str = "ANONYMIZED";
const DUMMY_DA: &str = "19000101";
const DUMMY_TM: &str = "000000";
const DUMMY_DT: &str = "19000101000000";

pub fn dummy_value(vr: VR) -> Option<PrimitiveValue> {
    Some(match vr {
        VR::PN | VR::LO | VR::SH | VR::LT | VR::ST | VR::UT | VR::UC | VR::CS | VR::AE | VR::UR => DUMMY_TEXT.into(),
        VR::DA => DUMMY_DA.into(),
        VR::TM => DUMMY_TM.into(),
        VR::DT => DUMMY_DT.into(),
        VR::AS => "000D".into(),
        VR::DS | VR::IS => "0".into(),
        VR::US => 0u16.into(),
        VR::SS => 0i16.into(),
        VR::UL => 0u32.into(),
        VR::SL => 0i32.into(),
        VR::UV => 0u64.into(),
        VR::SV => 0i64.into(),
        VR::FL => 0f32.into(),
        VR::FD => 0f64.into(),
        _ => return None,
    })
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `YYYYMMDD` moved by `days`; `None` if it is not a valid date or leaves the years 0000–9999.
pub fn shift_date(date: &str, days: i32) -> Option<String> {
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (year, month, day) = (date[..4].parse().ok()?, date[4..6].parse().ok()?, date[6..].parse().ok()?);
    let since_epoch = days_from_civil(year, month, day);
    if civil_from_days(since_epoch) != (year, month, day) {
        return None;
    }
    let (year, month, day) = civil_from_days(since_epoch + i64::from(days));
    (0..=9999).contains(&year).then(|| format!("{year:04}{month:02}{day:02}"))
}

/// A DT value with its date part moved by `days`; time and timezone suffix are kept.
pub fn shift_date_time(value: &str, days: i32) -> Option<String> {
    let date = value.get(..8)?;
    Some(format!("{}{}", shift_date(date, days)?, &value[8..]))
}

/// The values of `elem` shifted by `days` (empty values stay empty), or `None` if one cannot be shifted.
fn shifted_values(elem: &TagElement, days: i32) -> Option<PrimitiveValue> {
    let shift = match elem.vr() {
        VR::DA => shift_date,
        VR::DT => shift_date_time,
        _ => return None,
    };
    let values = elem.value().to_multi_str().ok()?;
    let shifted = values
        .iter()
        .map(|value| {
            let value = value.trim_end_matches(['\0', ' ']).trim_start();
            if value.is_empty() {
                Some(String::new())
            } else {
                shift(value, days)
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some(PrimitiveValue::Strs(shifted.into_iter().collect()))
}

fn trim_uid(uid: &str) -> &str {
    uid.trim_end_matches(['\0', ' ']).trim_start()
}

fn is_private(tag: Tag) -> bool {
    tag.group() % 2 == 1
}

fn is_private_creator(tag: Tag) -> bool {
    is_private(tag) && (0x0010..=0x00FF).contains(&tag.element())
}

/// Applies the profile to datasets; UIDs are mapped through `remap` (called with trimmed, non-empty UIDs).
struct Cleaner<'a> {
    options: &'a DeidOptions,
    remap: &'a mut dyn FnMut(&str) -> String,
    review: BTreeSet<Tag>,
}

impl Cleaner<'_> {
    fn clean_object(&mut self, obj: &mut InMemDicomObject) {
        let tags: Vec<Tag> = obj.tags().collect();
        let creators: HashMap<(u16, u16), String> = tags
            .iter()
            .filter(|&&tag| is_private_creator(tag))
            .filter_map(|&tag| {
                let creator = obj.element(tag).ok()?.to_str().ok()?.trim().to_string();
                Some(((tag.group(), tag.element()), creator))
            })
            .collect();
        let mut kept_blocks = HashSet::new();
        for &tag in tags.iter().filter(|&&tag| !is_private_creator(tag)) {
            let Some(elem) = obj.take(tag) else { continue };
            let cleaned = if is_private(tag) {
                let creator = (tag.element() >= 0x1000)
                    .then(|| creators.get(&(tag.group(), tag.element() >> 8)))
                    .flatten();
                creator.and_then(|creator| self.clean_private(elem, creator))
            } else {
                self.clean_element(elem)
            };
            if let Some(cleaned) = cleaned {
                if is_private(tag) {
                    kept_blocks.insert((tag.group(), tag.element() >> 8));
                }
                obj.put(cleaned);
            }
        }
        for tag in tags.into_iter().filter(|&tag| is_private_creator(tag)) {
            if !kept_blocks.contains(&(tag.group(), tag.element())) {
                obj.remove_element(tag);
            }
        }
    }

    fn clean_private(&mut self, elem: TagElement, creator: &str) -> Option<TagElement> {
        let action = rule_for(elem.tag()).map_or(Action::Remove, |rule| resolve(rule, self.options));
        if action != Action::SafePrivate {
            return None;
        }
        let tag = elem.tag();
        if is_safe_private(tag.group(), (tag.element() & 0xFF) as u8, creator) {
            return Some(self.clean_items(elem));
        }
        // A private sequence not known to be safe is parsed and its content handled on its own merits (E.3.10).
        if elem.vr() == VR::SQ {
            let elem = self.clean_items(elem);
            return elem
                .items()
                .is_some_and(|items| items.iter().any(|item| item.iter().next().is_some()))
                .then_some(elem);
        }
        None
    }

    fn clean_element(&mut self, elem: TagElement) -> Option<TagElement> {
        let tag = elem.tag();
        if tag.group() == 0x7FE0 {
            return Some(elem);
        }
        if tag == tags::ENCRYPTED_ATTRIBUTES_SEQUENCE {
            return None;
        }
        let Some(rule) = rule_for(tag) else {
            return Some(self.clean_items(elem));
        };
        let vr = elem.vr();
        let pseudonym = self
            .options
            .pseudonym
            .as_deref()
            .filter(|_| tag == tags::PATIENT_NAME || tag == tags::PATIENT_ID);
        match resolve(rule, self.options) {
            Action::Remove | Action::SafePrivate => None,
            Action::Empty | Action::Dummy if pseudonym.is_some() => Some(DataElement::new(tag, vr, pseudonym.unwrap_or_default())),
            Action::Empty if vr == VR::SQ => Some(DataElement::new(tag, VR::SQ, DataSetSequence::new(Vec::new(), Length::UNDEFINED))),
            Action::Empty => Some(DataElement::new(tag, vr, PrimitiveValue::Empty)),
            Action::Dummy if vr == VR::UI => self.remap_uids(elem),
            Action::Dummy if vr == VR::SQ => Some(self.clean_items(elem)),
            Action::Dummy => dummy_value(vr).map(|value| DataElement::new(tag, vr, value)),
            Action::Keep => Some(self.clean_items(elem)),
            Action::Uid if vr == VR::SQ => Some(self.clean_items(elem)),
            Action::Uid if vr == VR::UI => self.remap_uids(elem),
            Action::Uid => None,
            Action::ShiftDate => match (vr, self.options.dates) {
                (VR::DA | VR::DT, DateMode::Shift(days)) => Some(match shifted_values(&elem, days) {
                    Some(value) => DataElement::new(tag, vr, value),
                    None => DataElement::new(tag, vr, dummy_value(vr).unwrap_or(PrimitiveValue::Empty)),
                }),
                (VR::TM, _) => Some(elem),
                (VR::SQ, _) => Some(self.clean_items(elem)),
                _ => {
                    self.review.insert(tag);
                    Some(elem)
                }
            },
            Action::Review => {
                self.review.insert(tag);
                Some(self.clean_items(elem))
            }
        }
    }

    /// `elem` with the profile applied to every item if it is a sequence; unchanged sequences are returned as they are.
    fn clean_items(&mut self, elem: TagElement) -> TagElement {
        let Some(items) = elem.items() else { return elem };
        let mut cleaned = items.to_vec();
        for item in &mut cleaned {
            self.clean_object(item);
        }
        if cleaned.as_slice() == items {
            return elem;
        }
        DataElement::new(elem.tag(), VR::SQ, DataSetSequence::new(cleaned, Length::UNDEFINED))
    }

    fn remap_uids(&mut self, elem: TagElement) -> Option<TagElement> {
        let Value::Primitive(value) = elem.value() else { return None };
        let mapped: Vec<String> = value
            .to_multi_str()
            .iter()
            .map(|uid| {
                let uid = trim_uid(uid);
                if uid.is_empty() { String::new() } else { (self.remap)(uid) }
            })
            .collect();
        Some(DataElement::new(
            elem.tag(),
            VR::UI,
            PrimitiveValue::Strs(mapped.into_iter().collect()),
        ))
    }
}

/// Maps every original UID to one new UID for the whole session, so references stay consistent across files and
/// operations.
#[derive(Debug, Default, Clone)]
pub struct UidMap {
    map: HashMap<String, String>,
}

impl UidMap {
    pub fn remap(&mut self, uid: &str) -> String {
        self.map.entry(uid.to_string()).or_insert_with(new_uid).clone()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

/// Filters the elements after PixelData that are read from disk when an anonymized file is saved or shown.
#[derive(Debug)]
pub struct TailFilter {
    options: DeidOptions,
    uids: HashMap<String, String>,
}

impl TailFilter {
    pub fn apply(&self, tail: &mut InMemDicomObject) {
        let mut remap = |uid: &str| self.uids.get(uid).cloned().unwrap_or_else(new_uid);
        let mut cleaner = Cleaner {
            options: &self.options,
            remap: &mut remap,
            review: BTreeSet::new(),
        };
        cleaner.clean_object(tail);
    }
}

fn code_item(code: &str, meaning: &str) -> InMemDicomObject {
    InMemDicomObject::from_element_iter([
        DataElement::new(tags::CODE_VALUE, VR::SH, code),
        DataElement::new(tags::CODING_SCHEME_DESIGNATOR, VR::SH, "DCM"),
        DataElement::new(tags::CODE_MEANING, VR::LO, meaning),
    ])
}

/// `dataset` de-identified with `options`, with the de-identification attributes added and the file meta updated;
/// also returns the tags kept for manual review.
pub fn anonymize(dataset: &Dataset, options: &DeidOptions, remap: &mut dyn FnMut(&str) -> String) -> (Dataset, BTreeSet<Tag>) {
    let mut new = dataset.clone();
    let mut cleaner = Cleaner {
        options,
        remap,
        review: BTreeSet::new(),
    };
    cleaner.clean_object(&mut new);

    new.put(DataElement::new(tags::PATIENT_IDENTITY_REMOVED, VR::CS, "YES"));
    let methods = options.method_values();
    new.put(DataElement::new(
        tags::DEIDENTIFICATION_METHOD,
        VR::LO,
        PrimitiveValue::Strs(methods.into_iter().collect()),
    ));
    let items: Vec<_> = std::iter::once(Column::Basic)
        .chain(options.columns())
        .map(|column| {
            let (code, meaning) = method_code(column);
            code_item(code, meaning)
        })
        .collect();
    new.put(DataElement::new(
        tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(items, Length::UNDEFINED),
    ));
    let temporal = match options.dates {
        DateMode::Remove => "REMOVED",
        DateMode::Full => "UNMODIFIED",
        DateMode::Shift(_) => "MODIFIED",
    };
    new.put(DataElement::new(tags::LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED, VR::CS, temporal));

    let sop_instance_uid = new
        .element(tags::SOP_INSTANCE_UID)
        .ok()
        .and_then(|elem| elem.to_str().ok())
        .map(|uid| trim_uid(&uid).to_string());
    let meta = new.meta_mut();
    if !options.retain_uids {
        let old_uid = trim_uid(&meta.media_storage_sop_instance_uid).to_string();
        meta.media_storage_sop_instance_uid = match sop_instance_uid {
            Some(uid) if !uid.is_empty() => uid,
            _ if old_uid.is_empty() => old_uid,
            _ => (cleaner.remap)(&old_uid),
        };
    }
    meta.source_application_entity_title = None;
    meta.sending_application_entity_title = None;
    meta.receiving_application_entity_title = None;
    meta.private_information_creator_uid = None;
    meta.private_information = None;
    meta.update_information_group_length();
    (new, cleaner.review)
}

/// Element changes between the top-level elements of `old` and `new`.
fn element_changes(filename: &str, old: &InMemDicomObject, new: &InMemDicomObject) -> Vec<ElementChange> {
    let tags: BTreeSet<Tag> = old.tags().chain(new.tags()).collect();
    tags.into_iter()
        .filter_map(|tag| {
            let (old, new) = (old.element(tag).ok(), new.element(tag).ok());
            (old != new).then(|| ElementChange {
                filename: filename.to_string(),
                tag,
                old: old.cloned(),
                new: new.cloned(),
            })
        })
        .collect()
}

#[derive(Debug)]
pub struct Anonymization {
    pub cmd: BatchEditCmd,
    pub files: usize,
    pub new_uids: usize,
    /// Tags kept for manual review with the number of files containing them.
    pub review: BTreeMap<Tag, usize>,
}

/// One command that anonymizes `files` of `data` in place, mapping UIDs through the session-wide `uids`.
pub fn anonymize_files(data: &DicomData, files: &[String], options: &DeidOptions, uids: &mut UidMap) -> Anonymization {
    let uids_before = uids.len();
    let mut changes = Vec::new();
    let mut new_datasets = Vec::new();
    let mut review: BTreeMap<Tag, usize> = BTreeMap::new();
    for file in files {
        let Some(dataset) = data.dataset(file) else { continue };
        let (new, file_review) = anonymize(dataset, options, &mut |uid| uids.remap(uid));
        for tag in file_review {
            *review.entry(tag).or_default() += 1;
        }
        changes.extend(element_changes(file, dataset, &new));
        new_datasets.push((file, dataset.meta().clone(), new));
    }
    let filter = Arc::new(TailFilter {
        options: options.clone(),
        uids: uids.map.clone(),
    });
    let file_changes = new_datasets
        .into_iter()
        .map(|(file, old_meta, new)| FileChange {
            filename: file.clone(),
            old_meta,
            new_meta: new.meta().clone(),
            old_tail_filter: data.tail_filter(file).cloned(),
            new_tail_filter: Some(filter.clone()),
        })
        .collect::<Vec<_>>();
    let count = file_changes.len();
    let label = format!("anonymization of {count} file{}", if count == 1 { "" } else { "s" });
    Anonymization {
        cmd: BatchEditCmd::new(label, changes).with_file_changes(file_changes),
        files: count,
        new_uids: uids.len() - uids_before,
        review,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deid_table::EDITION;

    fn element(tag: Tag, vr: VR, value: &str) -> TagElement {
        DataElement::new(tag, vr, value)
    }

    fn sequence(tag: Tag, items: Vec<Vec<TagElement>>) -> TagElement {
        let items: Vec<_> = items.into_iter().map(InMemDicomObject::from_element_iter).collect();
        DataElement::new(tag, VR::SQ, DataSetSequence::new(items, Length::UNDEFINED))
    }

    fn dataset(elements: Vec<TagElement>) -> Dataset {
        DicomData::test_dataset(elements)
    }

    fn run(dataset: &Dataset, options: &DeidOptions, uids: &mut UidMap) -> (Dataset, BTreeSet<Tag>) {
        anonymize(dataset, options, &mut |uid| uids.remap(uid))
    }

    fn basic(dataset: &Dataset) -> Dataset {
        run(dataset, &DeidOptions::default(), &mut UidMap::default()).0
    }

    fn strings(obj: &InMemDicomObject, tag: Tag) -> Option<Vec<String>> {
        obj.element(tag).ok().map(|elem| elem.value().to_multi_str().unwrap().to_vec())
    }

    fn string(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
        obj.element(tag).ok().map(|elem| elem.to_str().unwrap().to_string())
    }

    fn rule(tag: Tag) -> &'static Rule {
        rule_for(tag).unwrap_or_else(|| panic!("no rule for {tag}"))
    }

    #[test]
    fn table_is_complete_sorted_and_has_the_expected_actions() {
        assert!(RULES.len() > 500, "{}", RULES.len());
        assert!(RULES.windows(2).all(|pair| pair[0].tag < pair[1].tag));
        assert!(RULES.iter().chain(&MASKED_RULES).all(|rule| rule.action(Column::Basic).is_some()));
        assert!(!SAFE_PRIVATE.is_empty());
        assert!(
            SAFE_PRIVATE
                .windows(2)
                .all(|pair| (pair[0].group, pair[0].element, pair[0].creator) < (pair[1].group, pair[1].element, pair[1].creator))
        );
        assert!(EDITION.len() == 5 && EDITION.starts_with("20"), "{EDITION}");

        let basic = |tag| rule(tag).action(Column::Basic).unwrap();
        assert_eq!(basic(tags::PATIENT_NAME), RawAction::Z);
        assert_eq!(basic(tags::PATIENT_ID), RawAction::ZOrD);
        assert_eq!(basic(tags::PATIENT_BIRTH_DATE), RawAction::Z);
        assert_eq!(basic(tags::ACCESSION_NUMBER), RawAction::Z);
        assert_eq!(basic(tags::SOP_INSTANCE_UID), RawAction::U);
        assert_eq!(basic(tags::STUDY_INSTANCE_UID), RawAction::U);
        assert_eq!(basic(tags::REFERENCED_SOP_INSTANCE_UID), RawAction::U);
        assert_eq!(basic(tags::REFERENCED_IMAGE_SEQUENCE), RawAction::XOrZOrUStar);
        assert_eq!(basic(tags::INSTITUTION_NAME), RawAction::XOrZOrD);
        assert_eq!(rule(tags::INSTITUTION_NAME).action(Column::InstitutionIdentity), Some(RawAction::K));
        assert_eq!(basic(tags::STUDY_DATE), RawAction::Z);
        assert_eq!(rule(tags::STUDY_DATE).action(Column::FullDates), Some(RawAction::K));
        assert_eq!(rule(tags::STUDY_DATE).action(Column::ModifiedDates), Some(RawAction::C));
        assert_eq!(basic(Tag(0x5002, 0x3000)), RawAction::X);
        assert_eq!(basic(Tag(0x6000, 0x3000)), RawAction::X);
        assert_eq!(basic(Tag(0x6002, 0x4000)), RawAction::X);
        assert!(rule_for(Tag(0x6000, 0x0010)).is_none());
        assert_eq!(rule(Tag(0x5001, 0x0010)).action(Column::SafePrivate), Some(RawAction::C));
        assert_eq!(rule(Tag(0x0009, 0x1001)).action(Column::SafePrivate), Some(RawAction::C));
        assert!(rule_for(tags::ROWS).is_none());
    }

    #[test]
    fn composites_resolve_to_the_iod_safest_member() {
        let options = DeidOptions::default();
        let resolved = |basic| {
            resolve(
                &Rule::exact(0, [Some(basic), None, None, None, None, None, None, None, None, None, None]),
                &options,
            )
        };
        assert_eq!(resolved(RawAction::D), Action::Dummy);
        assert_eq!(resolved(RawAction::Z), Action::Empty);
        assert_eq!(resolved(RawAction::X), Action::Remove);
        assert_eq!(resolved(RawAction::K), Action::Keep);
        assert_eq!(resolved(RawAction::U), Action::Uid);
        assert_eq!(resolved(RawAction::XOrZ), Action::Empty);
        assert_eq!(resolved(RawAction::ZOrD), Action::Dummy);
        assert_eq!(resolved(RawAction::XOrD), Action::Dummy);
        assert_eq!(resolved(RawAction::XOrZOrD), Action::Dummy);
        assert_eq!(resolved(RawAction::XOrZOrUStar), Action::Uid);
    }

    #[test]
    fn options_override_the_basic_action_with_keep_before_clean() {
        let instance_date = rule(tags::INSTANCE_CREATION_DATE);
        assert_eq!(resolve(instance_date, &DeidOptions::default()), Action::Dummy);
        let full = DeidOptions {
            dates: DateMode::Full,
            ..Default::default()
        };
        assert_eq!(resolve(instance_date, &full), Action::Keep);
        let shift = DeidOptions {
            dates: DateMode::Shift(-10),
            ..Default::default()
        };
        assert_eq!(resolve(instance_date, &shift), Action::ShiftDate);

        let both = Rule::exact(
            0,
            [
                Some(RawAction::X),
                None,
                None,
                Some(RawAction::C),
                None,
                None,
                None,
                None,
                Some(RawAction::C),
                None,
                None,
            ],
        );
        let mut options = DeidOptions {
            retain_device_identity: true,
            clean_descriptors: true,
            ..Default::default()
        };
        assert_eq!(resolve(&both, &options), Action::Review);
        let keep_and_clean = Rule::exact(
            0,
            [
                Some(RawAction::X),
                None,
                Some(RawAction::K),
                None,
                None,
                None,
                None,
                None,
                Some(RawAction::C),
                None,
                None,
            ],
        );
        options.retain_uids = true;
        assert_eq!(resolve(&keep_and_clean, &options), Action::Keep);
        assert_eq!(resolve(rule(tags::STUDY_DESCRIPTION), &options), Action::Review);
        assert_eq!(resolve(rule(tags::STUDY_DESCRIPTION), &DeidOptions::default()), Action::Remove);
    }

    #[test]
    fn dummy_values_are_valid_for_their_vr() {
        for vr in [VR::PN, VR::LO, VR::SH, VR::CS, VR::AE, VR::LT, VR::ST, VR::UT, VR::UC] {
            let value = dummy_value(vr).unwrap().to_str().to_string();
            assert!(value.len() <= 16 && value.chars().all(|c| c.is_ascii_uppercase()), "{vr:?} {value}");
        }
        assert_eq!(shift_date(&dummy_value(VR::DA).unwrap().to_str(), 0).as_deref(), Some(DUMMY_DA));
        assert_eq!(dummy_value(VR::TM).unwrap().to_str(), "000000");
        assert!(shift_date_time(&dummy_value(VR::DT).unwrap().to_str(), 0).is_some());
        assert_eq!(dummy_value(VR::AS).unwrap().to_str(), "000D");
        assert_eq!(dummy_value(VR::DS).unwrap().to_str(), "0");
        assert_eq!(dummy_value(VR::US).unwrap(), PrimitiveValue::from(0u16));
        for vr in [VR::OB, VR::OW, VR::UN, VR::SQ, VR::AT, VR::UI] {
            assert!(dummy_value(vr).is_none(), "{vr:?}");
        }
    }

    #[test]
    fn basic_profile_cleans_patient_attributes_and_removes_descriptions() {
        let original = dataset(vec![
            element(tags::PATIENT_NAME, VR::PN, "Doe^John"),
            element(tags::PATIENT_ID, VR::LO, "12345"),
            element(tags::PATIENT_BIRTH_DATE, VR::DA, "19700101"),
            element(tags::STUDY_DESCRIPTION, VR::LO, "CT Thorax Dr. Smith"),
            element(tags::INSTITUTION_NAME, VR::LO, "General Hospital"),
            element(tags::ROWS, VR::US, "512"),
            sequence(
                tags::OTHER_PATIENT_I_DS_SEQUENCE,
                vec![vec![element(tags::PATIENT_ID, VR::LO, "999")]],
            ),
            sequence(
                tags::REQUEST_ATTRIBUTES_SEQUENCE,
                vec![vec![element(tags::ACCESSION_NUMBER, VR::SH, "A1")]],
            ),
        ]);
        let anonymized = basic(&original);
        assert_eq!(
            anonymized.element(tags::PATIENT_NAME).unwrap().value(),
            &Value::Primitive(PrimitiveValue::Empty)
        );
        assert_eq!(string(&anonymized, tags::PATIENT_ID).as_deref(), Some(DUMMY_TEXT));
        assert_eq!(
            anonymized.element(tags::PATIENT_BIRTH_DATE).unwrap().value(),
            &Value::Primitive(PrimitiveValue::Empty)
        );
        assert!(anonymized.element(tags::STUDY_DESCRIPTION).is_err());
        assert_eq!(string(&anonymized, tags::INSTITUTION_NAME).as_deref(), Some(DUMMY_TEXT));
        assert_eq!(anonymized.element(tags::ROWS).unwrap(), original.element(tags::ROWS).unwrap());
        assert!(anonymized.element(tags::OTHER_PATIENT_I_DS_SEQUENCE).is_err());
        assert!(anonymized.element(tags::REQUEST_ATTRIBUTES_SEQUENCE).is_err());
    }

    #[test]
    fn nested_sequences_are_cleaned_at_every_depth() {
        let original = dataset(vec![sequence(
            tags::REFERENCED_SERIES_SEQUENCE,
            vec![vec![sequence(
                tags::CONTENT_SEQUENCE,
                vec![vec![sequence(
                    tags::CONTENT_SEQUENCE,
                    vec![vec![
                        element(tags::PATIENT_NAME, VR::PN, "Doe^John"),
                        element(tags::CODE_VALUE, VR::SH, "113100"),
                    ]],
                )]],
            )]],
        )]);
        let anonymized = basic(&original);
        let level1 = &anonymized.element(tags::REFERENCED_SERIES_SEQUENCE).unwrap().items().unwrap()[0];
        let level2 = &level1.element(tags::CONTENT_SEQUENCE).unwrap().items().unwrap()[0];
        let level3 = &level2.element(tags::CONTENT_SEQUENCE).unwrap().items().unwrap()[0];
        assert_eq!(
            level3.element(tags::PATIENT_NAME).unwrap().value(),
            &Value::Primitive(PrimitiveValue::Empty)
        );
        assert_eq!(string(level3, tags::CODE_VALUE).as_deref(), Some("113100"));
    }

    #[test]
    fn uids_map_consistently_across_files_depths_and_values() {
        let referenced = dataset(vec![
            element(tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            element(tags::FRAME_OF_REFERENCE_UID, VR::UI, "1.2.9"),
        ]);
        let mut referencing = dataset(vec![
            element(tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            sequence(
                tags::REFERENCED_SERIES_SEQUENCE,
                vec![vec![sequence(
                    tags::REFERENCED_INSTANCE_SEQUENCE,
                    vec![vec![element(tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, "1.2.3.4\0")]],
                )]],
            ),
            DataElement::new(
                tags::REFERENCED_FRAME_OF_REFERENCE_UID,
                VR::UI,
                PrimitiveValue::Strs(["1.2.9".to_string(), "1.2.10".to_string()].into_iter().collect()),
            ),
        ]);
        referencing.put(element(tags::SOP_INSTANCE_UID, VR::UI, "1.2.3.5"));
        let mut uids = UidMap::default();
        let (first, _) = run(&referenced, &DeidOptions::default(), &mut uids);
        let (second, _) = run(&referencing, &DeidOptions::default(), &mut uids);

        let new_instance = string(&first, tags::SOP_INSTANCE_UID).unwrap();
        assert!(new_instance.starts_with("2.25."), "{new_instance}");
        assert_eq!(string(&first, tags::STUDY_INSTANCE_UID), string(&second, tags::STUDY_INSTANCE_UID));
        assert_ne!(string(&first, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3"));
        let series = &second.element(tags::REFERENCED_SERIES_SEQUENCE).unwrap().items().unwrap()[0];
        let instance = &series.element(tags::REFERENCED_INSTANCE_SEQUENCE).unwrap().items().unwrap()[0];
        assert_eq!(string(instance, tags::REFERENCED_SOP_INSTANCE_UID), Some(new_instance.clone()));
        let related = strings(&second, tags::REFERENCED_FRAME_OF_REFERENCE_UID).unwrap();
        assert_eq!(related.len(), 2);
        assert_eq!(Some(&related[0]), string(&first, tags::FRAME_OF_REFERENCE_UID).as_ref());
        assert_ne!(related[0], related[1]);

        assert_eq!(first.meta().media_storage_sop_instance_uid, new_instance);
        assert_eq!(
            second.meta().media_storage_sop_instance_uid,
            string(&second, tags::SOP_INSTANCE_UID).unwrap()
        );
        let (again, _) = run(&referenced, &DeidOptions::default(), &mut uids);
        assert_eq!(string(&again, tags::SOP_INSTANCE_UID), Some(new_instance));
    }

    #[test]
    fn retain_uids_keeps_uids_and_the_file_meta_instance() {
        let original = dataset(vec![element(tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3")]);
        let options = DeidOptions {
            retain_uids: true,
            ..Default::default()
        };
        let (anonymized, _) = run(&original, &options, &mut UidMap::default());
        assert_eq!(string(&anonymized, tags::STUDY_INSTANCE_UID).as_deref(), Some("1.2.3"));
        assert_eq!(string(&anonymized, tags::SOP_INSTANCE_UID).as_deref(), Some("1.2.3.4"));
        assert_eq!(
            anonymized.meta().media_storage_sop_instance_uid,
            original.meta().media_storage_sop_instance_uid
        );
    }

    #[test]
    fn file_meta_drops_application_entities_and_private_information() {
        let mut original = dataset(Vec::new());
        original.meta_mut().source_application_entity_title = Some("MODALITY".to_string());
        original.meta_mut().private_information_creator_uid = Some("1.2.3".to_string());
        original.meta_mut().private_information = Some(vec![1, 2]);
        let anonymized = basic(&original);
        let meta = anonymized.meta();
        assert_eq!(meta.source_application_entity_title, None);
        assert_eq!(meta.private_information_creator_uid, None);
        assert_eq!(meta.private_information, None);
        assert_eq!(meta.transfer_syntax, original.meta().transfer_syntax);
        let mut expected = meta.clone();
        expected.update_information_group_length();
        assert_eq!(meta.information_group_length, expected.information_group_length);
    }

    #[test]
    fn deidentification_attributes_are_added() {
        let anonymized = basic(&dataset(Vec::new()));
        assert_eq!(string(&anonymized, tags::PATIENT_IDENTITY_REMOVED).as_deref(), Some("YES"));
        assert_eq!(
            strings(&anonymized, tags::DEIDENTIFICATION_METHOD).unwrap(),
            vec![format!("dcmtagger PS3.15 E Basic Profile {EDITION}")]
        );
        let codes = anonymized
            .element(tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE)
            .unwrap()
            .items()
            .unwrap();
        assert_eq!(codes.len(), 1);
        assert_eq!(string(&codes[0], tags::CODE_VALUE).as_deref(), Some("113100"));
        assert_eq!(string(&codes[0], tags::CODING_SCHEME_DESIGNATOR).as_deref(), Some("DCM"));
        assert_eq!(
            string(&anonymized, tags::LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED).as_deref(),
            Some("REMOVED")
        );

        let options = DeidOptions {
            retain_safe_private: true,
            retain_uids: true,
            retain_device_identity: true,
            retain_institution_identity: true,
            retain_patient_characteristics: true,
            dates: DateMode::Shift(-100),
            clean_descriptors: true,
            pseudonym: None,
        };
        let (anonymized, _) = run(&dataset(Vec::new()), &options, &mut UidMap::default());
        let methods = strings(&anonymized, tags::DEIDENTIFICATION_METHOD).unwrap();
        assert_eq!(methods.len(), 8);
        assert!(methods.iter().all(|value| value.len() <= 64), "{methods:?}");
        let codes = anonymized
            .element(tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE)
            .unwrap()
            .items()
            .unwrap();
        let values: Vec<_> = codes.iter().map(|item| string(item, tags::CODE_VALUE).unwrap()).collect();
        assert_eq!(
            values,
            ["113100", "113111", "113110", "113109", "113112", "113108", "113107", "113105"]
        );
        assert!(codes.iter().all(|item| string(item, tags::CODE_MEANING).unwrap().len() <= 64));
        assert_eq!(
            string(&anonymized, tags::LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED).as_deref(),
            Some("MODIFIED")
        );
    }

    fn private_dataset() -> Dataset {
        dataset(vec![
            element(Tag(0x7053, 0x0010), VR::LO, "Philips PET Private Group"),
            element(Tag(0x7053, 0x1000), VR::DS, "1.5"),
            element(Tag(0x7053, 0x1001), VR::LO, "Doe^John"),
            element(Tag(0x0009, 0x0010), VR::LO, "UNKNOWN VENDOR"),
            element(Tag(0x0009, 0x1000), VR::LO, "secret"),
            element(Tag(0x0011, 0x1000), VR::LO, "no creator"),
            sequence(
                tags::REFERENCED_SERIES_SEQUENCE,
                vec![vec![
                    element(Tag(0x0009, 0x0010), VR::LO, "X"),
                    element(Tag(0x0009, 0x1000), VR::LO, "y"),
                ]],
            ),
        ])
    }

    #[test]
    fn private_elements_and_creators_are_removed() {
        let anonymized = basic(&private_dataset());
        assert!(anonymized.iter().all(|elem| elem.tag().group() % 2 == 0));
        let item = &anonymized.element(tags::REFERENCED_SERIES_SEQUENCE).unwrap().items().unwrap()[0];
        assert_eq!(item.iter().count(), 0);
    }

    #[test]
    fn retain_safe_private_keeps_listed_elements_with_their_creator() {
        let options = DeidOptions {
            retain_safe_private: true,
            ..Default::default()
        };
        let (anonymized, _) = run(&private_dataset(), &options, &mut UidMap::default());
        let private: Vec<Tag> = anonymized
            .iter()
            .map(|elem| elem.tag())
            .filter(|tag| tag.group() % 2 == 1)
            .collect();
        assert_eq!(private, [Tag(0x7053, 0x0010), Tag(0x7053, 0x1000)]);
    }

    #[test]
    fn unsafe_private_sequences_are_kept_only_with_safe_content() {
        let options = DeidOptions {
            retain_safe_private: true,
            ..Default::default()
        };
        let inner_safe = vec![
            element(Tag(0x7053, 0x0010), VR::LO, "Philips PET Private Group"),
            element(Tag(0x7053, 0x1009), VR::DS, "2"),
        ];
        let original = dataset(vec![
            element(Tag(0x0019, 0x0010), VR::LO, "UNKNOWN VENDOR"),
            sequence(Tag(0x0019, 0x1001), vec![inner_safe.clone()]),
            sequence(Tag(0x0019, 0x1002), vec![vec![element(tags::PATIENT_COMMENTS, VR::LT, "secret")]]),
        ]);
        let (anonymized, _) = run(&original, &options, &mut UidMap::default());
        let kept = anonymized.element(Tag(0x0019, 0x1001)).unwrap().items().unwrap();
        assert_eq!(kept[0], InMemDicomObject::from_element_iter(inner_safe));
        assert!(anonymized.element(Tag(0x0019, 0x1002)).is_err());
        assert!(anonymized.element(Tag(0x0019, 0x0010)).is_ok());
    }

    #[test]
    fn binary_or_unknown_elements_with_dummy_or_uid_rules_are_removed() {
        let original = dataset(vec![
            DataElement::new(tags::STUDY_INSTANCE_UID, VR::UN, PrimitiveValue::from(b"1.2.3\0".as_slice())),
            DataElement::new(tags::INSTITUTION_NAME, VR::UN, PrimitiveValue::from(b"Hospital".as_slice())),
        ]);
        let anonymized = basic(&original);
        assert!(anonymized.element(tags::STUDY_INSTANCE_UID).is_err());
        assert!(anonymized.element(tags::INSTITUTION_NAME).is_err());
    }

    #[test]
    fn pseudonym_replaces_patient_name_and_id() {
        let original = dataset(vec![
            element(tags::PATIENT_NAME, VR::PN, "Doe^John"),
            element(tags::PATIENT_ID, VR::LO, "12345"),
        ]);
        let options = DeidOptions {
            pseudonym: Some("SUBJECT-01".to_string()),
            ..Default::default()
        };
        let (anonymized, _) = run(&original, &options, &mut UidMap::default());
        assert_eq!(string(&anonymized, tags::PATIENT_NAME).as_deref(), Some("SUBJECT-01"));
        assert_eq!(string(&anonymized, tags::PATIENT_ID).as_deref(), Some("SUBJECT-01"));
    }

    #[test]
    fn dates_are_shifted_by_the_offset() {
        assert_eq!(shift_date("20240301", -1).as_deref(), Some("20240229"));
        assert_eq!(shift_date("20230301", -1).as_deref(), Some("20230228"));
        assert_eq!(shift_date("20000101", 366).as_deref(), Some("20010101"));
        assert_eq!(shift_date("20240230", 1), None);
        assert_eq!(shift_date("2024.03.01", 1), None);
        assert_eq!(shift_date("00000101", -1), None);
        assert_eq!(
            shift_date_time("20240301120000.5+0100", -1).as_deref(),
            Some("20240229120000.5+0100")
        );
        assert_eq!(shift_date_time("2024", -1), None);

        let original = dataset(vec![
            element(tags::STUDY_DATE, VR::DA, "20240301"),
            element(tags::STUDY_TIME, VR::TM, "120000"),
            element(tags::ACQUISITION_DATE_TIME, VR::DT, "20240301120000+0100"),
            element(tags::INSTANCE_CREATION_DATE, VR::DA, "2024.03.01"),
            DataElement::new(
                tags::CALIBRATION_DATE,
                VR::DA,
                PrimitiveValue::Strs(["20240301".to_string(), "20240310".to_string()].into_iter().collect()),
            ),
        ]);
        let options = DeidOptions {
            dates: DateMode::Shift(-1),
            ..Default::default()
        };
        let (anonymized, _) = run(&original, &options, &mut UidMap::default());
        assert_eq!(string(&anonymized, tags::STUDY_DATE).as_deref(), Some("20240229"));
        assert_eq!(string(&anonymized, tags::STUDY_TIME).as_deref(), Some("120000"));
        assert_eq!(
            string(&anonymized, tags::ACQUISITION_DATE_TIME).as_deref(),
            Some("20240229120000+0100")
        );
        assert_eq!(string(&anonymized, tags::INSTANCE_CREATION_DATE).as_deref(), Some(DUMMY_DA));
        assert_eq!(strings(&anonymized, tags::CALIBRATION_DATE).unwrap(), ["20240229", "20240309"]);

        let full = DeidOptions {
            dates: DateMode::Full,
            ..Default::default()
        };
        let (anonymized, _) = run(&original, &full, &mut UidMap::default());
        assert_eq!(string(&anonymized, tags::STUDY_DATE).as_deref(), Some("20240301"));
        assert_eq!(
            string(&anonymized, tags::LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED).as_deref(),
            Some("UNMODIFIED")
        );
    }

    #[test]
    fn clean_descriptors_keeps_descriptions_and_lists_them_for_review() {
        let original = dataset(vec![
            element(tags::STUDY_DESCRIPTION, VR::LO, "CT Thorax"),
            sequence(
                tags::REFERENCED_SERIES_SEQUENCE,
                vec![vec![element(tags::SERIES_DESCRIPTION, VR::LO, "Axial")]],
            ),
        ]);
        let options = DeidOptions {
            clean_descriptors: true,
            ..Default::default()
        };
        let (anonymized, review) = run(&original, &options, &mut UidMap::default());
        assert_eq!(string(&anonymized, tags::STUDY_DESCRIPTION).as_deref(), Some("CT Thorax"));
        assert_eq!(review, BTreeSet::from([tags::STUDY_DESCRIPTION, tags::SERIES_DESCRIPTION]));
    }

    #[test]
    fn tail_filter_removes_private_and_signature_elements_after_pixel_data() {
        let header = dataset(vec![element(tags::PATIENT_NAME, VR::PN, "")]);
        let mut full = header.clone();
        let pixels = DataElement::new(tags::PIXEL_DATA, VR::OW, PrimitiveValue::from(vec![1u8, 2, 3, 4]));
        full.put(pixels.clone());
        full.put(element(Tag(0x7FE1, 0x0010), VR::LO, "GEMS_Ultrasound_MovieGroup_001"));
        full.put(element(Tag(0x7FE1, 0x1001), VR::LO, "movie"));
        full.put(sequence(
            tags::DIGITAL_SIGNATURES_SEQUENCE,
            vec![vec![element(tags::DIGITAL_SIGNATURE_UID, VR::UI, "1.2")]],
        ));
        full.put(DataElement::new(
            tags::DATA_SET_TRAILING_PADDING,
            VR::OB,
            PrimitiveValue::from(vec![0u8; 4]),
        ));

        let unfiltered = crate::dicom::with_pixel_data_of(&header, &full, None);
        assert_eq!(unfiltered.iter().count(), full.iter().count());

        let filter = TailFilter {
            options: DeidOptions::default(),
            uids: HashMap::new(),
        };
        let filtered = crate::dicom::with_pixel_data_of(&header, &full, Some(&filter));
        let tags: Vec<Tag> = filtered
            .iter()
            .map(|elem| elem.tag())
            .filter(|tag| *tag >= tags::PIXEL_DATA)
            .collect();
        assert_eq!(tags, [tags::PIXEL_DATA]);
        assert_eq!(filtered.element(tags::PIXEL_DATA).unwrap(), &pixels);
    }

    #[test]
    fn anonymize_files_yields_one_command_with_the_changed_elements_only() {
        let data = DicomData::from_datasets(
            true,
            vec![
                (
                    "a.dcm",
                    dataset(vec![
                        element(tags::PATIENT_NAME, VR::PN, "Doe^John"),
                        element(tags::ROWS, VR::US, "2"),
                    ]),
                ),
                ("b.dcm", dataset(vec![element(tags::ROWS, VR::US, "2")])),
            ],
        );
        let mut uids = UidMap::default();
        let result = anonymize_files(&data, &["a.dcm".to_string()], &DeidOptions::default(), &mut uids);
        assert_eq!(result.files, 1);
        assert_eq!(result.new_uids, 1);
        let changed: Vec<Tag> = result.cmd.changes.iter().map(|change| change.tag).collect();
        assert_eq!(
            changed,
            [
                tags::SOP_INSTANCE_UID,
                tags::PATIENT_NAME,
                tags::PATIENT_IDENTITY_REMOVED,
                tags::DEIDENTIFICATION_METHOD,
                tags::DEIDENTIFICATION_METHOD_CODE_SEQUENCE,
                tags::LONGITUDINAL_TEMPORAL_INFORMATION_MODIFIED,
            ]
        );
        assert!(result.cmd.changes.iter().all(|change| change.filename == "a.dcm"));
        assert_eq!(result.cmd.file_changes.len(), 1);
        assert!(result.cmd.file_changes[0].new_tail_filter.is_some());
    }
}
