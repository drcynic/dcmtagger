use std::collections::HashSet;

use dicom_core::{DataDictionary, DataElement, DicomValue, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{StandardDataDictionary, tags};
use dicom_object::InMemDicomObject;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Widget},
};
use ratatui_textarea::{Input, TextArea};

use crate::app_cmd::{BatchEditCmd, ElementChange};
use crate::dicom::{self, DicomData, TagElement};
use crate::person_name::{self, PersonNameFields};
use crate::tag_edit;
use crate::tag_search;
use crate::theme;
use crate::tree_widget;

const DS_MAX_LEN: usize = 16;
const MAX_DECIMALS: usize = 10;
const PAGE_ROWS: usize = 10;
const COUNTER: &str = "{n}";
const LABEL_WIDTH: u16 = 13;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The file of the element the single edit popup was opened for; choosing it returns to that popup.
    ThisFile,
    Series,
    Study,
    Subtree,
    /// The files below the selected node.
    Selection,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Scope::ThisFile => "This file",
            Scope::Series => "Series",
            Scope::Study => "Study",
            Scope::Subtree => "Subtree",
            Scope::Selection => "Selected node",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScopeOption {
    pub scope: Scope,
    pub files: Vec<String>,
}

impl ScopeOption {
    pub fn new(scope: Scope, files: Vec<String>) -> Self {
        Self { scope, files }
    }

    pub fn label(&self) -> String {
        match self.scope {
            Scope::ThisFile => self.scope.label().to_string(),
            scope => format!("{} ({} file{})", scope.label(), self.files.len(), plural(self.files.len())),
        }
    }
}

