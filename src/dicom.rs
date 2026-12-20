use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

use anyhow::{Context, Result, bail};
use dicom_core::header::Header;
use dicom_core::{Length, Tag};
use dicom_object::{FileDicomObject, InMemDicomObject};

use crate::tree_widget;

pub type TagElement = dicom_core::DataElement<InMemDicomObject, Vec<u8>>;

#[derive(Debug)]
pub struct TagSource {
    pub tag: Tag,
    pub filename: String,
}

#[derive(Debug, Default)]
pub struct DicomData {
    root_path: PathBuf,
    root_is_dir: bool,
    datasets_by_filename: BTreeMap<String, FileDicomObject<InMemDicomObject>>,
    num_values_and_max_length_by_tag: HashMap<Tag, TagStats>,
    skipped_files: Vec<SkippedFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkipReason {
    NotDicom,
    InvalidDicom,
    Unreadable,
    NonUtf8Name,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SkipReason::NotDicom => "not DICOM",
            SkipReason::InvalidDicom => "invalid DICOM",
            SkipReason::Unreadable => "unreadable",
            SkipReason::NonUtf8Name => "non-UTF-8 name",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SkippedFile {
    name: String,
    reason: SkipReason,
}

const MAX_LISTED_SKIPPED_FILES: usize = 3;

impl DicomData {
    pub fn new(path: &Path, skip_pixel_data: bool) -> Result<Self> {
        let mut datasets_by_filename = BTreeMap::new();
        let mut skipped_files = Vec::new();
        let root_is_dir = path.is_dir();

        if root_is_dir {
            let mut dir_entries = fs::read_dir(path)
                .and_then(|entries| entries.map(|res| res.map(|e| e.path())).collect::<Result<Vec<_>, io::Error>>())
                .with_context(|| format!("failed to read directory {}", path.display()))?;
            dir_entries.sort();

            for entry_path in &dir_entries {
                if entry_path.is_dir() {
                    continue;
                }

                match read_dataset(entry_path, skip_pixel_data) {
                    Ok((filename, dataset)) => {
                        datasets_by_filename.insert(filename, dataset);
                    }
                    Err(_) => skipped_files.push(SkippedFile {
                        name: display_filename(entry_path),
                        reason: skip_reason(entry_path),
                    }),
                }
            }

            if datasets_by_filename.is_empty() {
                bail!("no valid DICOM file found in directory {}", path.display());
            }
        } else {
            let (filename, dataset) =
                read_dataset(path, skip_pixel_data).with_context(|| format!("failed to read DICOM file {}", path.display()))?;
            datasets_by_filename.insert(filename, dataset);
        }

        let num_values_and_max_length_by_tag = num_distinct_values_and_max_length_by_tag(&datasets_by_filename);

        Ok(Self {
            root_path: PathBuf::from(path),
            root_is_dir,
            datasets_by_filename,
            num_values_and_max_length_by_tag,
            skipped_files,
        })
    }

    pub fn skipped_files_message(&self) -> Option<String> {
        if self.skipped_files.is_empty() {
            return None;
        }
        let first_reason = self.skipped_files[0].reason;
        let common_reason = self.skipped_files.iter().all(|f| f.reason == first_reason).then_some(first_reason);
        let mut listed = self
            .skipped_files
            .iter()
            .take(MAX_LISTED_SKIPPED_FILES)
            .map(|f| match common_reason {
                Some(_) => f.name.clone(),
                None => format!("{} ({})", f.name, f.reason),
            })
            .collect::<Vec<_>>()
            .join(", ");
        if self.skipped_files.len() > MAX_LISTED_SKIPPED_FILES {
            listed.push_str(", ...");
        }
        let count = self.skipped_files.len();
        let plural = if count == 1 { "" } else { "s" };
        let common_reason_text = common_reason.map(|reason| format!(" ({reason})")).unwrap_or_default();
        Some(format!("Skipped {count} file{plural}{common_reason_text}: {listed}"))
    }

    pub fn num_files(&self) -> usize {
        self.datasets_by_filename.len()
    }

    pub fn dicom_obj_and_path_for_filename(&self, filename: &str) -> (Option<&FileDicomObject<InMemDicomObject>>, PathBuf) {
        let path = if self.root_is_dir {
            self.root_path.join(filename)
        } else {
            self.root_path.clone()
        };
        (self.datasets_by_filename.get(filename), path)
    }

    pub fn dicom_obj_for_source(&self, source: &TagSource) -> Option<&FileDicomObject<InMemDicomObject>> {
        self.datasets_by_filename.get(&source.filename)
    }

    pub fn dicom_obj_for_source_mut(&mut self, source: &TagSource) -> Option<&mut FileDicomObject<InMemDicomObject>> {
        self.datasets_by_filename.get_mut(&source.filename)
    }

    pub fn tree_sorted_by_filename(&self) -> tree_widget::TreeWidget {
        let mut tree_widget = tree_widget::TreeWidget::new(self.root_path.display().to_string());

        if self.root_is_dir {
            for (filename, dataset) in &self.datasets_by_filename {
                let parent_id = tree_widget.add_child(filename, tree_widget.root_id, None);
                read_data_into_tree(&mut tree_widget, filename, dataset, parent_id);
            }
        } else if let Some((filename, dataset)) = self.datasets_by_filename.first_key_value() {
            let parent_id = tree_widget.root_id;
            read_data_into_tree(&mut tree_widget, filename, dataset, parent_id);
        }

        tree_widget
    }

    pub fn has_tag_sorted_layout(&self) -> bool {
        self.datasets_by_filename.len() > 1 || self.datasets_by_filename.values().any(is_multi_frame)
    }

    /// Must be called after every write of an element with `tag`, so that the tag-sorted layout stays in sync.
    pub fn recompute_stats_for(&mut self, tag: Tag) {
        match num_distinct_values_and_max_length_for(&self.datasets_by_filename, tag) {
            Some(stats) => self.num_values_and_max_length_by_tag.insert(tag, stats),
            None => self.num_values_and_max_length_by_tag.remove(&tag),
        };
    }

    /// Updates the texts of the top-level element nodes of `source` (in the tag-sorted layout all element nodes of its
    /// tag, whose field width depends on the other files, and their tag header) to what a rebuild of the tree would
    /// produce, without invalidating node ids. Does not add or remove nodes, even if the number of distinct values changed.
    pub fn refresh_nodes_for(&self, tree_widget: &mut tree_widget::TreeWidget, source: &TagSource, tag_sorted: bool) {
        let tag_sorted = tag_sorted && self.has_tag_sorted_layout();
        let max_length = self
            .num_values_and_max_length_by_tag
            .get(&source.tag)
            .and_then(|&(_, max_length)| max_length);
        let header_text = self
            .datasets_by_filename
            .values()
            .find_map(|dataset| dataset.element(source.tag).ok())
            .map(|first_elem| tag_sorted_header_text(first_elem, max_length));

        let matching_ids: Vec<_> = tree_widget
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.source
                    .as_ref()
                    .is_some_and(|s| s.tag == source.tag && (tag_sorted || s.filename == source.filename))
            })
            .map(|(id, _)| id)
            .filter(|&id| !tree_widget.has_ancestor_with_source(id))
            .collect();
        for id in matching_ids {
            let Some(node_source) = tree_widget.nodes[id].source.as_ref() else {
                continue;
            };
            let Some(elem) = self
                .dicom_obj_for_source(node_source)
                .and_then(|dataset| dataset.element(node_source.tag).ok())
            else {
                continue;
            };
            let element_text = if tag_sorted {
                tag_sorted_element_text(elem, &node_source.filename, max_length)
            } else {
                element_text(elem, node_source.tag)
            };
            let node = &mut tree_widget.nodes[id];
            node.text = element_text;
            if tag_sorted
                && let Some(parent_id) = node.parent_id
                && let Some(header_text) = &header_text
            {
                tree_widget.nodes[parent_id].text.clone_from(header_text);
            }
        }
    }

