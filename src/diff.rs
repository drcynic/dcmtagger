use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use dicom_core::header::Header;
use dicom_core::{DicomValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::meta::FileMetaTable;
use dicom_object::{FileDicomObject, InMemDicomObject};

use crate::dicom::{self, ElementPath, SeqStep, TagElement};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Changed,
    Added,
    Removed,
}

impl DiffKind {
    fn of<T>(old: &Option<T>, new: &Option<T>) -> DiffKind {
        match (old, new) {
            (None, _) => DiffKind::Added,
            (_, None) => DiffKind::Removed,
            _ => DiffKind::Changed,
        }
    }

    pub fn marker(self) -> char {
        match self {
            DiffKind::Changed => '~',
            DiffKind::Added => '+',
            DiffKind::Removed => '-',
        }
    }
}

/// One element that differs from the saved state; values are display texts (`None` if absent).
#[derive(Debug, Clone, PartialEq)]
pub struct ElementDiff {
    pub path: ElementPath,
    pub kind: DiffKind,
    pub old: Option<String>,
    pub new: Option<String>,
}

impl ElementDiff {
    pub fn label(&self) -> String {
        element_label(&self.path.parents, self.path.tag)
    }
}

/// A changed field of the file meta group (0002).
#[derive(Debug, Clone, PartialEq)]
pub struct MetaDiff {
    pub tag: Tag,
    pub old: Option<String>,
    pub new: Option<String>,
}

impl MetaDiff {
    pub fn kind(&self) -> DiffKind {
        DiffKind::of(&self.old, &self.new)
    }

    pub fn label(&self) -> String {
        format!("meta {} {}", self.tag, dicom::tag_keyword(self.tag))
    }
}

/// Differences of one file from its state at load or last save.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileDiff {
    pub elements: Vec<ElementDiff>,
    pub meta: Vec<MetaDiff>,
    /// The elements after PixelData are filtered (anonymized) on save; they are not in memory.
    pub tail_filtered: bool,
    pub no_saved_state: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
}

impl Counts {
    pub fn add(&mut self, kind: DiffKind) {
        match kind {
            DiffKind::Changed => self.changed += 1,
            DiffKind::Added => self.added += 1,
            DiffKind::Removed => self.removed += 1,
        }
    }

    pub fn merge(&mut self, other: Counts) {
        self.changed += other.changed;
        self.added += other.added;
        self.removed += other.removed;
    }

    /// E.g. `3 changed · 1 added`; `no changes` if all are zero.
    pub fn text(&self) -> String {
        let parts: Vec<String> = [(self.changed, "changed"), (self.added, "added"), (self.removed, "removed")]
            .into_iter()
            .filter(|&(count, _)| count > 0)
            .map(|(count, label)| format!("{count} {label}"))
            .collect();
        if parts.is_empty() {
            "no changes".to_string()
        } else {
            parts.join(" · ")
        }
    }

    /// The kind if all counted entries have the same one.
    pub fn single_kind(&self) -> Option<DiffKind> {
        match (self.changed > 0, self.added > 0, self.removed > 0) {
            (_, false, false) => Some(DiffKind::Changed),
            (false, true, false) => Some(DiffKind::Added),
            (false, false, true) => Some(DiffKind::Removed),
            _ => None,
        }
    }
}

impl FileDiff {
    pub fn no_saved_state() -> FileDiff {
        FileDiff {
            no_saved_state: true,
            ..Default::default()
        }
    }

    /// Element and meta differences by kind (the tail is not counted).
    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for kind in self
            .elements
            .iter()
            .map(|diff| diff.kind)
            .chain(self.meta.iter().map(MetaDiff::kind))
        {
            counts.add(kind);
        }
        counts
    }
}