/// Drops options whose file set equals that of an earlier option.
pub fn unique_scopes(scopes: Vec<ScopeOption>) -> Vec<ScopeOption> {
    let mut unique: Vec<ScopeOption> = Vec::new();
    let mut seen: Vec<Vec<String>> = Vec::new();
    for option in scopes {
        let mut files = option.files.clone();
        files.sort_unstable();
        if !seen.contains(&files) {
            seen.push(files);
            unique.push(option);
        }
    }
    unique
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueMode {
    Same,
    /// Start + index × step; text VRs substitute the counter for `{n}` in the value.
    Sequence,
    /// ImagePositionPatient projected onto the slice normal of ImageOrientationPatient.
    SlicePosition,
}

impl ValueMode {
    fn label(self) -> &'static str {
        match self {
            ValueMode::Same => "Same value",
            ValueMode::Sequence => "Sequence (start + step)",
            ValueMode::SlicePosition => "Slice position",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    InstanceNumber,
    Tree,
    SlicePosition,
}

impl Order {
    const ALL: [Order; 3] = [Order::InstanceNumber, Order::Tree, Order::SlicePosition];

    fn label(self) -> &'static str {
        match self {
            Order::InstanceNumber => "InstanceNumber",
            Order::Tree => "Tree order",
            Order::SlicePosition => "Slice position",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueKind {
    Integer,
    Decimal,
    Text,
    /// AT and VRs without a sensible counter.
    Other,
}

/// Binary VRs and sequences are not set across files.
pub fn is_editable_vr(vr: VR) -> bool {
    !matches!(vr, VR::OB | VR::OD | VR::OF | VR::OL | VR::OV | VR::OW | VR::UN | VR::SQ)
}

fn value_kind(vr: VR) -> ValueKind {
    match vr {
        VR::US | VR::UL | VR::UV | VR::SS | VR::SL | VR::SV | VR::IS => ValueKind::Integer,
        VR::FL | VR::FD | VR::DS => ValueKind::Decimal,
        VR::AT => ValueKind::Other,
        _ => ValueKind::Text,
    }
}

/// The tag to set; `vr` is `None` for a private tag that no file in scope has.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetTag {
    pub tag: Tag,
    pub vr: Option<VR>,
    pub name: String,
    pub multi_valued: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RowStatus {
    Changed,
    Added,
    Unchanged,
    /// The file lacks the tag and adding is off.
    Missing,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct PreviewRow {
    pub file: String,
    pub old: Option<String>,
    pub new: Option<String>,
    pub status: RowStatus,
    element: Option<TagElement>,
}

#[derive(Debug, Clone)]
pub struct Params<'a> {
    pub tag: Tag,
    pub vr: Option<VR>,
    pub files: &'a [String],
    pub mode: ValueMode,
    pub order: Order,
    pub value: &'a str,
    pub start: &'a str,
    pub step: &'a str,
    pub add_missing: bool,
}

/// One row per file in `params.files` (for a sequence in the chosen order), computed from the values before the edit.
pub fn compute_preview(data: &DicomData, params: &Params) -> Result<Vec<PreviewRow>, String> {
    let kind = params.vr.map_or(ValueKind::Other, value_kind);
    let generator = Generator::new(params, kind)?;
    let mut files: Vec<&str> = params.files.iter().map(String::as_str).collect();
    if params.mode == ValueMode::Sequence {
        sort_files(data, &mut files, params.order);
    }
    let mut index = 0;
    let rows = files
        .into_iter()
        .map(|file| {
            let row = |status, old, new, element| PreviewRow {
                file: file.to_string(),
                old,
                new,
                status,
                element,
            };
            let Some(dataset) = data.dataset(file) else {
                return row(RowStatus::Error("file not loaded".to_string()), None, None, None);
            };
            let old = dataset.element(params.tag).ok();
            let old_text = old.map(dicom::get_value_string);
            if let Some(old) = old
                && (!matches!(old.value(), DicomValue::Primitive(_)) || !is_editable_vr(old.vr()))
            {
                return row(
                    RowStatus::Error(format!("{} values cannot be edited", old.vr())),
                    old_text,
                    None,
                    None,
                );
            }
            if old.is_none() && !params.add_missing {
                return row(RowStatus::Missing, None, None, None);
            }
            let Some(vr) = old.map(|old| old.vr()).or(params.vr) else {
                return row(
                    RowStatus::Error("unknown VR, no file in scope has this tag".to_string()),
                    None,
                    None,
                    None,
                );
            };
            let text = generator.value(index, dataset, vr);
            index += 1;
            let value = match text.and_then(|text| {
                let value = tag_edit::build_value(vr, std::slice::from_ref(&text))?;
                tag_edit::check_in_dataset(params.tag, vr, &text, &value, dataset)?;
                Ok(value)
            }) {
                Ok(value) => value,
                Err(msg) => return row(RowStatus::Error(msg), old_text, None, None),
            };
            let element = DataElement::new(params.tag, vr, value);
            let new_text = Some(dicom::get_value_string(&element));
            let status = match old {
                None => RowStatus::Added,
                Some(old) if old.vr() == vr && same_value(old.value(), element.value()) => RowStatus::Unchanged,
                Some(_) => RowStatus::Changed,
            };
            row(status, old_text, new_text, Some(element))
        })
        .collect();
    Ok(rows)
}

fn same_value(old: &DicomValue<InMemDicomObject>, new: &DicomValue<InMemDicomObject>) -> bool {
    match (old, new) {
        (DicomValue::Primitive(old), DicomValue::Primitive(new)) => {
            let trim = |value: &PrimitiveValue| value.to_str().trim_end_matches(['\0', ' ']).to_string();
            trim(old) == trim(new)
        }
        _ => false,
    }
}

enum Generator<'a> {
    Same(&'a str),
    /// One start and step per value of a multi-valued element.
    IntegerSequence {
        start: Vec<i64>,
        step: Vec<i64>,
    },
    DecimalSequence {
        start: Vec<f64>,
        step: Vec<f64>,
    },
    TextSequence {
        template: &'a str,
        start: i64,
        step: i64,
    },
    SlicePosition,
}

impl<'a> Generator<'a> {
    fn new(params: &Params<'a>, kind: ValueKind) -> Result<Self, String> {
        let integer = |name: &str, text: &str| text.trim().parse::<i64>().map_err(|_| format!("{name}: enter an integer"));
        let decimal = |name: &str, text: &str| {
            text.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| format!("{name}: enter a number"))
        };
        fn list<T>(name: &str, text: &str, parse: impl Fn(&str, &str) -> Result<T, String>) -> Result<Vec<T>, String> {
            text.split('\\').map(|value| parse(name, value)).collect()
        }
        fn same_count<T>(start: Vec<T>, step: Vec<T>) -> Result<(Vec<T>, Vec<T>), String> {
            if start.len() == step.len() {
                Ok((start, step))
            } else {
                Err(format!(
                    "Start has {} value{}, Step {}; both need one per value",
                    start.len(),
                    plural(start.len()),
                    step.len()
                ))
            }
        }
        Ok(match (params.mode, kind) {
            (ValueMode::Same, _) => Generator::Same(params.value),
            (ValueMode::Sequence, ValueKind::Integer) => {
                let (start, step) = same_count(list("Start", params.start, integer)?, list("Step", params.step, integer)?)?;
                Generator::IntegerSequence { start, step }
            }
            (ValueMode::Sequence, ValueKind::Decimal) => {
                let (start, step) = same_count(list("Start", params.start, decimal)?, list("Step", params.step, decimal)?)?;
                Generator::DecimalSequence { start, step }
            }
            (ValueMode::Sequence, ValueKind::Text) if params.value.contains(COUNTER) => Generator::TextSequence {
                template: params.value,
                start: integer("Start", params.start)?,
                step: integer("Step", params.step)?,
            },
            (ValueMode::Sequence, ValueKind::Text) => return Err(format!("Value: put {COUNTER} where the counter goes")),
            (ValueMode::SlicePosition, ValueKind::Decimal) => Generator::SlicePosition,
            (mode, _) => return Err(format!("{} is not available for this VR", mode.label())),
        })
    }

    fn value(&self, index: usize, dataset: &InMemDicomObject, vr: VR) -> Result<String, String> {
        let max_len = (vr == VR::DS).then_some(DS_MAX_LEN);
        let counter = |start: i64, step: i64| {
            i64::try_from(index)
                .ok()
                .and_then(|i| step.checked_mul(i))
                .and_then(|offset| start.checked_add(offset))
                .ok_or_else(|| "value out of range".to_string())
        };
        let join = |values: Result<Vec<String>, String>| values.map(|values| values.join("\\"));
        match self {
            Generator::Same(text) => Ok(text.to_string()),
            Generator::IntegerSequence { start, step } => join(
                start
                    .iter()
                    .zip(step)
                    .map(|(&start, &step)| counter(start, step).map(|v| v.to_string()))
                    .collect(),
            ),
            Generator::DecimalSequence { start, step } => join(
                start
                    .iter()
                    .zip(step)
                    .map(|(start, step)| format_decimal(start + index as f64 * step, max_len))
                    .collect(),
            ),
            Generator::TextSequence { template, start, step } => Ok(template.replace(COUNTER, &counter(*start, *step)?.to_string())),
            Generator::SlicePosition => slice_position(dataset)
                .ok_or_else(|| "no ImagePositionPatient/ImageOrientationPatient".to_string())
                .and_then(|v| format_decimal(v, max_len)),
        }
    }
}

/// Shortest decimal text of `value` with at most 10 decimals (no float noise like `0.30000000000000004`), shortened to
/// `max_len` characters by dropping decimals if needed.
pub fn format_decimal(value: f64, max_len: Option<usize>) -> Result<String, String> {
    for decimals in (0..=MAX_DECIMALS).rev() {
        let mut text = format!("{value:.decimals$}");
        if text.contains('.') {
            text = text.trim_end_matches('0').trim_end_matches('.').to_string();
        }
        if text == "-0" {
            text = "0".to_string();
        }
        if max_len.is_none_or(|max_len| text.len() <= max_len) {
            return Ok(text);
        }
    }
    Err(format!("{value} does not fit into {} characters", max_len.unwrap_or_default()))
}

/// The position of the slice along its normal, which is what SliceLocation usually holds.
pub fn slice_position(dataset: &InMemDicomObject) -> Option<f64> {
    let floats = |tag| dataset.element(tag).ok()?.to_multi_float64().ok();
    let position = floats(tags::IMAGE_POSITION_PATIENT)?;
    let orientation = floats(tags::IMAGE_ORIENTATION_PATIENT)?;
    let ([x, y, z], [rx, ry, rz, cx, cy, cz]) = (position.as_slice(), orientation.as_slice()) else {
        return None;
    };
    let normal = [ry * cz - rz * cy, rz * cx - rx * cz, rx * cy - ry * cx];
    Some(x * normal[0] + y * normal[1] + z * normal[2])
}

fn sort_files(data: &DicomData, files: &mut [&str], order: Order) {
    match order {
        Order::Tree => {}
        Order::InstanceNumber => files.sort_by_cached_key(|&file| {
            let number = data
                .dataset(file)
                .and_then(|ds| ds.element(tags::INSTANCE_NUMBER).ok()?.to_int::<i64>().ok());
            (number.is_none(), number, file)
        }),
        Order::SlicePosition => {
            let position = |file: &str| data.dataset(file).and_then(|ds| slice_position(ds));
            let mut keyed: Vec<_> = files.iter().map(|&file| (position(file), file)).collect();
            keyed.sort_by(|(a, file_a), (b, file_b)| match (a, b) {
                (Some(a), Some(b)) => a.total_cmp(b).then(file_a.cmp(file_b)),
                _ => a.is_none().cmp(&b.is_none()).then(file_a.cmp(file_b)),
            });
            for (slot, (_, file)) in files.iter_mut().zip(keyed) {
                *slot = file;
            }
        }
    }
}

fn is_settable_entry(entry: tag_search::Entry) -> bool {
    let group = entry.tag.inner().group();
    group != 0x0002 && group != 0xFFFE && entry.vr.exact().is_some_and(is_editable_vr)
}

/// The keywords a fuzzy tag input matches (empty for hex tags and exact keywords).
pub fn tag_matches(text: &str) -> Vec<&'static str> {
    tag_search::matches(text, is_settable_entry)
}

/// Resolves `gggg,eeee`, `(gggg,eeee)`, `ggggeeee` or a dictionary keyword (case-insensitive and fuzzy, see
/// `tag_search`); the VR comes from the dictionary (`None` for tags it does not know).
pub fn resolve_tag(text: &str) -> Result<(Tag, Option<VR>, String), String> {
    let text = text.trim();
    let dict = StandardDataDictionary;
    let (tag, entry) = match tag_edit::parse_tag(text) {
        Ok(tag) => (tag, dict.by_tag(tag)),
        Err(_) => {
            let entry = tag_search::lookup(text, is_settable_entry)
                .ok_or_else(|| format!("unknown tag or keyword {text:?}, enter (gggg,eeee) or a keyword"))?;
            (entry.tag.inner(), Some(entry))
        }
    };
    if tag.group() == 0x0002 || tag.group() == 0xFFFE {
        return Err(format!("{tag} cannot be set in the dataset"));
    }
    let name = entry.map_or("<unknown>", |entry| entry.alias).to_string();
    let vr = match entry {
        Some(entry) => Some(entry.vr.exact().ok_or_else(|| format!("{name} has no unambiguous VR"))?),
        None => None,
    };
    if let Some(vr) = vr
        && !is_editable_vr(vr)
    {
        return Err(format!("{name} has VR {vr}, which cannot be edited"));
    }
    Ok((tag, vr, name))
}

/// Keys of the files below `id` in tree order: file nodes, and the files of element nodes outside file subtrees.
pub fn file_keys_under(tree: &tree_widget::TreeWidget, id: tree_widget::Id) -> Vec<String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        let Some(node) = tree.nodes.get(current) else { continue };
        let file = node.file.as_ref().or(node.source.as_ref().map(|source| &source.filename));
        match file {
            Some(file) => {
                if seen.insert(file.clone()) {
                    files.push(file.to_string());
                }
            }
            None => stack.extend(node.children.iter().rev()),
        }
    }
    files
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Tag,
    Scope,
    Mode,
    Value,
    /// A component of a person name value, replacing `Value`.
    NamePart(usize),
    Start,
    Step,
    Order,
    AddMissing,
}

#[derive(Debug)]
pub enum State {
    Editing,
    Canceled,
    Apply(BatchEditCmd),
    /// The scope was set to [`Scope::ThisFile`]; carries the value typed so far.
    ThisFile(String),
}

#[derive(Debug)]
pub struct MultiEdit {
    target: Result<TargetTag, String>,
    /// Only for a selection without a tag: the tag is typed in.
    tag_input: Option<TextArea<'static>>,
    tag_matches: Vec<&'static str>,
    tag_choice: usize,
    scopes: Vec<ScopeOption>,
    scope_index: usize,
    mode: ValueMode,
    order: Order,
    value: TextArea<'static>,
    /// Replaces `value` for PN targets whose value fits the component fields.
    person_name: Option<PersonNameFields>,
    /// Why a PN value is edited as raw text.
    raw_person_name: Option<&'static str>,
    start: TextArea<'static>,
    step: TextArea<'static>,
    add_missing: bool,
    focus: Field,
    scroll: usize,
    preview: Result<Vec<PreviewRow>, String>,
    message: Option<String>,
}