    pub fn tree_sorted_by_tag(&self, min_diff: usize) -> tree_widget::TreeWidget {
        if !self.has_tag_sorted_layout() {
            return self.tree_sorted_by_filename();
        }

        let mut tree_widget = tree_widget::TreeWidget::new(self.root_path.display().to_string());
        let root_id = tree_widget.root_id;

        //
        let mut group_nodes_by_tag_group: BTreeMap<u16, slotmap::DefaultKey> = BTreeMap::new();
        let mut tag_nodes_id_by_tag: BTreeMap<Tag, slotmap::DefaultKey> = BTreeMap::new();

        for (filename, dataset) in &self.datasets_by_filename {
            for elem in dataset.iter() {
                let tag = elem.header().tag;
                let Some(&(num_values, max_length)) = self.num_values_and_max_length_by_tag.get(&tag) else {
                    continue;
                };
                if num_values <= min_diff {
                    continue; // no diff -> don't show
                }
                let group_node_id = group_nodes_by_tag_group.entry(tag.group()).or_insert_with(|| {
                    let group_tag_text = format!("{:04x}", tag.group());
                    tree_widget.add_child(&group_tag_text, root_id, None)
                });

                let tag_node_id = tag_nodes_id_by_tag
                    .entry(tag)
                    .or_insert_with(|| tree_widget.add_child(&tag_sorted_header_text(elem, max_length), *group_node_id, None));
                let element_text = tag_sorted_element_text(elem, filename, max_length);
                let source = Some(TagSource {
                    tag,
                    filename: filename.to_string(),
                });
                tree_widget.add_child(&element_text, *tag_node_id, source);
            }
        }

        tree_widget
    }
}

fn is_multi_frame(dataset: &FileDicomObject<InMemDicomObject>) -> bool {
    dataset
        .element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES)
        .ok()
        .and_then(|elem| elem.to_int::<i32>().ok())
        .is_some_and(|frames| frames > 1)
}

fn read_dataset(path: &Path, skip_pixel_data: bool) -> anyhow::Result<(String, FileDicomObject<InMemDicomObject>)> {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("file name of {} is not valid UTF-8", path.display()))?
        .to_string();
    let dataset = if skip_pixel_data {
        dicom_object::OpenFileOptions::new()
            .read_until(dicom_dictionary_std::tags::PIXEL_DATA)
            .open_file(path)?
    } else {
        dicom_object::open_file(path)?
    };

    Ok((filename, dataset))
}

/// Determines why `read_dataset` failed for a file inside a directory.
fn skip_reason(path: &Path) -> SkipReason {
    if path.file_name().and_then(|n| n.to_str()).is_none() {
        return SkipReason::NonUtf8Name;
    }
    let mut header = Vec::with_capacity(DICOM_HEADER_LEN);
    let read_result = fs::File::open(path).and_then(|file| file.take(DICOM_HEADER_LEN as u64).read_to_end(&mut header));
    match read_result {
        Err(_) => SkipReason::Unreadable,
        Ok(_) if header.get(DICOM_PREAMBLE_LEN..) == Some(DICOM_MAGIC.as_slice()) => SkipReason::InvalidDicom,
        Ok(_) => SkipReason::NotDicom,
    }
}

// PS3.10 section 7.1: 128 byte preamble followed by the "DICM" prefix.
const DICOM_PREAMBLE_LEN: usize = 128;
const DICOM_MAGIC: &[u8; 4] = b"DICM";
const DICOM_HEADER_LEN: usize = DICOM_PREAMBLE_LEN + DICOM_MAGIC.len();