/// Tail filters are shared `Arc`s; a file has the saved one again only after undo.
pub fn same_tail<T>(a: Option<&Arc<T>>, b: Option<&Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// Differences of `current` from `saved`. Elements are compared with `dicom::same_element`, so padding-only changes are
/// not listed. Sequences with the same number of items are compared item by item; otherwise, or if only the sequence
/// itself differs (e.g. its length encoding), the whole sequence is one entry.
pub fn diff_file(
    file: &str,
    saved: &FileDicomObject<InMemDicomObject>,
    current: &FileDicomObject<InMemDicomObject>,
    tail_filtered: bool,
) -> FileDiff {
    let filename: Arc<str> = Arc::from(file);
    let mut elements = Vec::new();
    diff_objects(&filename, saved, current, &mut Vec::new(), &mut elements);
    FileDiff {
        elements,
        meta: diff_meta(saved.meta(), current.meta()),
        tail_filtered,
        no_saved_state: false,
    }
}

fn diff_objects(
    filename: &Arc<str>,
    saved: &InMemDicomObject,
    current: &InMemDicomObject,
    parents: &mut Vec<SeqStep>,
    out: &mut Vec<ElementDiff>,
) {
    let mut old_iter = saved.iter().peekable();
    let mut new_iter = current.iter().peekable();
    loop {
        let (old, new) = match (old_iter.peek(), new_iter.peek()) {
            (None, None) => break,
            (Some(old), Some(new)) if old.tag() == new.tag() => (old_iter.next(), new_iter.next()),
            (Some(old), Some(new)) if old.tag() < new.tag() => (old_iter.next(), None),
            (Some(_), None) => (old_iter.next(), None),
            (_, Some(_)) => (None, new_iter.next()),
        };
        match (old, new) {
            (Some(old), Some(new)) => diff_pair(filename, old, new, parents, out),
            (old, new) => {
                if let Some(elem) = old.or(new) {
                    out.push(entry(filename, parents, elem.tag(), old, new));
                }
            }
        }
    }
}

fn diff_pair(filename: &Arc<str>, old: &TagElement, new: &TagElement, parents: &mut Vec<SeqStep>, out: &mut Vec<ElementDiff>) {
    if dicom::same_element(old, new) {
        return;
    }
    let before = out.len();
    if let (DicomValue::Sequence(old_seq), DicomValue::Sequence(new_seq)) = (old.value(), new.value())
        && old_seq.items().len() == new_seq.items().len()
    {
        for (item, (old_item, new_item)) in old_seq.items().iter().zip(new_seq.items()).enumerate() {
            parents.push(SeqStep { tag: old.tag(), item });
            diff_objects(filename, old_item, new_item, parents, out);
            parents.pop();
        }
    }
    if out.len() == before {
        out.push(entry(filename, parents, old.tag(), Some(old), Some(new)));
    }
}

fn entry(filename: &Arc<str>, parents: &[SeqStep], tag: Tag, old: Option<&TagElement>, new: Option<&TagElement>) -> ElementDiff {
    let (old, new) = (old.map(value_text), new.map(value_text));
    ElementDiff {
        path: ElementPath {
            filename: filename.clone(),
            parents: parents.to_vec(),
            tag,
        },
        kind: DiffKind::of(&old, &new),
        old,
        new,
    }
}

/// E.g. `(0010,0010) PatientName`, nested `(0040,0275)[1] › (0040,0009) ScheduledProcedureStepID`.
pub fn element_label(parents: &[SeqStep], tag: Tag) -> String {
    let mut label = String::new();
    for step in parents {
        label += &format!("{}[{}] › ", step.tag, step.item + 1);
    }
    label += &tag.to_string();
    let keyword = dicom::tag_keyword(tag);
    if keyword != tag.to_string() {
        label += " ";
        label += &keyword;
    }
    label
}

const BINARY_VRS: [VR; 7] = [VR::OB, VR::OW, VR::OF, VR::OD, VR::OL, VR::OV, VR::UN];
const TEXT_VRS: [VR; 15] = [
    VR::AE,
    VR::AS,
    VR::CS,
    VR::DA,
    VR::DT,
    VR::LO,
    VR::LT,
    VR::PN,
    VR::SH,
    VR::ST,
    VR::TM,
    VR::UC,
    VR::UI,
    VR::UR,
    VR::UT,
];

/// Full value for display: text VRs quoted without trailing padding, binary values as a hex preview with their size,
/// sequences as their item count. Large binary values are never copied whole.
pub fn value_text(elem: &TagElement) -> String {
    match elem.value() {
        DicomValue::Sequence(seq) => count_text(seq.items().len(), "item", "items"),
        DicomValue::PixelSequence(seq) => format!("pixel data, {}", count_text(seq.fragments().len(), "fragment", "fragments")),
        DicomValue::Primitive(value) if BINARY_VRS.contains(&elem.vr()) => {
            format!("{} ({} bytes)", dicom::get_value_string(elem), value.calculate_byte_len())
        }
        DicomValue::Primitive(value) => {
            let text = value.to_str();
            let text = text.trim_end_matches([' ', '\0']);
            if TEXT_VRS.contains(&elem.vr()) {
                format!("\"{text}\"")
            } else if text.is_empty() {
                "(empty)".to_string()
            } else {
                text.to_string()
            }
        }
    }
}

fn count_text(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn diff_meta(old: &FileMetaTable, new: &FileMetaTable) -> Vec<MetaDiff> {
    let text = |value: &str| Some(value.trim_end_matches([' ', '\0']).to_string());
    let optional = |value: &Option<String>| value.as_deref().and_then(text);
    let fields = |meta: &FileMetaTable| -> [(Tag, Option<String>); 11] {
        [
            (
                tags::FILE_META_INFORMATION_VERSION,
                Some(format!("{:02X} {:02X}", meta.information_version[0], meta.information_version[1])),
            ),
            (tags::MEDIA_STORAGE_SOP_CLASS_UID, text(&meta.media_storage_sop_class_uid)),
            (tags::MEDIA_STORAGE_SOP_INSTANCE_UID, text(&meta.media_storage_sop_instance_uid)),
            (tags::TRANSFER_SYNTAX_UID, text(&meta.transfer_syntax)),
            (tags::IMPLEMENTATION_CLASS_UID, text(&meta.implementation_class_uid)),
            (tags::IMPLEMENTATION_VERSION_NAME, optional(&meta.implementation_version_name)),
            (
                tags::SOURCE_APPLICATION_ENTITY_TITLE,
                optional(&meta.source_application_entity_title),
            ),
            (
                tags::SENDING_APPLICATION_ENTITY_TITLE,
                optional(&meta.sending_application_entity_title),
            ),
            (
                tags::RECEIVING_APPLICATION_ENTITY_TITLE,
                optional(&meta.receiving_application_entity_title),
            ),
            (
                tags::PRIVATE_INFORMATION_CREATOR_UID,
                optional(&meta.private_information_creator_uid),
            ),
            (
                tags::PRIVATE_INFORMATION,
                meta.private_information.as_ref().map(|bytes| format!("{} bytes", bytes.len())),
            ),
        ]
    };
    if old == new {
        return Vec::new();
    }
    fields(old)
        .into_iter()
        .zip(fields(new))
        .filter(|((_, old), (_, new))| old != new)
        .map(|((tag, old), (_, new))| MetaDiff { tag, old, new })
        .collect()
}

/// Identifies the same change position in different files, ordered like the elements in a file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupKey {
    Meta(Tag),
    /// The sequence steps (tag, item) followed by `(tag, usize::MAX)` of the element itself.
    Element(Vec<(Tag, usize)>),
    Tail,
}

impl GroupKey {
    fn element(path: &ElementPath) -> GroupKey {
        let mut steps: Vec<(Tag, usize)> = path.parents.iter().map(|step| (step.tag, step.item)).collect();
        steps.push((path.tag, usize::MAX));
        GroupKey::Element(steps)
    }
}

/// An entry of a `FileDiff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Member {
    Element(usize),
    Meta(usize),
    Tail,
}