fn text_area(text: &str) -> TextArea<'static> {
    let mut text_area = TextArea::new(vec![text.to_string()]);
    text_area.move_cursor(ratatui_textarea::CursorMove::End);
    text_area.set_cursor_line_style(Style::default());
    text_area
}

fn text_of(text_area: &TextArea) -> String {
    text_area.lines().first().cloned().unwrap_or_default()
}

impl MultiEdit {
    /// `element`: the selected element (or the first of a tag header); `None` lets the user type the tag.
    pub fn new(element: Option<&TagElement>, scopes: Vec<ScopeOption>, data: &DicomData) -> Self {
        let initial_value = element.map(dicom::get_editable_value_string).unwrap_or_default();
        let initial_value = initial_value.lines().next().unwrap_or_default().trim();
        let target = match element {
            Some(element) => Ok(TargetTag {
                tag: element.header().tag,
                vr: Some(element.vr()),
                name: dicom::get_tag_name(element).to_string(),
                multi_valued: element.value().multiplicity() > 1,
            }),
            None => Err("enter a tag as (gggg,eeee) or a keyword".to_string()),
        };
        let start = match target.as_ref().ok().and_then(|target| target.vr).map(value_kind) {
            Some(ValueKind::Integer) if initial_value.parse::<i64>().is_ok() => initial_value,
            Some(ValueKind::Decimal) if initial_value.parse::<f64>().is_ok() => initial_value,
            _ => "1",
        };
        let mut multi_edit = Self {
            tag_input: element.is_none().then(|| text_area("")),
            tag_matches: Vec::new(),
            tag_choice: 0,
            focus: if element.is_none() { Field::Tag } else { Field::Mode },
            target,
            scopes: unique_scopes(scopes),
            scope_index: 0,
            mode: ValueMode::Same,
            order: Order::InstanceNumber,
            value: text_area(initial_value),
            person_name: None,
            raw_person_name: None,
            start: text_area(start),
            step: text_area("1"),
            add_missing: true,
            scroll: 0,
            preview: Ok(Vec::new()),
            message: None,
        };
        multi_edit.prefill_multi_valued_sequence(data);
        multi_edit.sync_person_name();
        multi_edit.update_preview(data);
        multi_edit
    }

    /// Opened from the single edit popup: starts with `scope_index` and the value typed there, focus on the value.
    pub fn continuing_edit(mut self, scope_index: usize, value: &str, data: &DicomData) -> Self {
        self.scope_index = scope_index.min(self.scopes.len().saturating_sub(1));
        self.value = text_area(value);
        self.person_name = None;
        self.raw_person_name = None;
        self.sync_person_name();
        self.focus = self.value_fields()[0];
        if let (Field::NamePart(part), Some(fields)) = (self.focus, self.person_name.as_mut()) {
            fields.set_focus(part);
        }
        self.prefill_multi_valued_sequence(data);
        self.update_preview(data);
        self
    }

    /// For a multi-valued numeric target: Start is the value of the first file in sequence order, Step zeros.
    fn prefill_multi_valued_sequence(&mut self, data: &DicomData) {
        let Ok(target) = &self.target else { return };
        if !target.multi_valued || !matches!(self.kind(), ValueKind::Integer | ValueKind::Decimal) {
            return;
        }
        let mut files: Vec<&str> = self.files().iter().map(String::as_str).collect();
        sort_files(data, &mut files, self.order);
        let Some(element) = files.iter().find_map(|file| data.dataset(file)?.element(target.tag).ok()) else {
            return;
        };
        let values: Vec<String> = element
            .to_multi_str()
            .map(|values| values.iter().map(|v| v.trim().to_string()).collect())
            .unwrap_or_default();
        if values.len() < 2 {
            return;
        }
        self.start = text_area(&values.join("\\"));
        self.step = text_area(&vec!["0"; values.len()].join("\\"));
    }

    /// Switches the value between the PN component fields and the raw text field to match the target's VR.
    fn sync_person_name(&mut self) {
        let is_pn = self.target.as_ref().is_ok_and(|target| target.vr == Some(VR::PN));
        match (is_pn, self.person_name.take()) {
            (true, Some(fields)) => self.person_name = Some(fields),
            (true, None) => match PersonNameFields::new(&text_of(&self.value)) {
                Ok(fields) => {
                    self.person_name = Some(fields);
                    self.raw_person_name = None;
                }
                Err(reason) => self.raw_person_name = Some(reason),
            },
            (false, fields) => {
                if let Some(fields) = fields {
                    self.value = text_area(&fields.value());
                }
                self.raw_person_name = None;
            }
        }
    }

    fn value_text(&self) -> String {
        match &self.person_name {
            Some(fields) => fields.value(),
            None => text_of(&self.value),
        }
    }

    fn value_fields(&self) -> Vec<Field> {
        if self.person_name.is_some() {
            (0..person_name::COMPONENTS).map(Field::NamePart).collect()
        } else {
            vec![Field::Value]
        }
    }

    fn files(&self) -> &[String] {
        self.scopes.get(self.scope_index).map_or(&[], |option| option.files.as_slice())
    }

    fn kind(&self) -> ValueKind {
        self.target
            .as_ref()
            .ok()
            .and_then(|target| target.vr)
            .map_or(ValueKind::Other, value_kind)
    }

    fn modes(&self) -> Vec<ValueMode> {
        let multi_valued = self.target.as_ref().is_ok_and(|target| target.multi_valued);
        let mut modes = vec![ValueMode::Same];
        match self.kind() {
            ValueKind::Integer => modes.push(ValueMode::Sequence),
            ValueKind::Text if !multi_valued => modes.push(ValueMode::Sequence),
            ValueKind::Decimal if multi_valued => modes.push(ValueMode::Sequence),
            ValueKind::Decimal => modes.extend([ValueMode::Sequence, ValueMode::SlicePosition]),
            ValueKind::Text | ValueKind::Other => {}
        }
        modes
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        if self.tag_input.is_some() {
            fields.push(Field::Tag);
        }
        if self.scopes.len() > 1 {
            fields.push(Field::Scope);
        }
        fields.push(Field::Mode);
        match self.mode {
            ValueMode::Same => fields.extend(self.value_fields()),
            ValueMode::Sequence => {
                if self.kind() == ValueKind::Text {
                    fields.extend(self.value_fields());
                }
                fields.extend([Field::Start, Field::Step, Field::Order]);
            }
            ValueMode::SlicePosition => {}
        }
        fields.push(Field::AddMissing);
        fields
    }