fn display_filename(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn read_data_into_tree(
    tree_widget: &mut tree_widget::TreeWidget,
    filename: &str,
    dataset: &FileDicomObject<InMemDicomObject>,
    parent_id: slotmap::DefaultKey,
) {
    let mut current_group_node_id = parent_id;
    let mut current_group = 0u16;

    for elem in dataset.iter() {
        let tag = elem.header().tag;

        if current_group != tag.group() {
            current_group = tag.group();
            let group_text = format!("{:04x}", current_group);
            current_group_node_id = tree_widget.add_child(&group_text, parent_id, None);
        }

        let (element_text, source) = text_and_source(filename, elem, tag);
        let id = tree_widget.add_child(&element_text, current_group_node_id, source);
        if let dicom_core::DicomValue::Sequence(seq) = elem.value() {
            read_seq(tree_widget, filename, seq, id); // if it's a sequence read it into own nodes
        }
    }
}

fn tag_sorted_header_text(elem: &TagElement, max_length: Option<u32>) -> String {
    let tag = elem.header().tag;
    let value_lengths_text = if max_length.is_some() {
        String::new() // will be done per element
    } else {
        format!(", {}", elem.header().len)
    };
    format!("{:04x} {} ({}{})", tag.element(), get_tag_name(elem), elem.vr(), value_lengths_text)
}

pub fn tag_sorted_element_text(elem: &TagElement, filename: &str, max_length: Option<u32>) -> String {
    let element_len = elem.header().len;
    let element_len = if element_len.0 == Length::UNDEFINED.0 {
        5
    } else {
        element_len.0 as usize
    };
    if elem.header().tag == dicom_dictionary_std::tags::PIXEL_DATA {
        return format!("[{}] - {}", element_len, filename);
    }
    let field_width = max_length.map_or(element_len, |max_length| max_length as usize).min(10);
    format!(
        "{:<width$}[{}] - {}",
        get_value_string(elem),
        element_len,
        filename,
        width = field_width
    )
}

pub fn element_text(elem: &dicom_core::DataElement<InMemDicomObject>, tag: Tag) -> String {
    format!(
        "{:04x} {} ({}, {}): {}",
        tag.element(),
        get_tag_name(elem),
        elem.vr(),
        elem.header().len,
        get_value_string(elem)
    )
}

fn text_and_source(filename: &str, elem: &dicom_core::DataElement<InMemDicomObject>, tag: Tag) -> (String, Option<TagSource>) {
    let element_text = element_text(elem, tag);
    let source = Some(TagSource {
        tag,
        filename: filename.to_string(),
    });
    (element_text, source)
}

fn read_seq(
    tree_widget: &mut tree_widget::TreeWidget,
    filename: &str,
    seq: &dicom_core::value::DataSetSequence<InMemDicomObject>,
    parent_id: slotmap::DefaultKey,
) {
    for (idx, item) in seq.items().iter().enumerate() {
        let parent_id = if seq.multiplicity() > 1 {
            tree_widget.add_child(&format!("Item {}", idx + 1), parent_id, None)
        } else {
            parent_id
        };
        for elem in item {
            let tag = elem.header().tag;
            let (element_text, source) = text_and_source(filename, elem, tag);
            let id = tree_widget.add_child(&element_text, parent_id, source);
            if let dicom_core::DicomValue::Sequence(seq) = elem.value() {
                read_seq(tree_widget, filename, seq, id);
            }
        }
    }
}

pub fn get_tag_name(elem: &TagElement) -> &str {
    use dicom_core::DataDictionary;
    let dict = dicom_dictionary_std::StandardDataDictionary;
    if let Some(tag_info) = dict.by_tag(elem.header().tag) {
        tag_info.alias
    } else {
        "<unknown>"
    }
}

const MAX_VALUE_CHARS: usize = 80;
const ELLIPSIS: &str = "...";
pub const LINE_BREAK_MARKER: char = '↵';

/// Tree node texts must stay on one line: CR LF, CR and LF become `LINE_BREAK_MARKER`, other control characters a space.
fn to_single_line(value: &str) -> String {
    let mut single_line = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                chars.next_if_eq(&'\n');
                single_line.push(LINE_BREAK_MARKER);
            }
            '\n' => single_line.push(LINE_BREAK_MARKER),
            c if c.is_control() => single_line.push(' '),
            c => single_line.push(c),
        }
    }
    single_line
}

fn truncate_with_ellipsis(value: String, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value;
    }
    let keep = max_chars.saturating_sub(ELLIPSIS.len());
    let mut truncated: String = value.chars().take(keep).collect();
    truncated.push_str(ELLIPSIS);
    truncated
}

pub fn get_value_string(elem: &TagElement) -> String {
    match elem.value() {
        dicom_core::DicomValue::Primitive(primitive_value) => match elem.vr() {
            dicom_core::VR::OB | dicom_core::VR::OW => {
                let bytes = primitive_value.to_bytes();
                let hex_bytes: Vec<String> = bytes.iter().take(30).map(|b| format!("{:02X}", b)).collect();
                let ellipsis = if bytes.len() > 30 { " ..." } else { "" };
                format!("{}{}", hex_bytes.join(" "), ellipsis)
            }
            _ => truncate_with_ellipsis(to_single_line(&primitive_value.to_string()), MAX_VALUE_CHARS),
        },
        dicom_core::DicomValue::Sequence(seq) => {
            format!(
                "sequence with {} item{}",
                seq.multiplicity(),
                if seq.items().len() > 1 { "s" } else { "" }
            )
        }
        dicom_core::DicomValue::PixelSequence(_) => "pixel sequence".to_string(),
    }
}

/// Full, untruncated value as shown in the edit popup; trailing DICOM padding is removed.
pub fn get_editable_value_string(elem: &TagElement) -> String {
    match elem.value() {
        dicom_core::DicomValue::Primitive(primitive_value) => primitive_value.to_str().into_owned(),
        _ => get_value_string(elem),
    }
}

type DistinctValueKey<'a> = Cow<'a, [u8]>;

/// Comparison key for distinct values: the full value without trailing DICOM padding, unlike the truncated display string.
fn distinct_value_key(elem: &TagElement) -> DistinctValueKey<'_> {
    match elem.value() {
        dicom_core::DicomValue::Primitive(primitive_value) => primitive_value_key(elem.vr(), primitive_value),
        dicom_core::DicomValue::Sequence(seq) => {
            let mut key = Vec::new();
            append_items_key(&mut key, seq.items());
            Cow::Owned(key)
        }
        dicom_core::DicomValue::PixelSequence(pixel_seq) => Cow::Owned(pixel_sequence_key(pixel_seq.offset_table(), pixel_seq.fragments())),
    }
}

fn primitive_value_key(vr: dicom_core::VR, primitive_value: &dicom_core::PrimitiveValue) -> DistinctValueKey<'_> {
    use dicom_core::VR;
    match vr {
        VR::OB | VR::OW | VR::OF | VR::OD | VR::OL | VR::OV | VR::UN => primitive_value.to_bytes(),
        // Leading and trailing spaces of IS/DS values are insignificant (PS3.5 Section 6.2).
        VR::IS | VR::DS => {
            let values = primitive_value.to_str();
            if values.contains(' ') {
                Cow::Owned(
                    values
                        .split('\\')
                        .map(|v| v.trim_matches(' '))
                        .collect::<Vec<_>>()
                        .join("\\")
                        .into_bytes(),
                )
            } else {
                string_key(values)
            }
        }
        _ => string_key(primitive_value.to_str()),
    }
}

fn string_key(value: Cow<'_, str>) -> DistinctValueKey<'_> {
    match value {
        Cow::Borrowed(s) => Cow::Borrowed(s.as_bytes()),
        Cow::Owned(s) => Cow::Owned(s.into_bytes()),
    }
}

fn append_len(key: &mut Vec<u8>, len: usize) {
    key.extend_from_slice(&(len as u64).to_le_bytes());
}

fn append_items_key(key: &mut Vec<u8>, items: &[InMemDicomObject]) {
    append_len(key, items.len());
    for item in items {
        append_len(key, item.iter().count());
        for elem in item.iter() {
            let tag = elem.header().tag;
            key.extend_from_slice(&tag.group().to_le_bytes());
            key.extend_from_slice(&tag.element().to_le_bytes());
            key.extend_from_slice(elem.vr().to_string().as_bytes());
            match elem.value() {
                dicom_core::DicomValue::Sequence(seq) => append_items_key(key, seq.items()),
                _ => {
                    let value_key = distinct_value_key(elem);
                    append_len(key, value_key.len());
                    key.extend_from_slice(&value_key);
                }
            }
        }
    }
}

/// Fragments are hashed instead of copied to avoid duplicating the whole pixel data per file.
fn pixel_sequence_key(offset_table: &[u32], fragments: &[Vec<u8>]) -> Vec<u8> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut key = Vec::new();
    append_len(&mut key, offset_table.len());
    for offset in offset_table {
        key.extend_from_slice(&offset.to_le_bytes());
    }
    append_len(&mut key, fragments.len());
    for fragment in fragments {
        let mut hasher = DefaultHasher::new();
        fragment.hash(&mut hasher);
        append_len(&mut key, fragment.len());
        key.extend_from_slice(&hasher.finish().to_le_bytes());
    }
    key
}