/// Old and new value of an entry, `None` where absent.
pub fn member_values(diff: &FileDiff, member: Member) -> (Option<&str>, Option<&str>) {
    match member {
        Member::Element(index) => (diff.elements[index].old.as_deref(), diff.elements[index].new.as_deref()),
        Member::Meta(index) => (diff.meta[index].old.as_deref(), diff.meta[index].new.as_deref()),
        Member::Tail => (None, None),
    }
}

pub fn member_kind(diff: &FileDiff, member: Member) -> DiffKind {
    match member {
        Member::Element(index) => diff.elements[index].kind,
        Member::Meta(index) => diff.meta[index].kind(),
        Member::Tail => DiffKind::Changed,
    }
}

pub fn member_label(diff: &FileDiff, member: Member) -> String {
    match member {
        Member::Element(index) => diff.elements[index].label(),
        Member::Meta(index) => diff.meta[index].label(),
        Member::Tail => TAIL_LABEL.to_string(),
    }
}

pub const TAIL_LABEL: &str = "elements after PixelData";
pub const TAIL_TEXT: &str = "anonymized on save (not shown)";

/// The entries of a file in display order: meta, elements, tail.
pub fn members(diff: &FileDiff) -> impl Iterator<Item = Member> + '_ {
    (0..diff.meta.len())
        .map(Member::Meta)
        .chain((0..diff.elements.len()).map(Member::Element))
        .chain(diff.tail_filtered.then_some(Member::Tail))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValuePair {
    pub old: Option<String>,
    pub new: Option<String>,
    pub count: usize,
}