    fn focused_text_area(&mut self) -> Option<&mut TextArea<'static>> {
        match self.focus {
            Field::Tag => self.tag_input.as_mut(),
            Field::Value => Some(&mut self.value),
            Field::Start => Some(&mut self.start),
            Field::Step => Some(&mut self.step),
            _ => None,
        }
    }

    /// Vim keys mirror the arrow keys outside text fields; Ctrl+n/p scroll the preview everywhere.
    pub fn handle_key_event(&mut self, key_event: KeyEvent, data: &DicomData) -> State {
        let ctrl = key_event.modifiers.contains(KeyModifiers::CONTROL);
        let vim = !key_event.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && self.is_choice_focused();
        match key_event.code {
            KeyCode::Esc => return State::Canceled,
            KeyCode::Enter | KeyCode::Char('\n' | '\r') if self.has_tag_match() => self.accept_tag_match(data),
            KeyCode::Char('m') if ctrl && self.has_tag_match() => self.accept_tag_match(data),
            KeyCode::Enter | KeyCode::Char('\n' | '\r') => return self.try_apply(data),
            KeyCode::Char('m') if ctrl => return self.try_apply(data),
            KeyCode::Tab => {
                self.accept_tag_match(data);
                self.move_focus(1);
            }
            KeyCode::BackTab => {
                self.accept_tag_match(data);
                self.move_focus(-1);
            }
            KeyCode::Char('p') | KeyCode::Up if self.choosing_tag() && (ctrl || key_event.code == KeyCode::Up) => {
                self.choose_tag_match(-1, data)
            }
            KeyCode::Char('n') | KeyCode::Down if self.choosing_tag() && (ctrl || key_event.code == KeyCode::Down) => {
                self.choose_tag_match(1, data)
            }
            KeyCode::Char('p') if ctrl => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char('n') if ctrl => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Char('k') if vim => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char('j') if vim => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(PAGE_ROWS),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(PAGE_ROWS),
            KeyCode::Char('h') if vim => self.cycle_choice(-1),
            KeyCode::Char('l') if vim => self.cycle_choice(1),
            KeyCode::Left if self.is_choice_focused() => self.cycle_choice(-1),
            KeyCode::Right | KeyCode::Char(' ') if self.is_choice_focused() => self.cycle_choice(1),
            _ if matches!(self.focus, Field::NamePart(_)) => {
                let Some(fields) = self.person_name.as_mut() else {
                    return State::Editing;
                };
                if !fields.handle_key(key_event) {
                    return State::Editing;
                }
            }
            _ => {
                let Some(text_area) = self.focused_text_area() else {
                    return State::Editing;
                };
                if !text_area.input(Input::from(key_event)) {
                    return State::Editing;
                }
                if self.focus == Field::Tag {
                    self.update_target(data);
                }
            }
        }
        if self
            .scopes
            .get(self.scope_index)
            .is_some_and(|option| option.scope == Scope::ThisFile)
        {
            return State::ThisFile(self.value_text());
        }
        self.update_preview(data);
        State::Editing
    }

    /// Inserts the first line of `text` into the focused text field.
    pub fn handle_paste(&mut self, text: &str, data: &DicomData) {
        if let (Field::NamePart(_), Some(fields)) = (self.focus, self.person_name.as_mut()) {
            let result = fields.handle_paste(text);
            self.update_preview(data);
            self.message = result.err();
            return;
        }
        let first_line = text.lines().next().unwrap_or_default().to_string();
        let Some(text_area) = self.focused_text_area() else { return };
        text_area.insert_str(first_line);
        if self.focus == Field::Tag {
            self.update_target(data);
        }
        self.update_preview(data);
    }

    /// The tag field is focused and its input matches several keywords: ctrl+n/p and ↑/↓ choose among them.
    fn choosing_tag(&self) -> bool {
        self.focus == Field::Tag && self.tag_matches.len() > 1
    }

    fn is_choice_focused(&self) -> bool {
        matches!(self.focus, Field::Scope | Field::Mode | Field::Order | Field::AddMissing)
    }

    fn move_focus(&mut self, delta: isize) {
        let fields = self.fields();
        let index = fields.iter().position(|&field| field == self.focus).unwrap_or(0);
        self.focus = fields[(index as isize + delta).rem_euclid(fields.len() as isize) as usize];
        if let (Field::NamePart(part), Some(fields)) = (self.focus, self.person_name.as_mut()) {
            fields.set_focus(part);
        }
        if let Some(input) = self.tag_input.as_mut() {
            if self.focus == Field::Tag {
                input.select_all();
            } else {
                input.cancel_selection();
            }
        }
    }

    fn has_tag_match(&self) -> bool {
        self.focus == Field::Tag && !self.tag_matches.is_empty()
    }

    /// Replaces a fuzzy tag input with the chosen keyword.
    fn accept_tag_match(&mut self, data: &DicomData) {
        if !self.has_tag_match() {
            return;
        }
        let keyword = self.tag_matches[self.tag_choice];
        self.tag_input = Some(text_area(keyword));
        self.update_target(data);
    }

    fn cycle_choice(&mut self, delta: isize) {
        let step = |index: usize, len: usize| (index as isize + delta).rem_euclid(len.max(1) as isize) as usize;
        match self.focus {
            Field::Scope => {
                self.scope_index = step(self.scope_index, self.scopes.len());
                self.scroll = 0;
            }
            Field::Mode => {
                let modes = self.modes();
                let index = modes.iter().position(|&mode| mode == self.mode).unwrap_or(0);
                self.mode = modes[step(index, modes.len())];
            }
            Field::Order => {
                let index = Order::ALL.iter().position(|&order| order == self.order).unwrap_or(0);
                self.order = Order::ALL[step(index, Order::ALL.len())];
            }
            Field::AddMissing => self.add_missing = !self.add_missing,
            _ => {}
        }
    }

    fn update_target(&mut self, data: &DicomData) {
        let text = self.tag_input.as_ref().map(text_of).unwrap_or_default();
        self.tag_matches = tag_matches(&text);
        self.tag_choice = 0;
        self.resolve_target(&text, data);
    }

    fn choose_tag_match(&mut self, delta: isize, data: &DicomData) {
        self.tag_choice = tag_search::step_choice(self.tag_choice, delta, self.tag_matches.len());
        let text = self.tag_input.as_ref().map(text_of).unwrap_or_default();
        self.resolve_target(&text, data);
    }

    fn resolve_target(&mut self, text: &str, data: &DicomData) {
        let text = self.tag_matches.get(self.tag_choice).copied().unwrap_or(text);
        self.target = resolve_tag(text).and_then(|(tag, vr, name)| {
            let existing = self.files().iter().find_map(|file| data.dataset(file)?.element(tag).ok());
            if let Some(existing) = existing
                && !is_editable_vr(existing.vr())
            {
                return Err(format!("{name} has VR {}, which cannot be edited", existing.vr()));
            }
            Ok(TargetTag {
                tag,
                vr: existing.map(|existing| existing.vr()).or(vr),
                name,
                multi_valued: existing.is_some_and(|existing| existing.value().multiplicity() > 1),
            })
        });
        self.add_missing = self.target.as_ref().is_ok_and(|target| target.vr.is_some());
        if !self.modes().contains(&self.mode) {
            self.mode = ValueMode::Same;
        }
        self.prefill_multi_valued_sequence(data);
        self.sync_person_name();
    }

    fn update_preview(&mut self, data: &DicomData) {
        self.message = None;
        let Ok(target) = &self.target else {
            self.preview = Ok(Vec::new());
            return;
        };
        let (value, start, step) = (self.value_text(), text_of(&self.start), text_of(&self.step));
        let params = Params {
            tag: target.tag,
            vr: target.vr,
            files: self.files(),
            mode: self.mode,
            order: self.order,
            value: &value,
            start: &start,
            step: &step,
            add_missing: self.add_missing,
        };
        self.preview = compute_preview(data, &params);
    }

    fn try_apply(&mut self, data: &DicomData) -> State {
        let (target, rows) = match (&self.target, &self.preview) {
            (Err(msg), _) | (_, Err(msg)) => {
                self.message = Some(msg.clone());
                return State::Editing;
            }
            (Ok(target), Ok(rows)) => (target, rows),
        };
        let errors = rows.iter().filter(|row| matches!(row.status, RowStatus::Error(_))).count();
        if errors > 0 {
            self.message = Some(format!("{errors} file{} with errors, nothing applied", plural(errors)));
            return State::Editing;
        }
        let changes: Vec<ElementChange> = rows
            .iter()
            .filter(|row| matches!(row.status, RowStatus::Changed | RowStatus::Added))
            .map(|row| ElementChange {
                filename: row.file.clone(),
                tag: target.tag,
                old: data.dataset(&row.file).and_then(|ds| ds.element(target.tag).ok().cloned()),
                new: row.element.clone(),
            })
            .collect();
        if changes.is_empty() {
            self.message = Some("nothing to change".to_string());
            return State::Editing;
        }
        let label = format!("{} in {} file{}", target.tag, changes.len(), plural(changes.len()));
        State::Apply(BatchEditCmd::new(label, changes))
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        let width = (area.width as f32 * 0.8) as u16;
        let height = (area.height as f32 * 0.7) as u16;
        let popup_area = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        Clear.render(popup_area, buf);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(theme::accent())
            .style(theme::base())
            .padding(Padding::horizontal(1))
            .title(Line::from(theme::chip("Multi-Edit")))
            .title_bottom(
                Line::from(theme::key_hints(&[
                    ("enter", "apply"),
                    ("tab", "field"),
                    ("←/→ h/l", "choose"),
                    ("↑/↓ j/k ctrl+n/p", "scroll"),
                    ("esc", "cancel"),
                ]))
                .right_aligned(),
            );
        let inner = block.inner(popup_area);
        block.render(popup_area, buf);

        let fields = self.fields();
        let mut rows: Vec<Field> = Vec::new();
        rows.push(Field::Tag);
        rows.extend(fields.iter().copied().filter(|&field| field != Field::Tag));
        let form_height = rows.len() as u16 + 2;
        let [form_area, summary_area, preview_area] =
            Layout::vertical([Constraint::Length(form_height), Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
        let form_rows = Layout::vertical(vec![Constraint::Length(1); rows.len() + 2]).split(form_area);
        for (i, &field) in rows.iter().enumerate() {
            self.render_field(field, form_rows[i], buf);
        }
        if let Some(message) = self.message.clone().or_else(|| self.target.as_ref().err().cloned()) {
            Line::from(Span::styled(format!("✗ {message}"), Style::default().fg(theme::RED))).render(form_rows[rows.len()], buf);
        } else if let Some(reason) = self.raw_person_name {
            Span::styled(format!("Person name edited as raw text, it has {reason}"), theme::muted()).render(form_rows[rows.len()], buf);
        }
        self.render_preview(summary_area, preview_area, buf);
    }

    fn render_field(&self, field: Field, area: Rect, buf: &mut Buffer) {
        let focused = self.focus == field;
        let label_text = match field {
            Field::Tag => "Tag",
            Field::Scope => "Scope",
            Field::Mode => "Mode",
            Field::Value if self.mode == ValueMode::Sequence => "Template",
            Field::Value => "Value",
            Field::NamePart(part) => person_name::LABELS[part],
            Field::Start => "Start",
            Field::Step => "Step",
            Field::Order => "Order",
            Field::AddMissing => "Add missing",
        };
        let label_style = if focused {
            theme::accent().add_modifier(Modifier::BOLD)
        } else {
            theme::muted()
        };
        let [label_area, value_area] = Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Fill(1)]).areas(area);
        Span::styled(label_text, label_style).render(label_area, buf);
        let value_style = Style::default().fg(theme::FG);
        let choice = |text: String| {
            if focused {
                Line::from(vec![
                    Span::styled("‹ ", theme::accent()),
                    Span::styled(text, value_style),
                    Span::styled(" ›", theme::accent()),
                ])
            } else {
                Line::from(Span::styled(text, value_style))
            }
        };
        let render_text_area = |text_area: &TextArea<'static>, buf: &mut Buffer| {
            let mut text_area = text_area.clone();
            let style = if focused {
                Style::default().fg(theme::FG).bg(theme::SURFACE)
            } else {
                value_style
            };
            text_area.set_style(style);
            if !focused {
                text_area.set_cursor_style(style);
            }
            text_area.render(value_area, buf);
        };
        match field {
            Field::Tag => match (&self.tag_input, &self.target) {
                (Some(input), _) => {
                    let [input_area, info_area] = Layout::horizontal([Constraint::Length(24), Constraint::Fill(1)]).areas(value_area);
                    let mut input = input.clone();
                    input.set_style(if focused {
                        Style::default().fg(theme::FG).bg(theme::SURFACE)
                    } else {
                        value_style
                    });
                    input.render(input_area, buf);
                    if let Ok(target) = &self.target {
                        let mut line = target_line(target);
                        line.spans.extend(tag_search::match_spans(&self.tag_matches, self.tag_choice));
                        line.render(info_area, buf);
                    }
                }
                (None, Ok(target)) => target_line(target).render(value_area, buf),
                (None, Err(_)) => {}
            },
            Field::Scope => choice(self.scopes[self.scope_index].label()).render(value_area, buf),
            Field::Mode => choice(self.mode.label().to_string()).render(value_area, buf),
            Field::Order => choice(self.order.label().to_string()).render(value_area, buf),
            Field::AddMissing => choice(if self.add_missing { "[x]" } else { "[ ]" }.to_string()).render(value_area, buf),
            Field::Value => render_text_area(&self.value, buf),
            Field::NamePart(part) => {
                if let Some(fields) = &self.person_name {
                    fields.render_field(part, value_area, buf, focused);
                }
            }
            Field::Start => render_text_area(&self.start, buf),
            Field::Step => render_text_area(&self.step, buf),
        }
    }

    fn render_preview(&mut self, summary_area: Rect, area: Rect, buf: &mut Buffer) {
        let rows = match &self.preview {
            Ok(rows) => rows,
            Err(msg) => {
                Line::from(Span::styled(format!("✗ {msg}"), Style::default().fg(theme::RED))).render(summary_area, buf);
                return;
            }
        };
        let count = |f: fn(&RowStatus) -> bool| rows.iter().filter(|row| f(&row.status)).count();
        let changed = count(|status| *status == RowStatus::Changed);
        let added = count(|status| *status == RowStatus::Added);
        let errors = count(|status| matches!(status, RowStatus::Error(_)));
        let skipped = rows.len() - changed - added - errors;
        let mut summary = format!(
            "{} file{} · {changed} changed · {added} added · {skipped} skipped",
            rows.len(),
            plural(rows.len())
        );
        if errors > 0 {
            summary += &format!(" · {errors} with errors");
        }
        Line::from(Span::styled(summary, theme::muted().add_modifier(Modifier::BOLD))).render(summary_area, buf);

        self.scroll = self.scroll.min(rows.len().saturating_sub(area.height as usize));
        let file_width = rows.iter().map(|row| row.file.chars().count()).max().unwrap_or(0).min(40);
        for (y, row) in (area.top()..area.bottom()).zip(rows.iter().skip(self.scroll)) {
            let row_area = Rect { y, height: 1, ..area };
            preview_line(row, file_width).render(row_area, buf);
        }
    }
}