type TagStats = (usize, Option<u32>);

#[derive(Default)]
struct TagStatsAccumulator<'a> {
    values: HashSet<DistinctValueKey<'a>>,
    lengths: HashSet<u32>,
}

impl<'a> TagStatsAccumulator<'a> {
    fn add(&mut self, elem: &'a TagElement) {
        if !elem.is_sequence_delimiter() {
            self.values.insert(distinct_value_key(elem));
            self.lengths.insert(elem.header().len.0);
        }
    }

    fn stats(&self) -> Option<TagStats> {
        (!self.values.is_empty()).then(|| {
            let max_length = max_defined_length(&self.lengths).filter(|_| self.lengths.len() > 1);
            (self.values.len(), max_length)
        })
    }
}

pub fn num_distinct_values_and_max_length_by_tag(
    datasets_by_filename: &BTreeMap<String, FileDicomObject<InMemDicomObject>>,
) -> HashMap<Tag, TagStats> {
    let mut accumulators_by_tag: HashMap<Tag, TagStatsAccumulator> = HashMap::new();
    for dataset in datasets_by_filename.values() {
        for elem in dataset.iter() {
            accumulators_by_tag.entry(elem.header().tag).or_default().add(elem);
        }
    }
    accumulators_by_tag
        .iter()
        .filter_map(|(&tag, accumulator)| accumulator.stats().map(|stats| (tag, stats)))
        .collect()
}

fn num_distinct_values_and_max_length_for(
    datasets_by_filename: &BTreeMap<String, FileDicomObject<InMemDicomObject>>,
    tag: Tag,
) -> Option<TagStats> {
    let mut accumulator = TagStatsAccumulator::default();
    for elem in datasets_by_filename.values().filter_map(|dataset| dataset.element(tag).ok()) {
        accumulator.add(elem);
    }
    accumulator.stats()
}