const MAX_PAIRS: usize = 5;

/// All files with a change at the same position (tag path, meta field or tail).
#[derive(Debug, Clone)]
pub struct TagGroup {
    pub key: GroupKey,
    pub label: String,
    /// File index and entry, in file order.
    pub members: Vec<(usize, Member)>,
    pub kinds: Counts,
    /// The most frequent distinct `old → new` pairs, most frequent first.
    pub pairs: Vec<ValuePair>,
    pub distinct_pairs: usize,
}

/// Groups the entries of all computed diffs (indexed like the files) by position.
pub fn group_by_tag(diffs: &[Option<FileDiff>]) -> Vec<TagGroup> {
    type PairCounts<'d> = HashMap<(Option<&'d str>, Option<&'d str>), usize>;
    let mut groups: BTreeMap<GroupKey, (TagGroup, PairCounts)> = BTreeMap::new();
    for (file_index, diff) in diffs.iter().enumerate() {
        let Some(diff) = diff else { continue };
        for member in members(diff) {
            let key = match member {
                Member::Element(index) => GroupKey::element(&diff.elements[index].path),
                Member::Meta(index) => GroupKey::Meta(diff.meta[index].tag),
                Member::Tail => GroupKey::Tail,
            };
            let (group, pairs) = groups.entry(key).or_insert_with_key(|key| {
                let group = TagGroup {
                    key: key.clone(),
                    label: member_label(diff, member),
                    members: Vec::new(),
                    kinds: Counts::default(),
                    pairs: Vec::new(),
                    distinct_pairs: 0,
                };
                (group, HashMap::new())
            });
            group.members.push((file_index, member));
            group.kinds.add(member_kind(diff, member));
            if member != Member::Tail {
                *pairs.entry(member_values(diff, member)).or_default() += 1;
            }
        }
    }
    groups
        .into_values()
        .map(|(mut group, pairs)| {
            group.distinct_pairs = pairs.len();
            let mut pairs: Vec<_> = pairs.into_iter().collect();
            pairs.sort_unstable_by(|(a, a_count), (b, b_count)| b_count.cmp(a_count).then_with(|| a.cmp(b)));
            group.pairs = pairs
                .into_iter()
                .take(MAX_PAIRS)
                .map(|((old, new), count)| ValuePair {
                    old: old.map(str::to_string),
                    new: new.map(str::to_string),
                    count,
                })
                .collect();
            group
        })
        .collect()
}