fn target_line(target: &TargetTag) -> Line<'static> {
    let vr = target.vr.map_or("VR unknown".to_string(), |vr| vr.to_string().to_string());
    Line::from(vec![
        Span::styled(target.tag.to_string(), Style::default().fg(theme::FG)),
        Span::raw("  "),
        Span::styled(target.name.clone(), Style::default().fg(theme::FG).add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        Span::styled(vr, theme::accent()),
    ])
}

fn preview_line(row: &PreviewRow, file_width: usize) -> Line<'static> {
    let file = format!("{:<file_width$}  ", theme::truncate_with_ellipsis(&row.file, file_width));
    let old = row.old.clone().unwrap_or_else(|| "–".to_string());
    let new = row.new.clone().unwrap_or_default();
    let (marker, detail, style) = match &row.status {
        RowStatus::Changed => (" ", format!("{old} → {new}"), Style::default().fg(theme::FG)),
        RowStatus::Added => ("+", format!("{new} (added)"), Style::default().fg(theme::VALUE)),
        RowStatus::Unchanged => ("=", format!("{old} (unchanged)"), theme::muted()),
        RowStatus::Missing => ("-", "missing (skipped)".to_string(), theme::muted()),
        RowStatus::Error(msg) => ("✗", msg.clone(), Style::default().fg(theme::RED)),
    };
    Line::from(vec![
        Span::styled(format!("{marker} "), style),
        Span::styled(file, theme::muted()),
        Span::styled(detail, style),
    ])
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::PrimitiveValue;

    fn element(tag: Tag, vr: VR, value: &str) -> TagElement {
        DataElement::new(tag, vr, PrimitiveValue::Strs(value.split('\\').map(String::from).collect()))
    }

    /// Axial slices; `None` leaves the element out.
    fn slice(instance: Option<&str>, z: f64, location: Option<&str>) -> dicom_object::FileDicomObject<InMemDicomObject> {
        let mut elements = vec![
            element(tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3"),
            element(tags::IMAGE_POSITION_PATIENT, VR::DS, &format!("0\\0\\{z}")),
            element(tags::IMAGE_ORIENTATION_PATIENT, VR::DS, "1\\0\\0\\0\\1\\0"),
            DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(512_u16)),
            element(tags::MANUFACTURER, VR::LO, "Acme"),
        ];
        elements.extend(instance.map(|value| element(tags::INSTANCE_NUMBER, VR::IS, value)));
        elements.extend(location.map(|value| element(tags::SLICE_LOCATION, VR::DS, value)));
        DicomData::test_dataset(elements)
    }

    fn series_data() -> DicomData {
        DicomData::from_datasets(
            true,
            vec![
                ("a.dcm", slice(Some("3"), 5.0, Some("5"))),
                ("b.dcm", slice(Some("1"), -2.5, Some("1"))),
                ("c.dcm", slice(Some("2"), 1.0, Some("1"))),
                ("d.dcm", slice(None, 10.0, None)),
            ],
        )
    }

    fn files() -> Vec<String> {
        ["a.dcm", "b.dcm", "c.dcm", "d.dcm"].map(String::from).to_vec()
    }

    fn params<'a>(tag: Tag, vr: VR, files: &'a [String], mode: ValueMode) -> Params<'a> {
        Params {
            tag,
            vr: Some(vr),
            files,
            mode,
            order: Order::InstanceNumber,
            value: "",
            start: "1",
            step: "1",
            add_missing: true,
        }
    }

    fn preview(params: &Params) -> Vec<(String, Option<String>, RowStatus)> {
        compute_preview(&series_data(), params)
            .unwrap()
            .into_iter()
            .map(|row| (row.file, row.new, row.status))
            .collect()
    }

    fn new_values(params: &Params) -> Vec<String> {
        preview(params).into_iter().map(|(_, new, _)| new.unwrap_or_default()).collect()
    }

    fn statuses(params: &Params) -> Vec<RowStatus> {
        preview(params).into_iter().map(|(_, _, status)| status).collect()
    }

    #[test]
    fn same_value_for_several_vrs() {
        let files = files();
        for (tag, vr, value) in [
            (tags::SLICE_LOCATION, VR::DS, "7.5"),
            (tags::ROWS, VR::US, "256"),
            (tags::MANUFACTURER, VR::LO, "Other"),
        ] {
            let params = Params {
                value,
                ..params(tag, vr, &files, ValueMode::Same)
            };
            assert_eq!(new_values(&params), [value; 4], "{vr}");
        }
        let rows = compute_preview(&series_data(), &params(tags::ROWS, VR::US, &files, ValueMode::Same)).unwrap();
        assert!(rows.iter().all(|row| row.status == RowStatus::Changed));
        let params = Params {
            value: "256",
            ..params(tags::ROWS, VR::US, &files, ValueMode::Same)
        };
        let rows = compute_preview(&series_data(), &params).unwrap();
        assert_eq!(
            rows[0].element.as_ref().unwrap().value().primitive(),
            Some(&PrimitiveValue::from(256_u16))
        );
    }

    #[test]
    fn text_is_checked_against_the_character_set_of_each_file() {
        let files = files();
        let params = Params {
            value: "Müller",
            ..params(tags::MANUFACTURER, VR::LO, &files, ValueMode::Same)
        };
        assert!(
            statuses(&params).iter().all(|status| matches!(status, RowStatus::Error(_))),
            "{:?}",
            statuses(&params)
        );
    }

    #[test]
    fn integer_sequence_in_instance_number_order_with_missing_values_last() {
        let files = files();
        let params = Params {
            start: "10",
            step: "-2",
            ..params(tags::INSTANCE_NUMBER, VR::IS, &files, ValueMode::Sequence)
        };
        let rows = preview(&params);
        let order: Vec<_> = rows.iter().map(|(file, _, _)| file.as_str()).collect();
        assert_eq!(order, ["b.dcm", "c.dcm", "a.dcm", "d.dcm"]);
        assert_eq!(new_values(&params), ["10", "8", "6", "4"]);
        assert_eq!(rows[3].2, RowStatus::Added);

        let fractional = Params {
            step: "0.5",
            ..params.clone()
        };
        assert_eq!(compute_preview(&series_data(), &fractional).unwrap_err(), "Step: enter an integer");
    }

    #[test]
    fn decimal_sequence_has_no_float_noise_and_fits_ds() {
        let files = files();
        let params = Params {
            start: "0.1",
            step: "0.1",
            order: Order::Tree,
            ..params(tags::SLICE_LOCATION, VR::DS, &files, ValueMode::Sequence)
        };
        assert_eq!(new_values(&params), ["0.1", "0.2", "0.3", "0.4"]);
        let negative = Params {
            start: "-1.25",
            step: "-0.25",
            ..params.clone()
        };
        assert_eq!(new_values(&negative), ["-1.25", "-1.5", "-1.75", "-2"]);
        let fd = Params {
            vr: Some(VR::FD),
            tag: tags::SLICE_THICKNESS,
            ..params.clone()
        };
        let rows = compute_preview(&series_data(), &fd).unwrap();
        assert_eq!(
            rows[2].element.as_ref().unwrap().value().primitive(),
            Some(&PrimitiveValue::from(0.3_f64))
        );

        assert_eq!(format_decimal(1.0 / 3.0, Some(16)).unwrap(), "0.3333333333");
        assert_eq!(format_decimal(-12345.678901234, Some(16)).unwrap(), "-12345.678901234");
        assert_eq!(format_decimal(-123_456_789.123_456, Some(16)).unwrap(), "-123456789.12346");
        assert_eq!(format_decimal(-0.0000000001, Some(16)).unwrap(), "-0.0000000001");
        assert_eq!(format_decimal(-0.00000000001, Some(16)).unwrap(), "0");
        assert!(format_decimal(1e20, Some(16)).is_err());
    }

    #[test]
    fn unsigned_underflow_is_a_row_error() {
        let files = files();
        let params = Params {
            start: "1",
            step: "-1",
            order: Order::Tree,
            ..params(tags::ROWS, VR::US, &files, ValueMode::Sequence)
        };
        let statuses = statuses(&params);
        assert_eq!(statuses[..2], [RowStatus::Changed, RowStatus::Changed]);
        assert!(
            matches!(&statuses[2], RowStatus::Error(msg) if msg.contains("[0, 65535]")),
            "{statuses:?}"
        );
    }

    #[test]
    fn text_sequence_substitutes_the_counter() {
        let files = files();
        let params = Params {
            value: "Slice {n}",
            start: "1",
            step: "1",
            order: Order::Tree,
            ..params(tags::MANUFACTURER, VR::LO, &files, ValueMode::Sequence)
        };
        assert_eq!(new_values(&params), ["Slice 1", "Slice 2", "Slice 3", "Slice 4"]);
        let without_counter = Params { value: "Slice", ..params };
        assert!(compute_preview(&series_data(), &without_counter).unwrap_err().contains("{n}"));
    }

    #[test]
    fn slice_position_mode_and_order() {
        let files = files();
        let slice_params = params(tags::SLICE_LOCATION, VR::DS, &files, ValueMode::SlicePosition);
        assert_eq!(new_values(&slice_params), ["5", "-2.5", "1", "10"]);
        assert_eq!(
            statuses(&slice_params),
            [RowStatus::Unchanged, RowStatus::Changed, RowStatus::Unchanged, RowStatus::Added]
        );

        let by_position = Params {
            order: Order::SlicePosition,
            ..params(tags::INSTANCE_NUMBER, VR::IS, &files, ValueMode::Sequence)
        };
        let order: Vec<_> = preview(&by_position).into_iter().map(|(file, _, _)| file).collect();
        assert_eq!(order, ["b.dcm", "c.dcm", "a.dcm", "d.dcm"]);
    }

    #[test]
    fn slice_position_projects_onto_the_slice_normal() {
        let dataset = |position: &str, orientation: &str| {
            DicomData::test_dataset(vec![
                element(tags::IMAGE_POSITION_PATIENT, VR::DS, position),
                element(tags::IMAGE_ORIENTATION_PATIENT, VR::DS, orientation),
            ])
        };
        assert_eq!(slice_position(&dataset("1\\2\\3", "1\\0\\0\\0\\1\\0")), Some(3.0));
        let half = std::f64::consts::FRAC_1_SQRT_2;
        let oblique = dataset("0\\4\\4", &format!("1\\0\\0\\0\\{half}\\{half}"));
        let position = slice_position(&oblique).unwrap();
        assert!((position - 0.0).abs() < 1e-9, "{position}");
        let oblique = dataset("0\\-4\\4", &format!("1\\0\\0\\0\\{half}\\{half}"));
        assert!((slice_position(&oblique).unwrap() - 8.0 * half).abs() < 1e-9);
        assert_eq!(slice_position(&dataset("1\\2", "1\\0\\0\\0\\1\\0")), None);
        assert_eq!(slice_position(&DicomData::test_dataset(vec![])), None);
    }

    #[test]
    fn missing_tag_is_added_or_skipped_and_unchanged_rows_are_detected() {
        let files = files();
        let params = Params {
            value: "1",
            ..params(tags::SLICE_LOCATION, VR::DS, &files, ValueMode::Same)
        };
        assert_eq!(
            statuses(&params),
            [RowStatus::Changed, RowStatus::Unchanged, RowStatus::Unchanged, RowStatus::Added]
        );
        let skip = Params {
            add_missing: false,
            ..params
        };
        assert_eq!(statuses(&skip)[3], RowStatus::Missing);
        let unknown_vr = Params { vr: None, ..skip.clone() };
        assert_eq!(statuses(&unknown_vr)[3], RowStatus::Missing);
        let unknown_vr = Params {
            add_missing: true,
            ..unknown_vr
        };
        assert!(matches!(&statuses(&unknown_vr)[3], RowStatus::Error(msg) if msg.contains("unknown VR")));
    }

    #[test]
    fn resolve_tag_accepts_keywords_and_hex_and_rejects_unusable_tags() {
        let slice_location = (tags::SLICE_LOCATION, Some(VR::DS), "SliceLocation".to_string());
        assert_eq!(resolve_tag("SliceLocation"), Ok(slice_location.clone()));
        assert_eq!(resolve_tag("(0020,1041)"), Ok(slice_location.clone()));
        assert_eq!(resolve_tag(" 0020,1041 "), Ok(slice_location.clone()));
        assert_eq!(resolve_tag("00201041"), Ok(slice_location));
        assert_eq!(resolve_tag("0009,1001"), Ok((Tag(0x0009, 0x1001), None, "<unknown>".to_string())));
        assert!(resolve_tag("NoSuchKeyword").unwrap_err().contains("unknown tag"));
        assert!(resolve_tag("SmallestImagePixelValue").unwrap_err().contains("unambiguous"));
        assert!(resolve_tag("ICCProfile").unwrap_err().contains("cannot be edited"));
        assert!(resolve_tag("ReferencedImageSequence").unwrap_err().contains("cannot be edited"));
        assert!(resolve_tag("TransferSyntaxUID").unwrap_err().contains("cannot be set"));
    }

    fn popup(element: Option<&TagElement>) -> MultiEdit {
        let scopes = vec![ScopeOption::new(Scope::Series, files()), ScopeOption::new(Scope::Study, files())];
        MultiEdit::new(element, scopes, &series_data())
    }

    fn press(edit: &mut MultiEdit, code: KeyCode) -> State {
        edit.handle_key_event(KeyEvent::new(code, KeyModifiers::NONE), &series_data())
    }

    fn type_text(edit: &mut MultiEdit, text: &str) {
        for c in text.chars() {
            press(edit, KeyCode::Char(c));
        }
    }

    #[test]
    fn scopes_with_the_same_files_are_offered_once() {
        let location = element(tags::SLICE_LOCATION, VR::DS, "5");
        let edit = popup(Some(&location));
        assert_eq!(edit.scopes.len(), 1);
        assert!(!edit.fields().contains(&Field::Scope));
    }

    #[test]
    fn apply_is_blocked_by_errors_and_yields_only_changed_and_added_files() {
        let rows = element(tags::ROWS, VR::US, "512");
        let mut edit = popup(Some(&rows));
        press(&mut edit, KeyCode::Right);
        assert_eq!(edit.mode, ValueMode::Sequence);
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::Start);
        press(&mut edit, KeyCode::Backspace);
        press(&mut edit, KeyCode::Backspace);
        press(&mut edit, KeyCode::Backspace);
        type_text(&mut edit, "1");
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Backspace);
        type_text(&mut edit, "-1");
        assert!(matches!(press(&mut edit, KeyCode::Enter), State::Editing));
        assert!(edit.message.as_ref().unwrap().contains("with errors"), "{:?}", edit.message);

        press(&mut edit, KeyCode::BackTab);
        press(&mut edit, KeyCode::BackTab);
        press(&mut edit, KeyCode::Left);
        assert_eq!(edit.mode, ValueMode::Same);
        press(&mut edit, KeyCode::Tab);
        assert!(matches!(press(&mut edit, KeyCode::Enter), State::Editing));
        assert_eq!(edit.message.as_deref(), Some("nothing to change"));

        press(&mut edit, KeyCode::Backspace);
        type_text(&mut edit, "0");
        let State::Apply(cmd) = press(&mut edit, KeyCode::Enter) else {
            panic!("not applied: {:?}", edit.message);
        };
        assert_eq!(cmd.label, "(0028,0010) in 4 files");
        assert_eq!(cmd.changes.len(), 4);
        assert!(cmd.changes.iter().all(|change| change.old.is_some() && change.new.is_some()));
    }

    #[test]
    fn typed_tag_is_resolved_and_missing_elements_are_added() {
        let mut edit = popup(None);
        assert_eq!(edit.focus, Field::Tag);
        assert!(matches!(press(&mut edit, KeyCode::Enter), State::Editing));
        type_text(&mut edit, "SliceThickness");
        assert_eq!(edit.target.as_ref().unwrap().vr, Some(VR::DS));
        assert!(edit.add_missing);
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::Value);
        type_text(&mut edit, "2.5");
        let State::Apply(cmd) = press(&mut edit, KeyCode::Enter) else {
            panic!("not applied: {:?}", edit.message);
        };
        assert_eq!(cmd.changes.len(), 4);
        assert!(cmd.changes.iter().all(|change| change.old.is_none() && change.is_structural()));
    }

    #[test]
    fn typed_tag_is_found_fuzzy_and_matches_are_chosen_with_ctrl_n_p_and_arrows() {
        assert_eq!(resolve_tag("pat id").unwrap().2, "PatientID");
        assert_eq!(resolve_tag("slicelocation").unwrap().2, "SliceLocation");
        assert_eq!(resolve_tag("slice thick").unwrap().2, "SliceThickness");
        assert!(tag_matches("SliceLocation").is_empty());
        assert!(tag_matches("0020,1041").is_empty());
        let mut edit = popup(None);
        type_text(&mut edit, "pat id");
        let matches = edit.tag_matches.clone();
        assert_eq!(matches[0], "PatientID");
        assert_eq!(edit.target.as_ref().unwrap().tag, tags::PATIENT_ID);
        press_ctrl(&mut edit, 'n');
        assert_eq!(edit.target.as_ref().unwrap().name, matches[1]);
        press(&mut edit, KeyCode::Down);
        assert_eq!(edit.target.as_ref().unwrap().name, matches[2]);
        press(&mut edit, KeyCode::Up);
        press_ctrl(&mut edit, 'p');
        assert_eq!(edit.target.as_ref().unwrap().name, "PatientID");
        press(&mut edit, KeyCode::Up);
        assert_eq!(edit.target.as_ref().unwrap().name, *matches.last().unwrap(), "wraps around");
        let area = Rect::new(0, 0, 200, 30);
        let mut buf = Buffer::empty(area);
        edit.render(area, &mut buf);
        let text: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(text.contains(&format!("↑↓ {}/{}", matches.len(), matches.len())), "{text}");
        type_text(&mut edit, "e");
        assert_eq!(edit.tag_choice, 0, "typing starts with the best match again");
    }

    #[test]
    fn enter_and_tab_take_the_chosen_match_and_reentering_selects_the_text() {
        let mut edit = popup(None);
        type_text(&mut edit, "patid");
        let second = edit.tag_matches[1];
        press_ctrl(&mut edit, 'n');
        assert!(
            matches!(press(&mut edit, KeyCode::Enter), State::Editing),
            "Enter takes the match, it does not apply"
        );
        assert_eq!(edit.tag_input.as_ref().map(text_of).as_deref(), Some(second));
        assert!(edit.tag_matches.is_empty());
        assert_eq!((edit.focus, edit.target.as_ref().unwrap().name.as_str()), (Field::Tag, second));

        clear_tag(&mut edit);
        type_text(&mut edit, "slice");
        press(&mut edit, KeyCode::Down);
        let chosen = edit.tag_matches[1];
        press(&mut edit, KeyCode::Tab);
        assert_ne!(edit.focus, Field::Tag);
        assert_eq!(edit.tag_input.as_ref().map(text_of).as_deref(), Some(chosen));

        press(&mut edit, KeyCode::BackTab);
        assert_eq!(edit.focus, Field::Tag);
        assert!(edit.tag_input.as_ref().unwrap().is_selecting());
        type_text(&mut edit, "rows");
        assert_eq!(
            edit.tag_input.as_ref().map(text_of).as_deref(),
            Some("rows"),
            "typing replaces the selected text"
        );
        assert_eq!(edit.target.as_ref().unwrap().tag, tags::ROWS);
    }

    fn clear_tag(edit: &mut MultiEdit) {
        edit.tag_input = Some(text_area(""));
    }

    #[test]
    fn render_shows_the_form_and_the_preview() {
        let location = element(tags::SLICE_LOCATION, VR::DS, "5");
        let mut edit = popup(Some(&location));
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        edit.render(area, &mut buf);
        let text: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(text.contains("Multi-Edit"), "{text}");
        assert!(text.contains("SliceLocation"), "{text}");
        assert!(text.contains("4 files · 2 changed · 1 added · 1 skipped"), "{text}");
        assert!(text.contains("+ d.dcm"), "{text}");
    }

    fn press_ctrl(edit: &mut MultiEdit, c: char) -> State {
        edit.handle_key_event(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL), &series_data())
    }

    #[test]
    fn vim_keys_navigate_outside_text_fields_and_type_inside() {
        let manufacturer = element(tags::MANUFACTURER, VR::LO, "Acme");
        let mut edit = popup(Some(&manufacturer));
        assert_eq!(edit.focus, Field::Mode);
        press(&mut edit, KeyCode::Char('j'));
        press(&mut edit, KeyCode::Char('j'));
        assert_eq!(edit.scroll, 2);
        press(&mut edit, KeyCode::Char('k'));
        assert_eq!(edit.scroll, 1);
        press(&mut edit, KeyCode::Char('l'));
        assert_eq!(edit.mode, ValueMode::Sequence);
        press(&mut edit, KeyCode::Char('h'));
        assert_eq!(edit.mode, ValueMode::Same);

        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::Value);
        type_text(&mut edit, "hjkl");
        assert_eq!(text_of(&edit.value), "Acmehjkl");
        assert_eq!((edit.scroll, edit.mode), (1, ValueMode::Same));

        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::AddMissing);
        press(&mut edit, KeyCode::Char('l'));
        assert!(!edit.add_missing);
        press(&mut edit, KeyCode::Char('h'));
        assert!(edit.add_missing);
    }

    #[test]
    fn ctrl_n_and_ctrl_p_scroll_in_every_field() {
        let manufacturer = element(tags::MANUFACTURER, VR::LO, "Acme");
        let mut edit = popup(Some(&manufacturer));
        press_ctrl(&mut edit, 'n');
        assert_eq!(edit.scroll, 1);
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::Value);
        press_ctrl(&mut edit, 'n');
        press_ctrl(&mut edit, 'n');
        assert_eq!(edit.scroll, 3);
        press_ctrl(&mut edit, 'p');
        assert_eq!(edit.scroll, 2);
        assert_eq!(text_of(&edit.value), "Acme");
        assert_eq!(edit.value.cursor(), (0, 4));
    }

    #[test]
    fn person_name_is_edited_in_component_fields() {
        let name = element(tags::PATIENT_NAME, VR::PN, "Doe^John");
        let mut edit = popup(Some(&name));
        assert!(!edit.fields().contains(&Field::Value));
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::NamePart(0));
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::NamePart(1));
        for _ in 0..4 {
            press(&mut edit, KeyCode::Backspace);
        }
        type_text(&mut edit, "Ja^ne");
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Tab);
        assert_eq!(edit.focus, Field::NamePart(4));
        edit.handle_paste("J=r", &series_data());
        assert!(edit.message.as_ref().unwrap().contains("'='"), "{:?}", edit.message);
        let State::Apply(cmd) = press(&mut edit, KeyCode::Enter) else {
            panic!("not applied: {:?}", edit.message);
        };
        let new = cmd.changes[0].new.as_ref().unwrap();
        assert_eq!(new.to_str().unwrap(), "Doe^Jane");
        assert_eq!(cmd.changes.len(), 4);
    }

    #[test]
    fn person_name_sequence_substitutes_the_counter_in_a_component() {
        let name = element(tags::PATIENT_NAME, VR::PN, "Doe^John");
        let mut edit = popup(Some(&name));
        press(&mut edit, KeyCode::Right);
        assert_eq!(edit.mode, ValueMode::Sequence);
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Tab);
        type_text(&mut edit, " {n}");
        let rows = edit.preview.as_ref().unwrap();
        let values: Vec<_> = rows.iter().map(|row| row.new.clone().unwrap_or_default()).collect();
        assert_eq!(values.len(), 4);
        assert!(values.iter().all(|value| value.starts_with("Doe^John ")), "{values:?}");
        assert!(values.contains(&"Doe^John 4".to_string()), "{values:?}");
    }

    #[test]
    fn person_name_with_groups_or_several_values_stays_raw_text() {
        for value in ["Doe^John=Ideo", "Doe\\Roe"] {
            let name = element(tags::PATIENT_NAME, VR::PN, value);
            let mut edit = popup(Some(&name));
            assert!(edit.person_name.is_none(), "{value}");
            assert!(edit.raw_person_name.is_some(), "{value}");
            let area = Rect::new(0, 0, 120, 30);
            let mut buf = Buffer::empty(area);
            edit.render(area, &mut buf);
            let text: String = (0..area.height)
                .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
                .collect();
            assert!(text.contains("Person name edited as raw text"), "{text}");
        }
    }

    #[test]
    fn typed_person_name_tag_switches_to_component_fields_and_back() {
        let mut edit = popup(None);
        type_text(&mut edit, "PatientName");
        assert!(edit.person_name.is_some());
        assert!(edit.fields().contains(&Field::NamePart(4)));
        press(&mut edit, KeyCode::Char('X'));
        assert!(edit.person_name.is_none());
        assert!(edit.fields().contains(&Field::Value));
    }

    #[test]
    fn multi_valued_decimal_sequence_works_per_value() {
        let files = files();
        let params = Params {
            start: "-125\\-125\\-50",
            step: "0\\0\\2.5",
            order: Order::Tree,
            files: &files[..3],
            ..params(tags::IMAGE_POSITION_PATIENT, VR::DS, &files, ValueMode::Sequence)
        };
        assert_eq!(new_values(&params), ["-125\\-125\\-50", "-125\\-125\\-47.5", "-125\\-125\\-45"]);

        let mismatch = Params {
            step: "0\\2.5",
            ..params.clone()
        };
        assert!(
            compute_preview(&series_data(), &mismatch)
                .unwrap_err()
                .contains("Start has 3 values, Step 2")
        );
        let invalid = Params { step: "0\\x\\1", ..params };
        assert_eq!(compute_preview(&series_data(), &invalid).unwrap_err(), "Step: enter a number");
    }

    #[test]
    fn multi_valued_integer_sequence_works_per_value() {
        let files = files();
        let params = Params {
            start: "0\\256\\256\\0",
            step: "0\\1\\-1\\0",
            order: Order::Tree,
            ..params(tags::ACQUISITION_MATRIX, VR::US, &files, ValueMode::Sequence)
        };
        assert_eq!(
            new_values(&params),
            ["0\\256\\256\\0", "0\\257\\255\\0", "0\\258\\254\\0", "0\\259\\253\\0"]
        );
        let rows = compute_preview(&series_data(), &params).unwrap();
        assert_eq!(
            rows[1].element.as_ref().unwrap().value().primitive(),
            Some(&PrimitiveValue::U16(vec![0, 257, 255, 0].into()))
        );
        let fractional = Params {
            step: "0\\1\\0.5\\0",
            ..params
        };
        assert_eq!(compute_preview(&series_data(), &fractional).unwrap_err(), "Step: enter an integer");
    }

    #[test]
    fn multi_valued_target_prefills_start_from_the_first_file_and_zero_steps() {
        let position = element(tags::IMAGE_POSITION_PATIENT, VR::DS, "0\\0\\5");
        let mut edit = popup(Some(&position));
        assert_eq!(edit.modes(), [ValueMode::Same, ValueMode::Sequence]);
        assert_eq!(text_of(&edit.start), "0\\0\\-2.5");
        assert_eq!(text_of(&edit.step), "0\\0\\0");
        press(&mut edit, KeyCode::Right);
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::Tab);
        press(&mut edit, KeyCode::End);
        press(&mut edit, KeyCode::Backspace);
        type_text(&mut edit, "1.5");
        let rows = edit.preview.as_ref().unwrap();
        let values: Vec<_> = rows.iter().map(|row| row.new.clone().unwrap_or_default()).collect();
        assert_eq!(values, ["0\\0\\-2.5", "0\\0\\-1", "0\\0\\0.5", "0\\0\\2"]);
    }
}