fn max_defined_length(lengths: &HashSet<u32>) -> Option<u32> {
    lengths.iter().copied().filter(|&len| len != Length::UNDEFINED.0).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use std::path::Path;
    use std::time::Instant;

    fn text_element(value: &str) -> TagElement {
        DataElement::new(dicom_dictionary_std::tags::PATIENT_NAME, VR::PN, PrimitiveValue::from(value))
    }

    #[test]
    fn test_truncate_short_ascii_unchanged() {
        assert_eq!(truncate_with_ellipsis("abc".to_string(), 80), "abc");
    }

    #[test]
    fn test_truncate_exactly_at_limit_unchanged() {
        let value = "a".repeat(80);
        assert_eq!(truncate_with_ellipsis(value.clone(), 80), value);
    }

    #[test]
    fn test_truncate_one_over_limit_ascii() {
        let result = truncate_with_ellipsis("a".repeat(81), 80);
        assert_eq!(result, format!("{}...", "a".repeat(77)));
        assert_eq!(result.chars().count(), 80);
    }

    #[test]
    fn test_truncate_multibyte_at_byte_77() {
        let value = format!("{}äöü{}", "a".repeat(76), "b".repeat(10));
        let result = truncate_with_ellipsis(value, 80);
        assert_eq!(result, format!("{}ä...", "a".repeat(76)));
        assert_eq!(result.chars().count(), 80);
    }

    #[test]
    fn test_truncate_multibyte_at_limit_unchanged() {
        let value = "ä".repeat(80);
        assert_eq!(truncate_with_ellipsis(value.clone(), 80), value);
    }

    #[test]
    fn test_truncate_multibyte_over_limit() {
        let result = truncate_with_ellipsis("山田太郎".repeat(21), 80);
        assert_eq!(result.chars().count(), 80);
        assert!(result.ends_with("..."));
        assert!(result.starts_with("山田太郎"));
    }

    fn address_element(value: &str) -> TagElement {
        DataElement::new(dicom_dictionary_std::tags::INSTITUTION_ADDRESS, VR::ST, PrimitiveValue::from(value))
    }

    #[test]
    fn test_to_single_line_replaces_each_line_break_once() {
        assert_eq!(to_single_line("a\r\nb\rc\nd"), "a↵b↵c↵d");
        assert_eq!(to_single_line("a\r\n\r\nb"), "a↵↵b");
        assert_eq!(to_single_line("a\n\rb"), "a↵↵b");
        assert_eq!(to_single_line("\r\n"), "↵");
    }

    #[test]
    fn test_to_single_line_replaces_other_control_chars_with_space() {
        assert_eq!(to_single_line("a\tb\0c\x1bd\u{7f}e"), "a b c d e");
        assert_eq!(to_single_line("äöü ↵ plain"), "äöü ↵ plain");
    }

    #[test]
    fn test_get_value_string_multiline_is_single_line() {
        let elem = address_element("Connolly Street\r\nLower Hutt\r\nWellington\r\nNZ");
        assert_eq!(get_value_string(&elem), "Connolly Street↵Lower Hutt↵Wellington↵NZ");
        let text = element_text(&elem, elem.header().tag);
        assert!(!text.chars().any(char::is_control), "{text:?}");
    }

    #[test]
    fn test_get_value_string_truncates_after_line_break_replacement() {
        let elem = address_element(&"ab\r\n".repeat(30));
        let result = get_value_string(&elem);
        assert_eq!(result.chars().count(), 80);
        assert_eq!(result, format!("{}{}", "ab↵".repeat(25) + "ab", "..."));
    }

    #[test]
    fn test_editable_value_keeps_line_breaks() {
        let elem = address_element("Line 1\r\nLine 2");
        assert_eq!(get_editable_value_string(&elem), "Line 1\r\nLine 2");
    }

    #[test]
    fn test_get_value_string_short_unchanged() {
        assert_eq!(get_value_string(&text_element("Müller^Jürgen")), "Müller^Jürgen");
    }

    #[test]
    fn test_get_value_string_long_multibyte_does_not_panic() {
        let value = format!("{}Müller", "x".repeat(76));
        let elem = text_element(&format!("{}{}", value, "ü".repeat(20)));
        let result = get_value_string(&elem);
        assert_eq!(result, format!("{}M...", "x".repeat(76)));
    }

    const TEST_DCM: &str = "testdata/test.dcm";

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dcmtagger-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn assert_real_test_dcm() {
        let bytes = fs::read(TEST_DCM).unwrap();
        assert!(
            bytes.len() > 132 && &bytes[128..132] == b"DICM",
            "{TEST_DCM} is not a DICOM file (Git LFS pointer not fetched?)"
        );
    }

    #[test]
    fn test_new_skips_non_dicom_files_in_directory() {
        assert_real_test_dcm();
        let dir = temp_test_dir("skip");
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();
        fs::write(dir.join(".DS_Store"), b"junk").unwrap();
        fs::write(dir.join("notes.txt"), b"not a dicom file").unwrap();
        fs::create_dir(dir.join("subdir")).unwrap();

        let dicom_data = DicomData::new(&dir, false).unwrap();
        let tree = dicom_data.tree_sorted_by_filename();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(tree.nodes[tree.root_id].children.len(), 1);
        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            vec![(".DS_Store", SkipReason::NotDicom), ("notes.txt", SkipReason::NotDicom)]
        );
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 2 files (not DICOM): .DS_Store, notes.txt")
        );
    }

    fn skipped_names_and_reasons(dicom_data: &DicomData) -> Vec<(&str, SkipReason)> {
        dicom_data.skipped_files.iter().map(|f| (f.name.as_str(), f.reason)).collect()
    }

    fn skipped(name: &str, reason: SkipReason) -> SkippedFile {
        SkippedFile {
            name: name.to_string(),
            reason,
        }
    }

    #[test]
    fn test_new_reports_truncated_dicom_file_as_invalid() {
        assert_real_test_dcm();
        let dir = temp_test_dir("skip-invalid");
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();
        let bytes = fs::read(TEST_DCM).unwrap();
        fs::write(dir.join("b.dcm"), &bytes[..200]).unwrap();
        fs::write(dir.join("c.dcm"), &bytes[..DICOM_HEADER_LEN]).unwrap();
        fs::write(dir.join("empty.dcm"), b"").unwrap();

        let dicom_data = DicomData::new(&dir, false).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            vec![
                ("b.dcm", SkipReason::InvalidDicom),
                ("c.dcm", SkipReason::InvalidDicom),
                ("empty.dcm", SkipReason::NotDicom)
            ]
        );
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 3 files: b.dcm (invalid DICOM), c.dcm (invalid DICOM), empty.dcm (not DICOM)")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_new_reports_file_without_read_permission_as_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        assert_real_test_dcm();
        let dir = temp_test_dir("skip-unreadable");
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();
        let locked = dir.join("locked.dcm");
        fs::copy(TEST_DCM, &locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&locked).is_ok() {
            eprintln!("skipping test: file permissions are not enforced (running as root?)");
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        fs::write(dir.join("notes.txt"), b"not a dicom file").unwrap();

        let dicom_data = DicomData::new(&dir, true).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            vec![("locked.dcm", SkipReason::Unreadable), ("notes.txt", SkipReason::NotDicom)]
        );
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 2 files: locked.dcm (unreadable), notes.txt (not DICOM)")
        );
    }

    #[test]
    fn test_new_without_invalid_files_has_no_skip_message() {
        assert_real_test_dcm();
        let dicom_data = DicomData::new(Path::new(TEST_DCM), false).unwrap();
        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(dicom_data.skipped_files_message(), None);
    }

    #[test]
    fn test_new_fails_on_directory_without_dicom_files() {
        let dir = temp_test_dir("empty");
        fs::write(dir.join(".DS_Store"), b"junk").unwrap();

        let result = DicomData::new(&dir, false);
        fs::remove_dir_all(&dir).unwrap();

        let err = result.unwrap_err().to_string();
        assert!(err.contains("no valid DICOM file found"), "{err}");
    }

    #[test]
    fn test_new_fails_on_invalid_single_file() {
        let dir = temp_test_dir("single");
        let file = dir.join(".DS_Store");
        fs::write(&file, b"junk").unwrap();

        let result = DicomData::new(&file, true);
        fs::remove_dir_all(&dir).unwrap();

        let err = result.unwrap_err().to_string();
        assert!(err.contains("failed to read DICOM file"), "{err}");
    }

    #[cfg(unix)]
    fn try_copy_test_dcm_to_non_utf8_name(dir: &Path, name: &[u8]) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let path = dir.join(std::ffi::OsStr::from_bytes(name));
        match fs::copy(TEST_DCM, &path) {
            Ok(_) => Some(path),
            Err(err) => {
                eprintln!("skipping test: file system rejects non-UTF-8 file names ({err})");
                None
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_new_skips_files_with_non_utf8_names_in_directory() {
        assert_real_test_dcm();
        let dir = temp_test_dir("non-utf8-dir");
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();
        let copies = [b"b\xff.dcm".as_slice(), b"c\xfe.dcm".as_slice()].map(|name| try_copy_test_dcm_to_non_utf8_name(&dir, name));
        if copies.iter().any(Option::is_none) {
            fs::remove_dir_all(&dir).unwrap();
            return;
        }

        let dicom_data = DicomData::new(&dir, true).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(dicom_data.num_files(), 1);
        assert!(dicom_data.datasets_by_filename.contains_key("a.dcm"));
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            vec![
                ("b\u{FFFD}.dcm", SkipReason::NonUtf8Name),
                ("c\u{FFFD}.dcm", SkipReason::NonUtf8Name)
            ]
        );
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 2 files (non-UTF-8 name): b\u{FFFD}.dcm, c\u{FFFD}.dcm")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_new_fails_on_single_file_with_non_utf8_name() {
        assert_real_test_dcm();
        let dir = temp_test_dir("non-utf8-single");
        let Some(file) = try_copy_test_dcm_to_non_utf8_name(&dir, b"d\xff.dcm") else {
            fs::remove_dir_all(&dir).unwrap();
            return;
        };

        let result = DicomData::new(&file, true);
        fs::remove_dir_all(&dir).unwrap();

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("failed to read DICOM file") && err.contains("not valid UTF-8"), "{err}");
    }

    #[test]
    fn test_new_fails_on_missing_path() {
        assert!(DicomData::new(Path::new("does/not/exist.dcm"), false).is_err());
    }

    #[test]
    fn test_skipped_files_message_truncates_long_list() {
        let dicom_data = DicomData {
            skipped_files: ["a", "b", "c", "d"].map(|name| skipped(name, SkipReason::NotDicom)).to_vec(),
            ..Default::default()
        };
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 4 files (not DICOM): a, b, c, ...")
        );
    }

    #[test]
    fn test_skipped_files_message_annotates_mixed_reasons_and_truncates() {
        let dicom_data = DicomData {
            skipped_files: vec![
                skipped(".DS_Store", SkipReason::NotDicom),
                skipped("x.dcm", SkipReason::Unreadable),
                skipped("y.dcm", SkipReason::InvalidDicom),
                skipped("z.dcm", SkipReason::NotDicom),
            ],
            ..Default::default()
        };
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 4 files: .DS_Store (not DICOM), x.dcm (unreadable), y.dcm (invalid DICOM), ...")
        );
    }

    #[test]
    fn test_skipped_files_message_for_single_file() {
        let dicom_data = DicomData {
            skipped_files: vec![skipped("x.dcm", SkipReason::Unreadable)],
            ..Default::default()
        };
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 1 file (unreadable): x.dcm")
        );
    }

    #[test]
    fn test_save_path_inside_directory_is_fixed_at_load() {
        assert_real_test_dcm();
        let dir = temp_test_dir("dir-save");
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();

        let dicom_data = DicomData::new(&dir, false).unwrap();
        let (dataset, path) = dicom_data.dicom_obj_and_path_for_filename("a.dcm");
        let write_result = dataset.unwrap().write_to_file(&path);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(path, dir.join("a.dcm"));
        assert!(write_result.is_ok());
    }

    #[test]
    fn test_save_fails_after_loaded_directory_was_renamed() {
        assert_real_test_dcm();
        let dir = temp_test_dir("dir-renamed");
        let renamed = dir.with_file_name(format!("{}-renamed", dir.file_name().unwrap().to_string_lossy()));
        let _ = fs::remove_dir_all(&renamed);
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();

        let dicom_data = DicomData::new(&dir, false).unwrap();
        fs::rename(&dir, &renamed).unwrap();
        let (dataset, path) = dicom_data.dicom_obj_and_path_for_filename("a.dcm");
        let write_result = dataset.unwrap().write_to_file(&path);
        let tree = dicom_data.tree_sorted_by_filename();
        let file_at_dir_path = dir.exists();
        let _ = fs::remove_file(&dir);
        fs::remove_dir_all(&renamed).unwrap();

        assert_eq!(path, dir.join("a.dcm"));
        assert!(write_result.is_err());
        assert!(!file_at_dir_path);
        assert_eq!(root_child_texts(&tree), vec!["a.dcm"]);
    }

    #[test]
    fn test_save_path_of_single_file_is_the_file_itself() {
        assert_real_test_dcm();
        let dir = temp_test_dir("single-save");
        let file = dir.join("a.dcm");
        fs::copy(TEST_DCM, &file).unwrap();

        let dicom_data = DicomData::new(&file, false).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let (dataset, path) = dicom_data.dicom_obj_and_path_for_filename("a.dcm");

        assert!(dataset.is_some());
        assert_eq!(path, file);
    }

    fn in_mem_dataset(elements: Vec<TagElement>) -> FileDicomObject<InMemDicomObject> {
        let mut obj = InMemDicomObject::from_element_iter(elements);
        obj.put(DataElement::new(
            dicom_dictionary_std::tags::SOP_CLASS_UID,
            VR::UI,
            "1.2.840.10008.5.1.4.1.1.7",
        ));
        obj.put(DataElement::new(dicom_dictionary_std::tags::SOP_INSTANCE_UID, VR::UI, "1.2.3.4"));
        obj.with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
            .unwrap()
    }

    fn frames_element(value: &str) -> TagElement {
        DataElement::new(dicom_dictionary_std::tags::NUMBER_OF_FRAMES, VR::IS, PrimitiveValue::from(value))
    }

    fn dicom_data_from(root_path: &str, datasets: Vec<(&str, FileDicomObject<InMemDicomObject>)>) -> DicomData {
        let datasets_by_filename: BTreeMap<_, _> = datasets.into_iter().map(|(name, ds)| (name.to_string(), ds)).collect();
        DicomData {
            root_path: PathBuf::from(root_path),
            root_is_dir: false,
            num_values_and_max_length_by_tag: num_distinct_values_and_max_length_by_tag(&datasets_by_filename),
            datasets_by_filename,
            skipped_files: Vec::new(),
        }
    }

    fn root_child_texts(tree: &tree_widget::TreeWidget) -> Vec<String> {
        tree.nodes[tree.root_id]
            .children
            .iter()
            .map(|&id| tree.nodes[id].text.clone())
            .collect()
    }

    fn single_file_tree_by_tag(frames: Option<&str>) -> tree_widget::TreeWidget {
        let mut elements = vec![text_element("Doe^John")];
        elements.extend(frames.map(frames_element));
        let dicom_data = dicom_data_from("does-not-exist.dcm", vec![("does-not-exist.dcm", in_mem_dataset(elements))]);
        dicom_data.tree_sorted_by_tag(0)
    }

    fn is_filename_tree(tree: &tree_widget::TreeWidget) -> bool {
        root_child_texts(tree).contains(&"0010".to_string())
            && tree
                .nodes
                .values()
                .any(|node| node.text.contains("PatientName") && node.text.contains("Doe^John"))
    }

    #[test]
    fn test_is_multi_frame() {
        assert!(!is_multi_frame(&in_mem_dataset(vec![])));
        assert!(!is_multi_frame(&in_mem_dataset(vec![frames_element("")])));
        assert!(!is_multi_frame(&in_mem_dataset(vec![frames_element("abc")])));
        assert!(!is_multi_frame(&in_mem_dataset(vec![frames_element("1")])));
        assert!(!is_multi_frame(&in_mem_dataset(vec![frames_element("0")])));
        assert!(!is_multi_frame(&in_mem_dataset(vec![frames_element("-3")])));
        assert!(is_multi_frame(&in_mem_dataset(vec![frames_element("2")])));
        assert!(is_multi_frame(&in_mem_dataset(vec![frames_element("120 ")])));
    }

    #[test]
    fn test_tree_sorted_by_tag_single_file_malformed_frames_falls_back_to_filename() {
        for frames in [None, Some(""), Some("abc"), Some("1"), Some("0")] {
            let tree = single_file_tree_by_tag(frames);
            assert!(is_filename_tree(&tree), "frames {frames:?}: {:?}", root_child_texts(&tree));
        }
    }

    #[test]
    fn test_tree_sorted_by_tag_single_multi_frame_file_sorts_by_tag() {
        let tree = single_file_tree_by_tag(Some("5"));
        assert!(root_child_texts(&tree).contains(&"0010".to_string()));
        assert!(
            tree.nodes
                .values()
                .any(|node| node.text.ends_with("- does-not-exist.dcm") && node.text.contains("Doe^John"))
        );
    }

    #[test]
    fn test_tree_sorted_by_tag_ignores_tags_without_statistics() {
        let a = in_mem_dataset(vec![text_element("A")]);
        let mut b = in_mem_dataset(vec![text_element("B")]);
        b.put(DataElement::new(Tag(0xFFFE, 0xE0DD), VR::UN, PrimitiveValue::Empty));
        let dicom_data = dicom_data_from("dir", vec![("a.dcm", a), ("b.dcm", b)]);

        let tree = dicom_data.tree_sorted_by_tag(0);

        assert!(
            tree.nodes
                .values()
                .any(|node| node.text.starts_with('B') && node.text.ends_with("- b.dcm"))
        );
        assert!(!tree.nodes.values().any(|node| node.text.starts_with("e0dd")));
    }

    #[test]
    fn test_tree_sorted_by_filename_and_tag_on_empty_data_do_not_panic() {
        let dicom_data = dicom_data_from("does-not-exist.dcm", vec![]);
        let tree = dicom_data.tree_sorted_by_filename();
        assert!(tree.nodes[tree.root_id].children.is_empty());
        let tree = dicom_data.tree_sorted_by_tag(0);
        assert!(tree.nodes[tree.root_id].children.is_empty());
    }

    #[test]
    fn test_tree_sorted_by_tag_shows_multiline_values_on_one_line() {
        let dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![address_element("Street 1\r\nTown")])),
                ("b", in_mem_dataset(vec![address_element("Street 2\nTown")])),
            ],
        );
        assert_eq!(
            dicom_data.num_values_and_max_length_by_tag[&dicom_dictionary_std::tags::INSTITUTION_ADDRESS],
            (2, Some(14))
        );
        let tree = dicom_data.tree_sorted_by_tag(1);
        let element_texts: Vec<&str> = tree
            .nodes
            .values()
            .filter(|node| {
                node.source
                    .as_ref()
                    .is_some_and(|s| s.tag == dicom_dictionary_std::tags::INSTITUTION_ADDRESS)
            })
            .map(|node| node.text.as_str())
            .collect();
        assert_eq!(element_texts.len(), 2);
        assert!(element_texts.contains(&"Street 1↵Town[14] - a"), "{element_texts:?}");
        assert!(element_texts.contains(&"Street 2↵Town[13] - b"), "{element_texts:?}");
    }

    #[test]
    fn test_tree_sorted_by_tag_hides_groups_without_differing_tags() {
        let patient_id = |value: &str| DataElement::new(dicom_dictionary_std::tags::PATIENT_ID, VR::LO, PrimitiveValue::from(value));
        let dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("Same"), patient_id("1")])),
                ("b", in_mem_dataset(vec![text_element("Same"), patient_id("2")])),
            ],
        );

        let tree = dicom_data.tree_sorted_by_tag(1);

        assert_eq!(root_child_texts(&tree), vec!["0010".to_string()]);
        let group_0010 = tree.nodes[tree.root_id].children[0];
        assert_eq!(tree.nodes[group_0010].children.len(), 1);
        assert!(tree.nodes.values().all(|node| !node.children.is_empty() || node.source.is_some()));
    }

    #[test]
    fn test_tree_sorted_by_tag_without_differences_has_no_group_nodes() {
        let dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("Same")])),
                ("b", in_mem_dataset(vec![text_element("Same")])),
            ],
        );

        let tree = dicom_data.tree_sorted_by_tag(1);

        assert!(tree.nodes[tree.root_id].children.is_empty(), "{:?}", root_child_texts(&tree));
    }

    #[test]
    fn test_max_length_ignores_undefined_length() {
        let undefined_len = DataElement::new_with_len(
            dicom_dictionary_std::tags::PATIENT_NAME,
            VR::PN,
            Length::UNDEFINED,
            PrimitiveValue::from("CD"),
        );
        let dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("AB")])),
                ("b", in_mem_dataset(vec![undefined_len])),
            ],
        );
        assert_eq!(
            dicom_data.num_values_and_max_length_by_tag[&dicom_dictionary_std::tags::PATIENT_NAME],
            (2, Some(2))
        );

        let tree = dicom_data.tree_sorted_by_tag(1);

        assert!(tree.nodes.values().any(|node| node.text == "AB[2] - a"));
        assert!(
            tree.nodes
                .values()
                .any(|node| node.text.starts_with("CD[") && node.text.ends_with("] - b"))
        );
    }

    #[test]
    fn test_max_length_only_set_when_lengths_differ() {
        let same = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("AB")])),
                ("b", in_mem_dataset(vec![text_element("CD")])),
            ],
        );
        assert_eq!(
            same.num_values_and_max_length_by_tag[&dicom_dictionary_std::tags::PATIENT_NAME],
            (2, None)
        );
        let differ = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("AB")])),
                ("b", in_mem_dataset(vec![text_element("CDEF")])),
            ],
        );
        assert_eq!(
            differ.num_values_and_max_length_by_tag[&dicom_dictionary_std::tags::PATIENT_NAME],
            (2, Some(4))
        );
    }

    #[test]
    fn test_recompute_stats_for_matches_full_computation_after_edits() {
        let tag = dicom_dictionary_std::tags::PATIENT_NAME;
        let mut dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a.dcm", in_mem_dataset(vec![text_element("Doe^John")])),
                ("b.dcm", in_mem_dataset(vec![text_element("Doe^John")])),
            ],
        );
        assert_eq!(dicom_data.num_values_and_max_length_by_tag[&tag], (1, None));

        for (value, expected) in [("Smith^Jonathan", (2, Some(14))), ("Doe^John", (1, None))] {
            let source = TagSource {
                tag,
                filename: "a.dcm".to_string(),
            };
            dicom_data
                .dicom_obj_for_source_mut(&source)
                .unwrap()
                .put_element(text_element(value));
            dicom_data.recompute_stats_for(tag);
            assert_eq!(dicom_data.num_values_and_max_length_by_tag[&tag], expected);
            assert_eq!(
                dicom_data.num_values_and_max_length_by_tag,
                num_distinct_values_and_max_length_by_tag(&dicom_data.datasets_by_filename)
            );
        }
    }

    fn num_distinct_values(tag: Tag, elements: Vec<TagElement>) -> usize {
        let datasets = elements
            .into_iter()
            .enumerate()
            .map(|(i, elem)| (format!("{i}.dcm"), in_mem_dataset(vec![elem])))
            .collect();
        num_distinct_values_and_max_length_by_tag(&datasets)[&tag].0
    }

    #[test]
    fn test_distinct_values_differing_only_after_truncation() {
        let prefix = "x".repeat(MAX_VALUE_CHARS);
        let a = address_element(&format!("{prefix}A"));
        let b = address_element(&format!("{prefix}B"));
        assert_eq!(get_value_string(&a), get_value_string(&b));
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::INSTITUTION_ADDRESS, vec![a, b]), 2);
    }

    #[test]
    fn test_distinct_values_differing_only_in_line_break_style() {
        let a = address_element("Street\r\nTown");
        let b = address_element("Street\nTown");
        assert_eq!(get_value_string(&a), get_value_string(&b));
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::INSTITUTION_ADDRESS, vec![a, b]), 2);
    }

    #[test]
    fn test_distinct_values_ignore_trailing_padding() {
        let elements = vec![text_element("Doe^John"), text_element("Doe^John "), text_element("Doe^John\0")];
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::PATIENT_NAME, elements), 1);
        let uids = vec![
            DataElement::new(dicom_dictionary_std::tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3")),
            DataElement::new(
                dicom_dictionary_std::tags::STUDY_INSTANCE_UID,
                VR::UI,
                PrimitiveValue::from("1.2.3\0"),
            ),
        ];
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::STUDY_INSTANCE_UID, uids), 1);
    }

    #[test]
    fn test_distinct_values_native_and_string_numbers_are_equal() {
        let tag = dicom_dictionary_std::tags::NUMBER_OF_FRAMES;
        let elements = vec![frames_element("5 "), DataElement::new(tag, VR::IS, PrimitiveValue::from(5_i32))];
        assert_eq!(num_distinct_values(tag, elements), 1);
    }

    #[test]
    fn test_distinct_values_binary_differing_after_display_prefix() {
        let tag = Tag(0x0009, 0x1010);
        let bytes = |last: u8| {
            let mut v = vec![0_u8; 40];
            v[39] = last;
            DataElement::new(tag, VR::OB, PrimitiveValue::from(v))
        };
        let (a, b) = (bytes(1), bytes(2));
        assert_eq!(get_value_string(&a), get_value_string(&b));
        assert_eq!(num_distinct_values(tag, vec![a, b, bytes(1)]), 2);
    }

    #[test]
    fn test_distinct_values_ignore_leading_spaces_of_is_and_ds() {
        let frames = vec![
            frames_element(" 5"),
            frames_element("5"),
            frames_element("  5 "),
            frames_element("6"),
        ];
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::NUMBER_OF_FRAMES, frames), 2);
        let tag = dicom_dictionary_std::tags::PIXEL_SPACING;
        let spacing = |value: PrimitiveValue| DataElement::new(tag, VR::DS, value);
        let elements = vec![
            spacing(PrimitiveValue::from("0.5\\0.25")),
            spacing(PrimitiveValue::Strs([" 0.5".to_string(), " 0.25 ".to_string()].into())),
            spacing(PrimitiveValue::from(" 0.5 \\ 0.25")),
        ];
        assert_eq!(num_distinct_values(tag, elements), 1);
    }

    #[test]
    fn test_distinct_values_leading_spaces_significant_for_other_string_vrs() {
        let elements = vec![text_element(" Doe^John"), text_element("Doe^John")];
        assert_eq!(num_distinct_values(dicom_dictionary_std::tags::PATIENT_NAME, elements), 2);
    }

    fn sequence_element(item_names: &[&str]) -> TagElement {
        let items = item_names
            .iter()
            .map(|name| InMemDicomObject::from_element_iter([text_element(name)]))
            .collect::<Vec<_>>();
        DataElement::new(
            dicom_dictionary_std::tags::REFERENCED_IMAGE_SEQUENCE,
            VR::SQ,
            dicom_core::value::DataSetSequence::from(items),
        )
    }

    #[test]
    fn test_distinct_values_sequences_with_same_item_count_but_different_content() {
        let tag = dicom_dictionary_std::tags::REFERENCED_IMAGE_SEQUENCE;
        let (a, b) = (sequence_element(&["Doe^John"]), sequence_element(&["Doe^Jane"]));
        assert_eq!(get_value_string(&a), get_value_string(&b));
        assert_eq!(num_distinct_values(tag, vec![a, b, sequence_element(&["Doe^John "])]), 2);
    }

    #[test]
    fn test_distinct_values_sequences_differ_in_item_boundaries() {
        let tag = dicom_dictionary_std::tags::REFERENCED_IMAGE_SEQUENCE;
        let elements = vec![
            sequence_element(&["A", "B"]),
            sequence_element(&["A", "B"]),
            sequence_element(&["AB", ""]),
        ];
        assert_eq!(num_distinct_values(tag, elements), 2);
    }

    #[test]
    fn test_distinct_values_nested_sequences_compare_content() {
        let tag = dicom_dictionary_std::tags::REFERENCED_IMAGE_SEQUENCE;
        let outer = |name: &str| {
            let item = InMemDicomObject::from_element_iter([sequence_element(&[name])]);
            DataElement::new(tag, VR::SQ, dicom_core::value::DataSetSequence::from(vec![item]))
        };
        assert_eq!(num_distinct_values(tag, vec![outer("X"), outer("Y"), outer("X")]), 2);
    }

    #[test]
    fn test_distinct_values_pixel_sequences_compare_fragments() {
        let tag = dicom_dictionary_std::tags::PIXEL_DATA;
        let pixels =
            |fragments: Vec<Vec<u8>>| DataElement::new(tag, VR::OB, dicom_core::value::PixelFragmentSequence::new(vec![], fragments));
        let elements = vec![
            pixels(vec![vec![1, 2, 3, 4]]),
            pixels(vec![vec![1, 2, 3, 5]]),
            pixels(vec![vec![1, 2], vec![3, 4]]),
            pixels(vec![vec![1, 2, 3, 4]]),
        ];
        assert_eq!(num_distinct_values(tag, elements), 3);
    }

    #[test]
    fn test_tree_sorted_by_tag_timing() {
        let test_path = Path::new("spine-phantom");

        // Skip test if path doesn't exist
        if !test_path.exists() {
            println!("Test path '{}' does not exist, skipping test", test_path.display());
            return;
        }

        println!("Loading DICOM data from: {}", test_path.display());

        // Measure DicomData creation time
        let load_start = Instant::now();
        let dicom_data = match DicomData::new(test_path, true) {
            Ok(data) => data,
            Err(e) => {
                println!("Failed to load DICOM data: {}", e);
                return;
            }
        };
        let load_duration = load_start.elapsed();
        println!("DicomData::new() execution time: {:?}", load_duration);
        println!("Loaded {} datasets", dicom_data.datasets_by_filename.len());

        // Measure tree_sorted_by_tag execution time
        let tree_start = Instant::now();
        let _tree = dicom_data.tree_sorted_by_tag(0);
        let tree_duration = tree_start.elapsed();
        println!("tree_sorted_by_tag() execution time: {:?}", tree_duration);

        println!("Total execution time: {:?}", load_duration + tree_duration);
    }
}