/// E.g. `"A" → "B"`, `+ "B"` (added) or `- "A"` (removed).
pub fn change_text(old: Option<&str>, new: Option<&str>) -> String {
    match (old, new) {
        (Some(old), Some(new)) => format!("{old} → {new}"),
        (None, Some(new)) => new.to_string(),
        (Some(old), None) => old.to_string(),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dicom::DicomData;
    use dicom_core::value::DataSetSequence;
    use dicom_core::{DataElement, Length, PrimitiveValue};

    fn text(tag: Tag, vr: VR, value: &str) -> TagElement {
        DataElement::new(tag, vr, PrimitiveValue::from(value))
    }

    fn dataset(elements: Vec<TagElement>) -> FileDicomObject<InMemDicomObject> {
        DicomData::test_dataset(elements)
    }

    fn sequence(tag: Tag, items: Vec<Vec<TagElement>>, length: Length) -> TagElement {
        let items: Vec<InMemDicomObject> = items.into_iter().map(InMemDicomObject::from_element_iter).collect();
        DataElement::new(tag, VR::SQ, DataSetSequence::new(items, length))
    }

    fn base() -> Vec<TagElement> {
        vec![
            text(tags::PATIENT_NAME, VR::PN, "DOE^JOHN"),
            text(tags::PATIENT_ID, VR::LO, "1"),
            text(tags::INSTANCE_NUMBER, VR::IS, "3"),
        ]
    }

    #[test]
    fn changed_added_and_removed_top_level_elements() {
        let saved = dataset(base());
        let mut current = saved.clone();
        current.put(text(tags::INSTANCE_NUMBER, VR::IS, "4"));
        current.put(text(tags::SERIES_DESCRIPTION, VR::LO, "Axial"));
        current.remove_element(tags::PATIENT_ID);

        let diff = diff_file("a", &saved, &current, false);

        let summary: Vec<(Tag, DiffKind, Option<&str>, Option<&str>)> = diff
            .elements
            .iter()
            .map(|e| (e.path.tag, e.kind, e.old.as_deref(), e.new.as_deref()))
            .collect();
        assert_eq!(
            summary,
            [
                (tags::SERIES_DESCRIPTION, DiffKind::Added, None, Some("\"Axial\"")),
                (tags::PATIENT_ID, DiffKind::Removed, Some("\"1\""), None),
                (tags::INSTANCE_NUMBER, DiffKind::Changed, Some("3"), Some("4")),
            ]
        );
        assert_eq!(&*diff.elements[0].path.filename, "a");
        assert!(diff.meta.is_empty());
        assert_eq!(
            diff.counts(),
            Counts {
                changed: 1,
                added: 1,
                removed: 1
            }
        );
        assert_eq!(diff.counts().text(), "1 changed · 1 added · 1 removed");
    }

    #[test]
    fn padding_only_change_is_no_difference() {
        let saved = dataset(base());
        let mut current = saved.clone();
        current.put(text(tags::PATIENT_ID, VR::LO, "1 "));
        assert_eq!(diff_file("a", &saved, &current, false), FileDiff::default());
    }

    #[test]
    fn undefined_length_sequence_equal_to_itself_is_no_difference() {
        let mut elements = base();
        elements.push(sequence(
            tags::REQUEST_ATTRIBUTES_SEQUENCE,
            vec![vec![text(tags::ACCESSION_NUMBER, VR::SH, "A1")]],
            Length::UNDEFINED,
        ));
        let saved = dataset(elements);
        let current = saved.clone();
        assert!(diff_file("a", &saved, &current, false).elements.is_empty());
    }

    #[test]
    fn nested_change_has_the_item_in_its_path() {
        let items = |second: &str| {
            vec![
                vec![text(tags::SCHEDULED_PROCEDURE_STEP_ID, VR::SH, "S1")],
                vec![text(tags::SCHEDULED_PROCEDURE_STEP_ID, VR::SH, second)],
            ]
        };
        let mut elements = base();
        elements.push(sequence(tags::REQUEST_ATTRIBUTES_SEQUENCE, items("S2"), Length::UNDEFINED));
        let saved = dataset(elements);
        let mut current = saved.clone();
        current.put(sequence(tags::REQUEST_ATTRIBUTES_SEQUENCE, items("S9"), Length::UNDEFINED));

        let diff = diff_file("a", &saved, &current, false);

        assert_eq!(diff.elements.len(), 1, "{diff:?}");
        let entry = &diff.elements[0];
        assert_eq!(
            entry.path.parents,
            [SeqStep {
                tag: tags::REQUEST_ATTRIBUTES_SEQUENCE,
                item: 1
            }]
        );
        assert_eq!(entry.path.tag, tags::SCHEDULED_PROCEDURE_STEP_ID);
        assert_eq!((entry.old.as_deref(), entry.new.as_deref()), (Some("\"S2\""), Some("\"S9\"")));
        assert_eq!(entry.label(), "(0040,0275)[2] › (0040,0009) ScheduledProcedureStepID");
    }

    #[test]
    fn item_count_change_is_one_entry_for_the_whole_sequence() {
        let item = vec![text(tags::ACCESSION_NUMBER, VR::SH, "A1")];
        let mut elements = base();
        elements.push(sequence(
            tags::REQUEST_ATTRIBUTES_SEQUENCE,
            vec![item.clone(), item.clone(), item.clone()],
            Length::UNDEFINED,
        ));
        let saved = dataset(elements);
        let mut current = saved.clone();
        current.put(sequence(
            tags::REQUEST_ATTRIBUTES_SEQUENCE,
            vec![item.clone(), item],
            Length::UNDEFINED,
        ));

        let diff = diff_file("a", &saved, &current, false);

        assert_eq!(diff.elements.len(), 1);
        let entry = &diff.elements[0];
        assert!(entry.path.parents.is_empty());
        assert_eq!(entry.kind, DiffKind::Changed);
        assert_eq!((entry.old.as_deref(), entry.new.as_deref()), (Some("3 items"), Some("2 items")));
    }

    #[test]
    fn meta_change_is_listed() {
        let saved = dataset(base());
        let mut current = saved.clone();
        current.meta_mut().media_storage_sop_instance_uid = "2.25.1".to_string();
        current.meta_mut().source_application_entity_title = Some("SRC".to_string());

        let diff = diff_file("a", &saved, &current, false);

        assert!(diff.elements.is_empty());
        let meta: Vec<(Tag, DiffKind)> = diff.meta.iter().map(|m| (m.tag, m.kind())).collect();
        assert_eq!(
            meta,
            [
                (tags::MEDIA_STORAGE_SOP_INSTANCE_UID, DiffKind::Changed),
                (tags::SOURCE_APPLICATION_ENTITY_TITLE, DiffKind::Added)
            ]
        );
        assert_eq!(diff.meta[0].new.as_deref(), Some("2.25.1"));
        assert_eq!(diff.meta[0].label(), "meta (0002,0003) MediaStorageSOPInstanceUID");
    }

    #[test]
    fn tail_filter_flag_and_same_tail() {
        let saved = dataset(base());
        assert!(diff_file("a", &saved, &saved, true).tail_filtered);
        let (a, b) = (Arc::new(1), Arc::new(1));
        assert!(same_tail::<i32>(None, None));
        assert!(same_tail(Some(&a), Some(&a.clone())));
        assert!(!same_tail(Some(&a), Some(&b)));
        assert!(!same_tail(Some(&a), None));
    }

    #[test]
    fn large_binary_values_are_shown_as_preview_and_size() {
        let elem = DataElement::new(Tag(0x0009, 0x1010), VR::OB, PrimitiveValue::from(vec![0xABu8; 10_000]));
        let value = value_text(&elem);
        assert!(value.ends_with("(10000 bytes)"), "{value}");
        assert!(value.len() < 200, "{value}");
    }

    #[test]
    fn group_by_tag_counts_files_and_distinct_pairs() {
        let saved = dataset(base());
        let renamed = |name: &str| {
            let mut current = saved.clone();
            current.put(text(tags::PATIENT_NAME, VR::PN, name));
            current
        };
        let mut with_added = renamed("ANON");
        with_added.put(text(tags::SERIES_DESCRIPTION, VR::LO, "Axial"));
        let diffs = vec![
            Some(diff_file("a", &saved, &renamed("ANON"), false)),
            None,
            Some(diff_file("c", &saved, &with_added, true)),
            Some(diff_file("d", &saved, &renamed("OTHER"), false)),
        ];

        let groups = group_by_tag(&diffs);

        let keys: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(keys, ["(0008,103E) SeriesDescription", "(0010,0010) PatientName", TAIL_LABEL]);
        let names = &groups[1];
        assert_eq!(
            names.members,
            [(0, Member::Element(0)), (2, Member::Element(1)), (3, Member::Element(0))]
        );
        assert_eq!(names.distinct_pairs, 2);
        assert_eq!(
            names.pairs[0],
            ValuePair {
                old: Some("\"DOE^JOHN\"".to_string()),
                new: Some("\"ANON\"".to_string()),
                count: 2
            }
        );
        assert_eq!(groups[0].kinds.single_kind(), Some(DiffKind::Added));
        assert_eq!(groups[2].members, [(2, Member::Tail)]);
    }
}
