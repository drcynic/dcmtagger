use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;
use std::{fmt, fs, thread};

use anyhow::{Context, Result, bail};
use dicom_core::header::Header;
use dicom_core::{Length, PrimitiveValue, Tag};
use dicom_dictionary_std::tags;
use dicom_object::{FileDicomObject, InMemDicomObject};

use crate::deid::TailFilter;
use crate::file_open;
use crate::tree_widget;

pub type TagElement = dicom_core::DataElement<InMemDicomObject, Vec<u8>>;

#[derive(Debug, Clone)]
pub struct TagSource {
    pub tag: Tag,
    /// File key, see `DicomData::datasets_by_filename`.
    pub filename: Arc<str>,
}

/// One step into a sequence: the sequence element and the index of the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeqStep {
    pub tag: Tag,
    pub item: usize,
}

/// An element anywhere in a file: `tag` inside the item reached through `parents` (empty for a top-level element).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementPath {
    pub filename: Arc<str>,
    pub parents: Vec<SeqStep>,
    pub tag: Tag,
}

impl ElementPath {
    pub fn top_level_tag(&self) -> Tag {
        self.parents.first().map_or(self.tag, |step| step.tag)
    }

    /// E.g. `RequestAttributesSequence[1] › StudyInstanceUID`; the plain tag for a top-level element.
    pub fn label(&self) -> String {
        if self.parents.is_empty() {
            return self.tag.to_string();
        }
        format!("{} › {}", parents_label(&self.parents), tag_keyword(self.tag))
    }
}

/// E.g. `RequestAttributesSequence[1] › ReferencedStudySequence[2]`.
pub fn parents_label(parents: &[SeqStep]) -> String {
    let steps: Vec<String> = parents
        .iter()
        .map(|step| format!("{}[{}]", tag_keyword(step.tag), step.item + 1))
        .collect();
    steps.join(" › ")
}

/// The dictionary keyword, else the tag as `(gggg,eeee)`.
pub fn tag_keyword(tag: Tag) -> String {
    use dicom_core::DataDictionary;
    dicom_dictionary_std::StandardDataDictionary
        .by_tag(tag)
        .map_or_else(|| tag.to_string(), |entry| entry.alias.to_string())
}

/// A change inside one dataset or sequence item, see `changed_top_level`.
#[derive(Debug, Clone)]
pub enum ElementOp {
    Put(TagElement),
    Remove(Tag),
    PushItem(Tag),
    RemoveItem(Tag, usize),
}

impl ElementOp {
    pub fn tag(&self) -> Tag {
        match self {
            ElementOp::Put(elem) => elem.header().tag,
            ElementOp::Remove(tag) | ElementOp::PushItem(tag) | ElementOp::RemoveItem(tag, _) => *tag,
        }
    }

    fn apply(self, obj: &mut InMemDicomObject) -> Option<()> {
        match self {
            ElementOp::Put(elem) => {
                obj.put(elem);
                Some(())
            }
            ElementOp::Remove(tag) => obj.remove_element(tag).then_some(()),
            ElementOp::PushItem(tag) => update_items(obj, tag, |items| items.push(InMemDicomObject::new_empty())),
            ElementOp::RemoveItem(tag, index) => update_items(obj, tag, |items| (index < items.len()).then(|| items.remove(index)))
                .flatten()
                .map(|_| ()),
        }
    }
}

fn update_items<R>(obj: &mut InMemDicomObject, tag: Tag, f: impl FnOnce(&mut dicom_core::value::C<InMemDicomObject>) -> R) -> Option<R> {
    let mut elem = obj.take_element(tag).ok()?;
    let result = elem.items_mut().map(f);
    obj.put(elem);
    result
}

/// The top-level element after applying `op` inside the item reached through `parents` (or to the dataset itself if
/// `parents` is empty), starting from `old_top` (`None`: absent). The result is `Some(None)` if the element is removed,
/// `None` if the path or the operation does not fit the data.
pub fn changed_top_level(old_top: Option<&TagElement>, parents: &[SeqStep], op: ElementOp) -> Option<Option<TagElement>> {
    let top_tag = parents.first().map_or(op.tag(), |step| step.tag);
    let mut container = InMemDicomObject::new_empty();
    if let Some(old) = old_top {
        container.put(old.clone());
    }
    apply_at(&mut container, parents, op)?;
    Some(container.element(top_tag).ok().cloned())
}

fn apply_at(obj: &mut InMemDicomObject, parents: &[SeqStep], op: ElementOp) -> Option<()> {
    let Some((step, rest)) = parents.split_first() else {
        return op.apply(obj);
    };
    update_items(obj, step.tag, |items| {
        items.get_mut(step.item).and_then(|item| apply_at(item, rest, op))
    })
    .flatten()
}

/// `read_seq` shows an "Item n" node per item if there is more than one item, or if the only item is empty (so it can be
/// selected); otherwise the elements of the only item hang directly below the sequence node.
fn has_item_nodes(items: &[InMemDicomObject]) -> bool {
    items.len() > 1 || items.first().is_some_and(|item| item.iter().next().is_none())
}

pub type ProgressFn<'a> = &'a (dyn Fn(usize, usize) + Sync);

/// Cloning is cheap (the headers are shared until one of them is changed), e.g. to build trees in another thread.
#[derive(Debug, Default, Clone)]
pub struct DicomData {
    root_path: PathBuf,
    root_is_dir: bool,
    /// Headers (all elements before PixelData) keyed by the path relative to `root_path` with `/` separators; the bare
    /// file name for a single-file input.
    datasets_by_filename: BTreeMap<String, Arc<Dataset>>,
    /// Modification time and size of each file at load (or last save), to detect changes on disk before saving.
    file_stamps: HashMap<String, FileStamp>,
    skipped_files: Vec<SkippedFile>,
    /// Anonymized files: filter for the elements after PixelData read from disk.
    tail_filters: HashMap<String, Arc<TailFilter>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn file_stamp(path: &Path) -> std::io::Result<FileStamp> {
    let metadata = fs::metadata(path)?;
    Ok(FileStamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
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

#[derive(Debug, Default)]
struct DirWalk {
    /// File key and path, sorted per directory.
    files: Vec<(String, PathBuf)>,
    skipped: Vec<SkippedFile>,
}

fn is_hidden(name: &OsString) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

/// Collects the files below `root` without following symlinked directories; hidden entries and DICOMDIR are ignored.
fn walk_dir(root: &Path) -> Result<DirWalk> {
    let mut walk = DirWalk::default();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let entries = match fs::read_dir(&dir).and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>()) {
            Ok(entries) => entries,
            Err(err) if prefix.is_empty() => return Err(err).with_context(|| format!("failed to read directory {}", dir.display())),
            Err(_) => {
                walk.skipped.push(SkippedFile {
                    name: format!("{prefix}/"),
                    reason: SkipReason::Unreadable,
                });
                continue;
            }
        };
        let mut entries: Vec<_> = entries.into_iter().map(|entry| (entry.file_name(), entry)).collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();
        for (name, entry) in entries {
            if is_hidden(&name) {
                continue;
            }
            let path = entry.path();
            let Some(name) = name.to_str() else {
                walk.skipped.push(SkippedFile {
                    name: format!("{prefix}{}", name.to_string_lossy()),
                    reason: SkipReason::NonUtf8Name,
                });
                continue;
            };
            let key = format!("{prefix}{name}");
            let Ok(file_type) = entry.file_type() else {
                walk.skipped.push(SkippedFile {
                    name: key,
                    reason: SkipReason::Unreadable,
                });
                continue;
            };
            if file_type.is_dir() {
                subdirs.push((path, format!("{key}/")));
            } else if name.eq_ignore_ascii_case("DICOMDIR") {
                continue;
            } else if file_type.is_file() || (file_type.is_symlink() && fs::metadata(&path).is_ok_and(|m| m.is_file())) {
                walk.files.push((key, path));
            } else if file_type.is_symlink() && fs::metadata(&path).is_err() {
                walk.skipped.push(SkippedFile {
                    name: key,
                    reason: SkipReason::Unreadable,
                });
            }
        }
        pending.extend(subdirs.into_iter().rev());
    }
    Ok(walk)
}

type Dataset = FileDicomObject<InMemDicomObject>;

/// Reads the headers of `paths` on all available cores; results are in the order of `paths`.
fn read_headers(paths: &[&Path], progress: Option<ProgressFn>) -> Vec<Result<(Dataset, FileStamp)>> {
    let total = paths.len();
    let done = AtomicUsize::new(0);
    parallel_map(paths, |path| {
        let result = read_header_and_stamp(path);
        let done = done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(progress) = progress {
            progress(done, total);
        }
        result
    })
}

/// Applies `f` to all `items` on all available cores; results are in the order of `items`.
fn parallel_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let num_threads = thread::available_parallelism().map_or(1, |n| n.get()).min(items.len()).max(1);
    let mut results: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    thread::scope(|scope| {
        let workers: Vec<_> = (0..num_threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mapped = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else { break };
                        mapped.push((index, f(item)));
                    }
                    mapped
                })
            })
            .collect();
        for worker in workers {
            for (index, result) in worker.join().expect("worker thread panicked") {
                results[index] = Some(result);
            }
        }
    });
    results
        .into_iter()
        .map(|result| result.expect("every item is mapped once"))
        .collect()
}

fn read_header_and_stamp(path: &Path) -> Result<(Dataset, FileStamp)> {
    let stamp = file_stamp(path)?;
    Ok((read_header(path)?, stamp))
}

fn read_header(path: &Path) -> Result<Dataset> {
    file_open::open_header(path)
}

/// `header` with PixelData and all following elements of `full`, the whole file it was read from; the elements after
/// PixelData pass through `tail_filter` if there is one.
pub fn with_pixel_data_of(header: &Dataset, full: &Dataset, tail_filter: Option<&TailFilter>) -> Dataset {
    let mut merged = header.clone();
    let mut tail = InMemDicomObject::new_empty();
    for elem in full.iter().filter(|elem| elem.header().tag >= tags::PIXEL_DATA) {
        if elem.header().tag == tags::PIXEL_DATA || tail_filter.is_none() {
            merged.put(elem.clone());
        } else {
            tail.put(elem.clone());
        }
    }
    if let Some(tail_filter) = tail_filter {
        tail_filter.apply(&mut tail);
        for elem in tail {
            merged.put(elem);
        }
    }
    merged
}

impl DicomData {
    /// Loads the headers of a single file or of all files below a directory (recursively); `progress` is called with
    /// the number of read and total files.
    pub fn load(path: &Path, progress: Option<ProgressFn>) -> Result<Self> {
        let mut datasets_by_filename = BTreeMap::new();
        let mut file_stamps = HashMap::new();
        let mut skipped_files = Vec::new();
        let root_is_dir = path.is_dir();

        if root_is_dir {
            let walk = walk_dir(path)?;
            skipped_files = walk.skipped;
            let paths: Vec<&Path> = walk.files.iter().map(|(_, path)| path.as_path()).collect();
            for ((key, path), result) in walk.files.iter().zip(read_headers(&paths, progress)) {
                match result {
                    Ok((dataset, stamp)) => {
                        file_stamps.insert(key.clone(), stamp);
                        datasets_by_filename.insert(key.clone(), Arc::new(dataset));
                    }
                    Err(_) => skipped_files.push(SkippedFile {
                        name: key.clone(),
                        reason: skip_reason(path),
                    }),
                }
            }
            skipped_files.sort_by(|a, b| a.name.cmp(&b.name));

            if datasets_by_filename.is_empty() {
                bail!("no valid DICOM file found in directory {}", path.display());
            }
        } else {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(|| format!("file name of {} is not valid UTF-8", path.display()))
                .and_then(|filename| Ok((filename.to_string(), read_header_and_stamp(path)?)))
                .with_context(|| format!("failed to read DICOM file {}", path.display()))?;
            let (filename, (dataset, stamp)) = filename;
            file_stamps.insert(filename.clone(), stamp);
            datasets_by_filename.insert(filename, Arc::new(dataset));
            if let Some(progress) = progress {
                progress(1, 1);
            }
        }

        Ok(Self {
            root_path: PathBuf::from(path),
            root_is_dir,
            datasets_by_filename,
            file_stamps,
            skipped_files,
            tail_filters: HashMap::new(),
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

    pub fn dataset_keys(&self) -> impl Iterator<Item = &str> {
        self.datasets_by_filename.keys().map(String::as_str)
    }

    /// Header of the file `key`.
    pub fn dataset(&self, key: &str) -> Option<&FileDicomObject<InMemDicomObject>> {
        self.datasets_by_filename.get(key).map(|dataset| &**dataset)
    }

    pub fn file_path(&self, key: &str) -> PathBuf {
        if self.root_is_dir {
            self.root_path.join(key)
        } else {
            self.root_path.clone()
        }
    }

    /// The whole file `key` read from disk, with the (possibly edited) header in memory taking precedence.
    pub fn full_dataset(&self, key: &str) -> Result<FileDicomObject<InMemDicomObject>> {
        let header = self.dataset(key).context("file not loaded")?;
        let path = fs::canonicalize(self.file_path(key))?;
        let full = file_open::open_file(&path)?;
        Ok(with_pixel_data_of(header, &full, self.tail_filter(key).map(|filter| &**filter)))
    }

    /// `full_dataset`, refusing if the file changed on disk since it was loaded or last saved.
    pub fn full_dataset_checked(&self, key: &str) -> Result<FileDicomObject<InMemDicomObject>> {
        let path = fs::canonicalize(self.file_path(key))?;
        if self.file_stamps.get(key) != Some(&file_stamp(&path)?) {
            bail!("changed on disk since loading");
        }
        self.full_dataset(key)
    }

    /// Writes the file `key` (header from memory, the rest from disk) atomically over its original, refusing if the
    /// file changed on disk since it was loaded or last saved.
    pub fn save_file(&mut self, key: &str) -> Result<()> {
        if !self.datasets_by_filename.contains_key(key) {
            bail!("file not loaded");
        }
        let path = fs::canonicalize(self.file_path(key))?;
        if self.file_stamps.get(key) != Some(&file_stamp(&path)?) {
            bail!("changed on disk since loading");
        }
        let dataset = self.full_dataset(key)?;
        let file_name = path.file_name().context("no file name")?.to_string_lossy();
        let temp_path = path.with_file_name(format!(".{file_name}.dcmtagger-tmp"));
        let written = dataset
            .write_to_file(&temp_path)
            .map_err(anyhow::Error::from)
            .and_then(|()| Ok(fs::set_permissions(&temp_path, fs::metadata(&path)?.permissions())?))
            .and_then(|()| Ok(fs::rename(&temp_path, &path)?));
        if written.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        written?;
        self.file_stamps.insert(key.to_string(), file_stamp(&path)?);
        Ok(())
    }

    pub fn shared_dataset(&self, key: &str) -> Option<&Arc<FileDicomObject<InMemDicomObject>>> {
        self.datasets_by_filename.get(key)
    }

    pub fn tail_filter(&self, key: &str) -> Option<&Arc<TailFilter>> {
        self.tail_filters.get(key)
    }

    /// Sets the file meta group and the tail filter of the file `key`.
    pub fn set_file_state(&mut self, key: &str, meta: dicom_object::meta::FileMetaTable, tail_filter: Option<Arc<TailFilter>>) {
        let Some(dataset) = self.datasets_by_filename.get_mut(key) else {
            return;
        };
        *Arc::make_mut(dataset).meta_mut() = meta;
        match tail_filter {
            Some(filter) => self.tail_filters.insert(key.to_string(), filter),
            None => self.tail_filters.remove(key),
        };
    }

    pub fn dicom_obj_for_source(&self, source: &TagSource) -> Option<&FileDicomObject<InMemDicomObject>> {
        self.dataset(&source.filename)
    }

    pub fn dicom_obj_for_source_mut(&mut self, source: &TagSource) -> Option<&mut FileDicomObject<InMemDicomObject>> {
        self.datasets_by_filename.get_mut(&*source.filename).map(Arc::make_mut)
    }

    pub fn element_at(&self, path: &ElementPath) -> Option<&TagElement> {
        element_in(self.dataset(&path.filename)?, path)
    }

    /// Directory tree (directories first, chains of single subdirectories merged) with the file subtrees below; for a
    /// single file the root is its file node.
    pub fn tree_sorted_by_filename(&self) -> tree_widget::TreeWidget {
        let mut tree_widget = tree_widget::TreeWidget::new(self.root_path.display().to_string());
        let root_id = tree_widget.root_id;

        if self.root_is_dir {
            let mut root = DirNode::default();
            for (key, dataset) in &self.datasets_by_filename {
                root.insert(key, dataset);
            }
            add_dir_children(&mut tree_widget, root_id, &root);
        } else if let Some((filename, dataset)) = self.datasets_by_filename.first_key_value() {
            let file: Arc<str> = Arc::from(filename.as_str());
            tree_widget.set_file(root_id, file.clone());
            read_data_into_tree(&mut tree_widget, &file, dataset, root_id);
        }

        tree_widget
    }

    pub fn has_tag_sorted_layout(&self) -> bool {
        self.datasets_by_filename.len() > 1 || self.datasets_by_filename.values().any(|dataset| is_multi_frame(dataset))
    }

    /// Updates the texts of the top-level element nodes of `sources` (in the tag-sorted layout all element nodes of their
    /// tags in the same series, whose field width depends on the other files, and their tag headers, each once) to what a
    /// rebuild of the tree would produce, without invalidating node ids. Does not add or remove nodes, even if the number
    /// of distinct values or the series of a file changed. Nodes inside sequences are refreshed too; returns `false` if
    /// their structure no longer matches the data (items or elements added or removed), then the tree must be rebuilt.
    pub fn refresh_nodes_for(&self, tree_widget: &mut tree_widget::TreeWidget, sources: &[TagSource], tag_sorted: bool) -> bool {
        if tag_sorted && self.has_tag_sorted_layout() {
            let wanted: HashSet<(Tag, &str)> = sources.iter().map(|s| (s.tag, &*s.filename)).collect();
            let mut header_ids = Vec::new();
            let mut seen = HashSet::new();
            for (id, node) in &tree_widget.nodes {
                if let Some(source) = &node.source
                    && wanted.contains(&(source.tag, &*source.filename))
                    && let Some(header_id) = node.parent_id
                    && !tree_widget.has_ancestor_with_source(id)
                    && seen.insert(header_id)
                {
                    header_ids.push(header_id);
                }
            }
            for header_id in header_ids {
                self.refresh_tag_header(tree_widget, header_id);
            }
            return true;
        }
        let mut matches = true;
        for source in sources {
            let Some(elem) = self
                .dicom_obj_for_source(source)
                .and_then(|dataset| dataset.element(source.tag).ok())
            else {
                continue;
            };
            for id in top_level_nodes_of(tree_widget, source) {
                tree_widget.set_text(id, element_text(elem, source.tag));
                matches &= match elem.value() {
                    dicom_core::DicomValue::Sequence(seq) => refresh_sequence_nodes(tree_widget, id, seq.items()),
                    _ => tree_widget.nodes[id].children.is_empty(),
                };
            }
        }
        matches
    }

    /// Recomputes the texts of a tag header and its element nodes (the files of one series) from their current values.
    fn refresh_tag_header(&self, tree_widget: &mut tree_widget::TreeWidget, header_id: tree_widget::Id) {
        let elements: Vec<_> = tree_widget.nodes[header_id]
            .children
            .iter()
            .filter_map(|&id| {
                let source = tree_widget.nodes[id].source.as_ref()?;
                let elem = self.dicom_obj_for_source(source)?.element(source.tag).ok()?;
                Some((id, source.filename.clone(), elem))
            })
            .collect();
        let mut accumulator = TagStatsAccumulator::default();
        for &(_, _, elem) in &elements {
            accumulator.add(elem);
        }
        let max_length = accumulator.stats().and_then(|(_, max_length)| max_length);
        if let Some(&(_, _, first_elem)) = elements.first() {
            tree_widget.set_text(header_id, tag_sorted_header_text(first_elem, max_length));
        }
        for (id, filename, elem) in elements {
            tree_widget.set_text(id, tag_sorted_element_text(elem, &filename, max_length));
        }
    }

    /// Patient → study → series (compact layout as in `tree_sorted_by_study`) → group → tag header → one element node per
    /// file of the series. Statistics (distinct values, field width) are computed per series; only tags with more than
    /// `min_diff` distinct values are shown, series without such tags are omitted. A single series has no hierarchy nodes.
    pub fn tree_sorted_by_tag(&self, min_diff: usize) -> tree_widget::TreeWidget {
        if !self.has_tag_sorted_layout() {
            return self.tree_sorted_by_filename();
        }

        let mut tree_widget = tree_widget::TreeWidget::new(self.root_path.display().to_string());
        let root_id = tree_widget.root_id;
        let mut patients = group_by_patient(&self.datasets_by_filename);
        let mut all_series: Vec<&mut SeriesGroup> = patients
            .iter_mut()
            .flat_map(|patient| &mut patient.studies)
            .flat_map(|study| &mut study.series)
            .collect();
        for series in &mut all_series {
            series.files.sort_unstable_by_key(|&(filename, _)| filename);
        }
        let stats = parallel_map(&all_series, |series| tag_stats(series.files.iter().map(|&(_, dataset)| dataset)));
        for (series, stats) in all_series.into_iter().zip(stats) {
            series.tag_stats = stats;
        }

        if let [patient] = patients.as_slice()
            && let [study] = patient.studies.as_slice()
            && let [series] = study.series.as_slice()
        {
            add_tag_sorted_nodes(&mut tree_widget, root_id, series, min_diff);
            return tree_widget;
        }

        retain_series(&mut patients, |series| {
            series.tag_stats.values().any(|&(num_values, _)| num_values > min_diff)
        });
        tree_widget.set_open(root_id, true);
        let add_tags = |tree_widget: &mut tree_widget::TreeWidget, parent_id, series: &SeriesGroup| {
            add_tag_sorted_nodes(tree_widget, parent_id, series, min_diff);
        };
        for patient in &patients {
            add_patient_nodes(&mut tree_widget, root_id, patient, true, &add_tags);
        }
        tree_widget
    }

    pub fn root_is_dir(&self) -> bool {
        self.root_is_dir
    }

    /// Files of the series of `key` in the order of `tree_sorted_by_study` (InstanceNumber, then filename).
    pub fn series_files(&self, key: &str) -> Vec<String> {
        self.series_files_of(&[key])
    }

    /// Files of all series containing one of `keys`, series by series as in `tree_sorted_by_study`.
    pub fn series_files_of(&self, keys: &[&str]) -> Vec<String> {
        self.files_grouped_with(keys, false)
    }

    /// Files of the study of `key`, series by series as in `tree_sorted_by_study`.
    pub fn study_files(&self, key: &str) -> Vec<String> {
        self.files_grouped_with(&[key], true)
    }

    /// Keys of the files in the same patient, study and series bucket as `key` (as grouped by `tree_sorted_by_study`), by key.
    pub fn same_series_keys(&self, key: &str) -> Vec<&str> {
        let series_of = |dataset: &Dataset| {
            (
                patient_key(dataset),
                trimmed_string(dataset, tags::STUDY_INSTANCE_UID),
                trimmed_string(dataset, tags::SERIES_INSTANCE_UID),
            )
        };
        let Some(wanted) = self.dataset(key).map(series_of) else {
            return Vec::new();
        };
        self.datasets_by_filename
            .iter()
            .filter(|(_, dataset)| series_of(dataset) == wanted)
            .map(|(filename, _)| filename.as_str())
            .collect()
    }

    /// `files` grouped into series as by `tree_sorted_by_study` (patient, study and series bucket), each group in the
    /// given order; studies in order of first appearance, series within a study by SeriesNumber, then first appearance.
    pub fn series_summaries<'f>(&self, files: &[&'f str]) -> Vec<SeriesSummary<'f>> {
        let mut index: HashMap<(usize, Option<String>), usize> = HashMap::new();
        let mut studies: HashMap<(Option<PatientKey>, Option<String>), usize> = HashMap::new();
        let mut patients: HashMap<Option<PatientKey>, usize> = HashMap::new();
        let mut summaries: Vec<SeriesSummary<'f>> = Vec::new();
        for &file in files {
            let Some(dataset) = self.dataset(file) else { continue };
            let patient = patient_key(dataset);
            let study = trimmed_string(dataset, tags::STUDY_INSTANCE_UID);
            let series = trimmed_string(dataset, tags::SERIES_INSTANCE_UID);
            let patient_count = patients.len();
            let patient_index = *patients.entry(patient.clone()).or_insert(patient_count);
            let study_count = studies.len();
            let study_index = *studies.entry((patient, study)).or_insert(study_count);
            let next = summaries.len();
            let slot = *index.entry((study_index, series)).or_insert(next);
            if slot == next {
                summaries.push(SeriesSummary {
                    files: Vec::new(),
                    number: int_value(dataset, tags::SERIES_NUMBER),
                    modality: label_value(dataset, tags::MODALITY),
                    description: label_value(dataset, tags::SERIES_DESCRIPTION),
                    patient: patient_index,
                    study: study_index,
                });
            }
            summaries[slot].files.push(file);
        }
        summaries.sort_by_key(|summary| (summary.study, summary.number.is_none(), summary.number));
        summaries
    }

    /// The file in the middle of `files` (upper middle for even counts), ordered by InstanceNumber if all files have
    /// one, else by slice position if all have one, else as given.
    pub fn middle_file<'f>(&self, files: &[&'f str]) -> Option<&'f str> {
        let ordered_by = |key: fn(&Dataset) -> Option<f64>| -> Option<Vec<(f64, &'f str)>> {
            let mut keyed = files
                .iter()
                .map(|&file| Some((key(self.dataset(file)?)?, file)))
                .collect::<Option<Vec<_>>>()?;
            keyed.sort_by(|(a, _), (b, _)| a.total_cmp(b));
            Some(keyed)
        };
        let middle = files.len() / 2;
        match ordered_by(|dataset| int_value(dataset, tags::INSTANCE_NUMBER).map(|number| number as f64))
            .or_else(|| ordered_by(|dataset| crate::multi_edit::slice_position(dataset)))
        {
            Some(ordered) => ordered.get(middle).map(|&(_, file)| file),
            None => files.get(middle).copied(),
        }
    }

    fn files_grouped_with(&self, keys: &[&str], whole_study: bool) -> Vec<String> {
        let keys: HashSet<&str> = keys.iter().copied().collect();
        let contains_key = |series: &SeriesGroup| series.files.iter().any(|&(filename, _)| keys.contains(filename));
        let mut files = Vec::new();
        for study in group_by_patient(&self.datasets_by_filename)
            .iter()
            .flat_map(|patient| &patient.studies)
        {
            let whole = whole_study && study.series.iter().any(contains_key);
            for series in study.series.iter().filter(|series| whole || contains_key(series)) {
                files.extend(series.files.iter().map(|&(filename, _)| filename.to_string()));
            }
        }
        files
    }

    #[cfg(test)]
    pub fn from_datasets(root_is_dir: bool, datasets: Vec<(&str, Dataset)>) -> Self {
        DicomData {
            root_path: PathBuf::from(if root_is_dir { "dir" } else { "file.dcm" }),
            root_is_dir,
            datasets_by_filename: datasets.into_iter().map(|(name, ds)| (name.to_string(), Arc::new(ds))).collect(),
            ..Default::default()
        }
    }

    /// A file with `elements` and the SOP class/instance UIDs.
    #[cfg(test)]
    pub fn test_dataset(elements: Vec<TagElement>) -> Dataset {
        let mut obj = InMemDicomObject::from_element_iter(elements);
        obj.put(dicom_core::DataElement::new(
            tags::SOP_CLASS_UID,
            dicom_core::VR::UI,
            "1.2.840.10008.5.1.4.1.1.7",
        ));
        obj.put(dicom_core::DataElement::new(tags::SOP_INSTANCE_UID, dicom_core::VR::UI, "1.2.3.4"));
        obj.with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax("1.2.840.10008.1.2.1"))
            .unwrap()
    }

    /// Patient → study → series → file. `compact` merges a patient with a single study into the study and a study with a
    /// single series into the series. File subtrees are the same as in `tree_sorted_by_filename`. Hierarchy nodes are open.
    pub fn tree_sorted_by_study(&self, compact: bool) -> tree_widget::TreeWidget {
        if !self.root_is_dir {
            return self.tree_sorted_by_filename();
        }

        let mut tree_widget = tree_widget::TreeWidget::new(self.root_path.display().to_string());
        let root_id = tree_widget.root_id;
        tree_widget.set_open(root_id, true);
        for patient in group_by_patient(&self.datasets_by_filename) {
            add_patient_nodes(&mut tree_widget, root_id, &patient, compact, &add_file_nodes);
        }
        let mut hierarchy = tree_widget.nodes[root_id].children.clone();
        while let Some(id) = hierarchy.pop() {
            if tree_widget.nodes[id].file.is_none() {
                tree_widget.set_open(id, false);
                hierarchy.extend_from_slice(&tree_widget.nodes[id].children);
            }
        }
        tree_widget
    }
}

/// Updates the texts below a sequence node laid out by `read_seq`; `false` if the nodes do not match `items`.
fn refresh_sequence_nodes(tree_widget: &mut tree_widget::TreeWidget, sq_id: tree_widget::Id, items: &[InMemDicomObject]) -> bool {
    let children = tree_widget.nodes[sq_id].children.clone();
    if !has_item_nodes(items) {
        return match items.first() {
            Some(item) => refresh_item_nodes(tree_widget, &children, item),
            None => children.is_empty(),
        };
    }
    children.len() == items.len()
        && children.iter().zip(items).all(|(&item_id, item)| {
            let item_children = tree_widget.nodes[item_id].children.clone();
            tree_widget.nodes[item_id].source.is_none() && refresh_item_nodes(tree_widget, &item_children, item)
        })
}

fn refresh_item_nodes(tree_widget: &mut tree_widget::TreeWidget, children: &[tree_widget::Id], item: &InMemDicomObject) -> bool {
    let mut elems = item.iter();
    for &id in children {
        let Some(elem) = elems.next() else { return false };
        let tag = elem.header().tag;
        if tree_widget.nodes[id].source.as_ref().is_none_or(|source| source.tag != tag) {
            return false;
        }
        tree_widget.set_text(id, element_text(elem, tag));
        let matches = match elem.value() {
            dicom_core::DicomValue::Sequence(seq) => refresh_sequence_nodes(tree_widget, id, seq.items()),
            _ => tree_widget.nodes[id].children.is_empty(),
        };
        if !matches {
            return false;
        }
    }
    elems.next().is_none()
}

/// The top-level element nodes of `source` in a tree with file subtrees.
fn top_level_nodes_of(tree_widget: &tree_widget::TreeWidget, source: &TagSource) -> Vec<tree_widget::Id> {
    let is_match = |node: &tree_widget::TreeNode| {
        node.source
            .as_ref()
            .is_some_and(|s| s.tag == source.tag && s.filename == source.filename)
    };
    match tree_widget.file_node(&source.filename) {
        Some(file_node) => {
            let mut ids = Vec::new();
            let mut stack = vec![file_node];
            while let Some(id) = stack.pop() {
                let node = &tree_widget.nodes[id];
                if node.source.is_none() {
                    stack.extend(&node.children);
                } else if is_match(node) {
                    ids.push(id);
                }
            }
            ids
        }
        None => tree_widget
            .nodes
            .iter()
            .filter(|(_, node)| is_match(node))
            .map(|(id, _)| id)
            .filter(|&id| !tree_widget.has_ancestor_with_source(id))
            .collect(),
    }
}

/// Tags that determine grouping, order or labels of `tree_sorted_by_study`.
pub const STUDY_LAYOUT_TAGS: [Tag; 11] = [
    tags::PATIENT_ID,
    tags::PATIENT_NAME,
    tags::STUDY_INSTANCE_UID,
    tags::STUDY_DATE,
    tags::STUDY_TIME,
    tags::STUDY_DESCRIPTION,
    tags::SERIES_INSTANCE_UID,
    tags::SERIES_NUMBER,
    tags::MODALITY,
    tags::SERIES_DESCRIPTION,
    tags::INSTANCE_NUMBER,
];

fn same_object(a: &InMemDicomObject, b: &InMemDicomObject) -> bool {
    a.iter().count() == b.iter().count() && a.iter().zip(b.iter()).all(|(x, y)| same_element(x, y))
}

/// Top-level tags whose elements differ between `a` and `b`, including elements present in only one of them.
pub fn differing_tags(a: &InMemDicomObject, b: &InMemDicomObject) -> HashSet<Tag> {
    let mut tags: HashSet<Tag> = a
        .iter()
        .filter(|elem| b.element(elem.tag()).ok().is_none_or(|other| !same_element(elem, other)))
        .map(|elem| elem.tag())
        .collect();
    tags.extend(b.iter().map(|elem| elem.tag()).filter(|&tag| a.element(tag).is_err()));
    tags
}

/// The element at `path` (its file name is ignored) inside `obj`.
pub fn element_in<'o>(obj: &'o InMemDicomObject, path: &ElementPath) -> Option<&'o TagElement> {
    let mut obj = obj;
    for step in &path.parents {
        obj = obj.element(step.tag).ok()?.items()?.get(step.item)?;
    }
    obj.element(path.tag).ok()
}

/// Element equality; `PartialEq` of dicom-core 0.10 treats two undefined lengths as different (like NaN), so sequences
/// never compare equal.
pub fn same_element(a: &TagElement, b: &TagElement) -> bool {
    use dicom_core::DicomValue;
    let (x, y) = (a.header(), b.header());
    let same_len = x.len.get() == y.len.get();
    x.tag == y.tag
        && x.vr == y.vr
        && match (a.value(), b.value()) {
            (DicomValue::Primitive(x), DicomValue::Primitive(y)) => x == y || same_padded_strings(x, y),
            (DicomValue::Sequence(x), DicomValue::Sequence(y)) => {
                same_len && x.items().len() == y.items().len() && x.items().iter().zip(y.items()).all(|(i, j)| same_object(i, j))
            }
            (DicomValue::PixelSequence(x), DicomValue::PixelSequence(y)) => {
                same_len && x.offset_table() == y.offset_table() && x.fragments() == y.fragments()
            }
            _ => false,
        }
}

/// Strings that differ only in trailing padding (space or NUL) are written identically.
fn same_padded_strings(x: &PrimitiveValue, y: &PrimitiveValue) -> bool {
    let is_text = |v: &PrimitiveValue| matches!(v, PrimitiveValue::Str(_) | PrimitiveValue::Strs(_));
    if !is_text(x) || !is_text(y) {
        return false;
    }
    let (x, y) = (x.to_multi_str(), y.to_multi_str());
    let trim = |s: &String| s.trim_end_matches([' ', '\0']).to_string();
    x.len() == y.len() && x.iter().map(trim).eq(y.iter().map(trim))
}

/// String value without surrounding whitespace and `\0` padding; `None` if missing or empty.
pub fn trimmed_string(dataset: &InMemDicomObject, tag: Tag) -> Option<String> {
    let value = dataset.element(tag).ok()?.to_str().ok()?;
    let value = value.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!value.is_empty()).then(|| value.to_string())
}

fn label_value(dataset: &InMemDicomObject, tag: Tag) -> Option<String> {
    trimmed_string(dataset, tag).map(|value| truncate_with_ellipsis(to_single_line(&value), MAX_VALUE_CHARS))
}

fn int_value(dataset: &InMemDicomObject, tag: Tag) -> Option<i64> {
    dataset.element(tag).ok()?.to_int::<i64>().ok()
}

fn format_date(date: &str) -> String {
    match (date.len(), date.bytes().all(|b| b.is_ascii_digit())) {
        (8, true) => format!("{}-{}-{}", &date[..4], &date[4..6], &date[6..]),
        _ => date.to_string(),
    }
}

fn join_present(parts: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn count_text(count: usize, singular: &str, plural: &str) -> String {
    format!("({count} {})", if count == 1 { singular } else { plural })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PatientKey {
    Id(String),
    Name(String),
}

/// What groups files into one patient in `tree_sorted_by_study`: PatientID, else PatientName.
pub fn patient_key(dataset: &InMemDicomObject) -> Option<PatientKey> {
    trimmed_string(dataset, tags::PATIENT_ID)
        .map(PatientKey::Id)
        .or_else(|| trimmed_string(dataset, tags::PATIENT_NAME).map(PatientKey::Name))
}

/// The files of one series among some files, with the series attributes of its first file.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesSummary<'f> {
    pub files: Vec<&'f str>,
    pub number: Option<i64>,
    pub modality: Option<String>,
    pub description: Option<String>,
    /// Index of the patient and the study in order of first appearance.
    pub patient: usize,
    pub study: usize,
}

struct PatientGroup<'a> {
    name: Option<String>,
    id: Option<String>,
    known: bool,
    studies: Vec<StudyGroup<'a>>,
}

struct StudyGroup<'a> {
    uid: Option<String>,
    date: Option<String>,
    time: Option<String>,
    description: Option<String>,
    series: Vec<SeriesGroup<'a>>,
}

struct SeriesGroup<'a> {
    uid: Option<String>,
    number: Option<i64>,
    modality: Option<String>,
    description: Option<String>,
    files: Vec<(&'a str, &'a Dataset)>,
    /// Only filled for the tag-sorted layout.
    tag_stats: HashMap<Tag, TagStats>,
}

impl PatientGroup<'_> {
    fn text(&self) -> String {
        match (&self.name, &self.id) {
            _ if !self.known => "Unknown patient".to_string(),
            (Some(name), Some(id)) => format!("{name} (ID {id})"),
            (Some(name), None) => name.clone(),
            (None, Some(id)) => format!("ID {id}"),
            (None, None) => "Unknown patient".to_string(),
        }
    }
}

impl StudyGroup<'_> {
    fn text(&self) -> String {
        let Some(uid) = &self.uid else {
            return "Unknown study".to_string();
        };
        let details = join_present([self.date.as_deref().map(format_date), self.description.clone()]);
        format!("Study {}", details.as_ref().unwrap_or(uid))
    }
}

impl SeriesGroup<'_> {
    fn text(&self) -> String {
        let Some(uid) = &self.uid else {
            return "Unknown series".to_string();
        };
        let details = join_present([
            self.number.map(|number| number.to_string()),
            self.modality.clone(),
            self.description.clone(),
        ]);
        format!("Series {}", details.as_ref().unwrap_or(uid))
    }
}

fn group_by_patient(datasets_by_filename: &BTreeMap<String, Arc<Dataset>>) -> Vec<PatientGroup<'_>> {
    type SeriesMap<'a> = BTreeMap<Option<String>, SeriesGroup<'a>>;
    type StudyMap<'a> = BTreeMap<Option<String>, (StudyGroup<'a>, SeriesMap<'a>)>;
    let mut patients: BTreeMap<Option<PatientKey>, (PatientGroup, StudyMap)> = BTreeMap::new();

    for (filename, dataset) in datasets_by_filename {
        let patient_key = patient_key(dataset);
        let (_, studies) = patients.entry(patient_key.clone()).or_insert_with(|| {
            let patient = PatientGroup {
                name: label_value(dataset, tags::PATIENT_NAME),
                id: label_value(dataset, tags::PATIENT_ID),
                known: patient_key.is_some(),
                studies: Vec::new(),
            };
            (patient, BTreeMap::new())
        });

        let study_uid = trimmed_string(dataset, tags::STUDY_INSTANCE_UID);
        let (_, series) = studies.entry(study_uid.clone()).or_insert_with(|| {
            let study = StudyGroup {
                uid: study_uid.map(|uid| truncate_with_ellipsis(to_single_line(&uid), MAX_VALUE_CHARS)),
                date: trimmed_string(dataset, tags::STUDY_DATE),
                time: trimmed_string(dataset, tags::STUDY_TIME),
                description: label_value(dataset, tags::STUDY_DESCRIPTION),
                series: Vec::new(),
            };
            (study, BTreeMap::new())
        });

        let series_uid = trimmed_string(dataset, tags::SERIES_INSTANCE_UID);
        series
            .entry(series_uid.clone())
            .or_insert_with(|| SeriesGroup {
                uid: series_uid.map(|uid| truncate_with_ellipsis(to_single_line(&uid), MAX_VALUE_CHARS)),
                number: int_value(dataset, tags::SERIES_NUMBER),
                modality: label_value(dataset, tags::MODALITY),
                description: label_value(dataset, tags::SERIES_DESCRIPTION),
                files: Vec::new(),
                tag_stats: HashMap::new(),
            })
            .files
            .push((filename.as_str(), &**dataset));
    }

    let mut patients: Vec<PatientGroup> = patients
        .into_values()
        .map(|(mut patient, studies)| {
            patient.studies = studies
                .into_values()
                .map(|(mut study, series)| {
                    study.series = series.into_values().collect();
                    study.series.sort_by(|a, b| {
                        (a.uid.is_none(), a.number.is_none(), a.number, &a.uid).cmp(&(
                            b.uid.is_none(),
                            b.number.is_none(),
                            b.number,
                            &b.uid,
                        ))
                    });
                    for series in &mut study.series {
                        series.files.sort_by_cached_key(|&(filename, dataset)| {
                            let instance_number = int_value(dataset, tags::INSTANCE_NUMBER);
                            (instance_number.is_none(), instance_number, filename)
                        });
                    }
                    study
                })
                .collect();
            patient.studies.sort_by(|a, b| {
                (a.uid.is_none(), a.date.is_none(), &a.date, &a.time, &a.uid).cmp(&(
                    b.uid.is_none(),
                    b.date.is_none(),
                    &b.date,
                    &b.time,
                    &b.uid,
                ))
            });
            patient
        })
        .collect();
    patients.sort_by(|a, b| {
        (!a.known, a.name.is_none(), &a.name, a.id.is_none(), &a.id).cmp(&(!b.known, b.name.is_none(), &b.name, b.id.is_none(), &b.id))
    });
    patients
}

fn add_hierarchy_node(tree_widget: &mut tree_widget::TreeWidget, parent_id: slotmap::DefaultKey, text: &str) -> slotmap::DefaultKey {
    let id = tree_widget.add_child(text, parent_id, None);
    tree_widget.set_open(id, true);
    id
}

/// Adds the content below a series node.
type SeriesContentFn<'f> = &'f dyn Fn(&mut tree_widget::TreeWidget, slotmap::DefaultKey, &SeriesGroup);

fn add_patient_nodes(
    tree_widget: &mut tree_widget::TreeWidget,
    parent_id: slotmap::DefaultKey,
    patient: &PatientGroup,
    compact: bool,
    add_content: SeriesContentFn,
) {
    if compact && let [study] = patient.studies.as_slice() {
        add_study_nodes(tree_widget, parent_id, study, Some(patient.text()), compact, add_content);
        return;
    }
    let patient_text = if patient.known {
        format!("Patient {}", patient.text())
    } else {
        patient.text()
    };
    let text = format!("{patient_text} {}", count_text(patient.studies.len(), "study", "studies"));
    let patient_id = add_hierarchy_node(tree_widget, parent_id, &text);
    for study in &patient.studies {
        add_study_nodes(tree_widget, patient_id, study, None, compact, add_content);
    }
}

fn add_study_nodes(
    tree_widget: &mut tree_widget::TreeWidget,
    parent_id: slotmap::DefaultKey,
    study: &StudyGroup,
    patient_text: Option<String>,
    compact: bool,
    add_content: SeriesContentFn,
) {
    if compact && let [series] = study.series.as_slice() {
        add_series_nodes(
            tree_widget,
            parent_id,
            series,
            [Some(study.text()), Some(series.text()), patient_text],
            add_content,
        );
        return;
    }
    let text = [Some(study.text()), patient_text]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let text = format!("{text} {}", count_text(study.series.len(), "series", "series"));
    let study_id = add_hierarchy_node(tree_widget, parent_id, &text);
    for series in &study.series {
        add_series_nodes(tree_widget, study_id, series, [None, Some(series.text()), None], add_content);
    }
}

fn add_series_nodes(
    tree_widget: &mut tree_widget::TreeWidget,
    parent_id: slotmap::DefaultKey,
    series: &SeriesGroup,
    text_parts: [Option<String>; 3],
    add_content: SeriesContentFn,
) {
    let text = text_parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let text = format!("{text} {}", count_text(series.files.len(), "file", "files"));
    let series_id = add_hierarchy_node(tree_widget, parent_id, &text);
    add_content(tree_widget, series_id, series);
}

fn add_file_nodes(tree_widget: &mut tree_widget::TreeWidget, parent_id: slotmap::DefaultKey, series: &SeriesGroup) {
    for &(filename, dataset) in &series.files {
        add_file_node(tree_widget, parent_id, filename, filename, dataset);
    }
}

/// Removes the series for which `keep` is false and the studies and patients left empty.
fn retain_series(patients: &mut Vec<PatientGroup>, keep: impl Fn(&SeriesGroup) -> bool) {
    for patient in patients.iter_mut() {
        for study in &mut patient.studies {
            study.series.retain(&keep);
        }
        patient.studies.retain(|study| !study.series.is_empty());
    }
    patients.retain(|patient| !patient.studies.is_empty());
}

/// Group → tag header → one element node per file of `series` for the tags with more than `min_diff` distinct values.
fn add_tag_sorted_nodes(tree_widget: &mut tree_widget::TreeWidget, parent_id: slotmap::DefaultKey, series: &SeriesGroup, min_diff: usize) {
    let mut group_nodes_by_tag_group: BTreeMap<u16, slotmap::DefaultKey> = BTreeMap::new();
    let mut tag_nodes_id_by_tag: BTreeMap<Tag, slotmap::DefaultKey> = BTreeMap::new();

    for &(filename, dataset) in &series.files {
        let file: Arc<str> = Arc::from(filename);
        for elem in dataset.iter() {
            let tag = elem.header().tag;
            let Some(&(num_values, max_length)) = series.tag_stats.get(&tag) else {
                continue;
            };
            if num_values <= min_diff {
                continue;
            }
            let group_node_id = *group_nodes_by_tag_group
                .entry(tag.group())
                .or_insert_with(|| tree_widget.add_child(&format!("{:04x}", tag.group()), parent_id, None));
            let tag_node_id = *tag_nodes_id_by_tag
                .entry(tag)
                .or_insert_with(|| tree_widget.add_child(&tag_sorted_header_text(elem, max_length), group_node_id, None));
            let source = Some(TagSource {
                tag,
                filename: file.clone(),
            });
            tree_widget.add_child(&tag_sorted_element_text(elem, filename, max_length), tag_node_id, source);
        }
    }
}

fn is_multi_frame(dataset: &FileDicomObject<InMemDicomObject>) -> bool {
    dataset
        .element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES)
        .ok()
        .and_then(|elem| elem.to_int::<i32>().ok())
        .is_some_and(|frames| frames > 1)
}

/// Determines why `read_header` failed for a file inside a directory.
fn skip_reason(path: &Path) -> SkipReason {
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

#[derive(Default)]
struct DirNode<'a> {
    dirs: BTreeMap<&'a str, DirNode<'a>>,
    /// Base name, key and dataset.
    files: Vec<(&'a str, &'a str, &'a Dataset)>,
    num_files: usize,
}

impl<'a> DirNode<'a> {
    fn insert(&mut self, key: &'a str, dataset: &'a Dataset) {
        let mut dir = self;
        let mut components = key.split('/').peekable();
        while let Some(component) = components.next() {
            dir.num_files += 1;
            if components.peek().is_none() {
                dir.files.push((component, key, dataset));
            } else {
                dir = dir.dirs.entry(component).or_default();
            }
        }
    }
}

fn add_dir_children(tree_widget: &mut tree_widget::TreeWidget, parent_id: slotmap::DefaultKey, dir: &DirNode) {
    for (&name, mut subdir) in &dir.dirs {
        let mut path = name.to_string();
        while subdir.files.is_empty()
            && subdir.dirs.len() == 1
            && let Some((&name, only_child)) = subdir.dirs.first_key_value()
        {
            path.push('/');
            path.push_str(name);
            subdir = only_child;
        }
        let text = format!("{path}/ {}", count_text(subdir.num_files, "file", "files"));
        let dir_id = tree_widget.add_child(&text, parent_id, None);
        add_dir_children(tree_widget, dir_id, subdir);
    }
    let mut files = dir.files.clone();
    files.sort_by_key(|&(name, _, _)| name);
    for (name, key, dataset) in files {
        add_file_node(tree_widget, parent_id, name, key, dataset);
    }
}

fn add_file_node(tree_widget: &mut tree_widget::TreeWidget, parent_id: slotmap::DefaultKey, text: &str, key: &str, dataset: &Dataset) {
    let file: Arc<str> = Arc::from(key);
    let file_id = tree_widget.add_child(text, parent_id, None);
    tree_widget.set_file(file_id, file.clone());
    read_data_into_tree(tree_widget, &file, dataset, file_id);
}

fn read_data_into_tree(
    tree_widget: &mut tree_widget::TreeWidget,
    filename: &Arc<str>,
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

fn text_and_source(filename: &Arc<str>, elem: &dicom_core::DataElement<InMemDicomObject>, tag: Tag) -> (String, Option<TagSource>) {
    let element_text = element_text(elem, tag);
    let source = Some(TagSource {
        tag,
        filename: filename.clone(),
    });
    (element_text, source)
}

fn read_seq(
    tree_widget: &mut tree_widget::TreeWidget,
    filename: &Arc<str>,
    seq: &dicom_core::value::DataSetSequence<InMemDicomObject>,
    parent_id: slotmap::DefaultKey,
) {
    let item_nodes = has_item_nodes(seq.items());
    for (idx, item) in seq.items().iter().enumerate() {
        let parent_id = if item_nodes {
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
pub fn to_single_line(value: &str) -> String {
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
            dicom_core::VR::OB | dicom_core::VR::UN => {
                let bytes = primitive_value.to_bytes();
                let hex_bytes: Vec<String> = bytes.iter().take(30).map(|b| format!("{:02X}", b)).collect();
                let ellipsis = if bytes.len() > 30 { " ..." } else { "" };
                format!("{}{}", hex_bytes.join(" "), ellipsis)
            }
            dicom_core::VR::OW => {
                let words = ow_words(primitive_value);
                let hex_words: Vec<String> = words.iter().take(15).map(|w| format!("{w:04X}")).collect();
                let ellipsis = if words.len() > 15 { " ..." } else { "" };
                format!("{}{}", hex_words.join(" "), ellipsis)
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

/// 16-bit words of an OW value; values not parsed as words are read as little-endian byte pairs.
pub fn ow_words(value: &dicom_core::PrimitiveValue) -> Cow<'_, [u16]> {
    match value {
        dicom_core::PrimitiveValue::U16(words) => Cow::Borrowed(&words[..]),
        other => Cow::Owned(
            other
                .to_bytes()
                .chunks(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]))
                .collect(),
        ),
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

fn tag_stats<'a>(datasets: impl IntoIterator<Item = &'a Dataset>) -> HashMap<Tag, TagStats> {
    let mut accumulators_by_tag: HashMap<Tag, TagStatsAccumulator> = HashMap::new();
    for dataset in datasets {
        for elem in dataset.iter() {
            accumulators_by_tag.entry(elem.header().tag).or_default().add(elem);
        }
    }
    accumulators_by_tag
        .iter()
        .filter_map(|(&tag, accumulator)| accumulator.stats().map(|stats| (tag, stats)))
        .collect()
}

fn max_defined_length(lengths: &HashSet<u32>) -> Option<u32> {
    lengths.iter().copied().filter(|&len| len != Length::UNDEFINED.0).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use std::collections::BTreeSet;
    use std::io::Write;

    #[test]
    fn series_summaries_group_by_series_and_sort_by_series_number_per_study() {
        let file = |study: &str, series: &str, number: Option<&str>| {
            let mut elements = vec![
                DataElement::new(tags::PATIENT_ID, VR::LO, PrimitiveValue::from("P")),
                DataElement::new(tags::STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from(study)),
                DataElement::new(tags::SERIES_INSTANCE_UID, VR::UI, PrimitiveValue::from(series)),
                DataElement::new(tags::MODALITY, VR::CS, PrimitiveValue::from("CT")),
            ];
            elements.extend(number.map(|number| DataElement::new(tags::SERIES_NUMBER, VR::IS, PrimitiveValue::from(number))));
            DicomData::test_dataset(elements)
        };
        let data = DicomData::from_datasets(
            true,
            vec![
                ("a", file("1", "1.9", Some("9"))),
                ("b", file("1", "1.2", Some("2"))),
                ("c", file("2", "2.1", Some("1"))),
                ("d", file("1", "1.9", Some("9"))),
                ("e", file("1", "1.x", None)),
            ],
        );
        let summaries = data.series_summaries(&["a", "b", "c", "d", "e", "missing"]);
        let files: Vec<&[&str]> = summaries.iter().map(|summary| summary.files.as_slice()).collect();

        assert_eq!(files, [&["b"][..], &["a", "d"], &["e"], &["c"]]);
        assert_eq!(summaries.iter().map(|summary| summary.study).collect::<Vec<_>>(), [0, 0, 0, 1]);
        assert_eq!(summaries[0].number, Some(2));
        assert_eq!(summaries[0].modality.as_deref(), Some("CT"));
    }
    use std::path::Path;

    fn sequence_of(items: Vec<InMemDicomObject>) -> TagElement {
        DataElement::new(
            tags::REFERENCED_IMAGE_SEQUENCE,
            VR::SQ,
            dicom_core::value::DataSetSequence::from(items),
        )
    }

    fn uid_item(uid: &str) -> InMemDicomObject {
        InMemDicomObject::from_element_iter([DataElement::new(
            tags::REFERENCED_SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from(uid),
        )])
    }

    #[test]
    fn test_changed_top_level_applies_operations_inside_items() {
        let top = sequence_of(vec![uid_item("1"), uid_item("2")]);
        let step = |item| {
            [SeqStep {
                tag: tags::REFERENCED_IMAGE_SEQUENCE,
                item,
            }]
        };
        let leaf = DataElement::new(tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("3"));

        let changed = changed_top_level(Some(&top), &step(1), ElementOp::Put(leaf.clone()))
            .unwrap()
            .unwrap();
        let values: Vec<_> = changed
            .items()
            .unwrap()
            .iter()
            .map(|item| {
                item.element(tags::REFERENCED_SOP_INSTANCE_UID)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .into_owned()
            })
            .collect();
        assert_eq!(values, ["1", "3"]);
        assert!(
            changed_top_level(Some(&top), &step(2), ElementOp::Put(leaf)).is_none(),
            "wrong item index"
        );
        assert!(
            changed_top_level(Some(&top), &step(0), ElementOp::Remove(tags::PATIENT_ID)).is_none(),
            "nothing to remove"
        );

        let pushed = changed_top_level(Some(&top), &[], ElementOp::PushItem(tags::REFERENCED_IMAGE_SEQUENCE))
            .unwrap()
            .unwrap();
        assert_eq!(pushed.items().unwrap().len(), 3);
        let removed = changed_top_level(Some(&top), &[], ElementOp::RemoveItem(tags::REFERENCED_IMAGE_SEQUENCE, 0))
            .unwrap()
            .unwrap();
        assert_eq!(removed.items().unwrap(), &[uid_item("2")]);
        assert!(changed_top_level(Some(&top), &[], ElementOp::RemoveItem(tags::REFERENCED_IMAGE_SEQUENCE, 2)).is_none());
        assert_eq!(
            changed_top_level(Some(&top), &[], ElementOp::Remove(tags::REFERENCED_IMAGE_SEQUENCE)),
            Some(None)
        );
        assert_eq!(top.items().unwrap().len(), 2, "the original is not changed");
    }

    #[test]
    fn test_refresh_sequence_nodes_detects_structure_changes() {
        let data = DicomData::from_datasets(
            false,
            vec![("f", DicomData::test_dataset(vec![sequence_of(vec![uid_item("1"), uid_item("2")])]))],
        );
        let mut tree = data.tree_sorted_by_filename();
        let sq_id = tree
            .nodes
            .iter()
            .find(|(_, node)| node.source.as_ref().is_some_and(|s| s.tag == tags::REFERENCED_IMAGE_SEQUENCE))
            .unwrap()
            .0;
        assert!(refresh_sequence_nodes(&mut tree, sq_id, &[uid_item("1"), uid_item("5")]));
        assert!(tree.nodes.values().any(|node| node.text.ends_with(": 5")));
        assert!(!refresh_sequence_nodes(&mut tree, sq_id, &[uid_item("1")]), "item count differs");
        assert!(
            !refresh_sequence_nodes(&mut tree, sq_id, &[uid_item("1"), InMemDicomObject::new_empty()]),
            "element removed"
        );
    }

    #[test]
    fn test_item_nodes_are_shown_for_several_items_or_one_empty_item() {
        assert!(!has_item_nodes(&[]));
        assert!(!has_item_nodes(&[uid_item("1")]));
        assert!(has_item_nodes(&[InMemDicomObject::new_empty()]));
        assert!(has_item_nodes(&[uid_item("1"), uid_item("2")]));
    }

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
        fs::write(dir.join("notes.txt"), b"not a dicom file").unwrap();
        fs::write(dir.join("readme.md"), b"not a dicom file").unwrap();
        fs::create_dir(dir.join("subdir")).unwrap();

        let dicom_data = DicomData::load(&dir, None).unwrap();
        let tree = dicom_data.tree_sorted_by_filename();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(tree.nodes[tree.root_id].children.len(), 1);
        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            vec![("notes.txt", SkipReason::NotDicom), ("readme.md", SkipReason::NotDicom)]
        );
        assert_eq!(
            dicom_data.skipped_files_message().as_deref(),
            Some("Skipped 2 files (not DICOM): notes.txt, readme.md")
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

        let dicom_data = DicomData::load(&dir, None).unwrap();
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

        let dicom_data = DicomData::load(&dir, None).unwrap();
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
        let dicom_data = DicomData::load(Path::new(TEST_DCM), None).unwrap();
        assert_eq!(dicom_data.num_files(), 1);
        assert_eq!(dicom_data.skipped_files_message(), None);
    }

    #[test]
    fn test_new_fails_on_directory_without_dicom_files() {
        let dir = temp_test_dir("empty");
        fs::write(dir.join(".DS_Store"), b"junk").unwrap();

        let result = DicomData::load(&dir, None);
        fs::remove_dir_all(&dir).unwrap();

        let err = result.unwrap_err().to_string();
        assert!(err.contains("no valid DICOM file found"), "{err}");
    }

    #[test]
    fn test_new_fails_on_invalid_single_file() {
        let dir = temp_test_dir("single");
        let file = dir.join(".DS_Store");
        fs::write(&file, b"junk").unwrap();

        let result = DicomData::load(&file, None);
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

        let dicom_data = DicomData::load(&dir, None).unwrap();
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

        let result = DicomData::load(&file, None);
        fs::remove_dir_all(&dir).unwrap();

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("failed to read DICOM file") && err.contains("not valid UTF-8"), "{err}");
    }

    #[test]
    fn test_new_fails_on_missing_path() {
        assert!(DicomData::load(Path::new("does/not/exist.dcm"), None).is_err());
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

        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        let path = dicom_data.file_path("a.dcm");
        let write_result = dicom_data.save_file("a.dcm");
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(path, dir.join("a.dcm"));
        assert!(write_result.is_ok(), "{write_result:?}");
    }

    #[test]
    fn test_save_fails_after_loaded_directory_was_renamed() {
        assert_real_test_dcm();
        let dir = temp_test_dir("dir-renamed");
        let renamed = dir.with_file_name(format!("{}-renamed", dir.file_name().unwrap().to_string_lossy()));
        let _ = fs::remove_dir_all(&renamed);
        fs::copy(TEST_DCM, dir.join("a.dcm")).unwrap();

        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        fs::rename(&dir, &renamed).unwrap();
        let path = dicom_data.file_path("a.dcm");
        let write_result = dicom_data.save_file("a.dcm");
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

        let dicom_data = DicomData::load(&file, None).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert!(dicom_data.dataset("a.dcm").is_some());
        assert_eq!(dicom_data.file_path("a.dcm"), file);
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
        let datasets_by_filename: BTreeMap<_, _> = datasets.into_iter().map(|(name, ds)| (name.to_string(), Arc::new(ds))).collect();
        DicomData {
            root_path: PathBuf::from(root_path),
            root_is_dir: false,
            datasets_by_filename,
            ..Default::default()
        }
    }

    fn study_element(tag: Tag, value: &str) -> TagElement {
        let vr = match tag {
            tags::PATIENT_NAME => VR::PN,
            tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID => VR::UI,
            tags::STUDY_DATE => VR::DA,
            tags::STUDY_TIME => VR::TM,
            tags::SERIES_NUMBER | tags::INSTANCE_NUMBER => VR::IS,
            tags::MODALITY => VR::CS,
            _ => VR::LO,
        };
        DataElement::new(tag, vr, PrimitiveValue::from(value))
    }

    fn study_dataset(values: &[(Tag, &str)]) -> FileDicomObject<InMemDicomObject> {
        in_mem_dataset(values.iter().map(|&(tag, value)| study_element(tag, value)).collect())
    }

    fn dir_data_from(datasets: Vec<(&str, FileDicomObject<InMemDicomObject>)>) -> DicomData {
        DicomData {
            root_is_dir: true,
            ..dicom_data_from("dir", datasets)
        }
    }

    /// Hierarchy node texts indented by depth, down to the file nodes.
    fn outline(tree: &tree_widget::TreeWidget) -> Vec<String> {
        fn walk(tree: &tree_widget::TreeWidget, id: tree_widget::Id, depth: usize, out: &mut Vec<String>) {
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

    fn subtree_texts(tree: &tree_widget::TreeWidget, id: tree_widget::Id) -> Vec<String> {
        let mut texts = vec![tree.nodes[id].text.clone()];
        for &child in &tree.nodes[id].children {
            texts.extend(subtree_texts(tree, child).into_iter().map(|text| format!("  {text}")));
        }
        texts
    }

    fn sample_study_data() -> DicomData {
        use tags::*;
        let doe = [(PATIENT_ID, "1"), (PATIENT_NAME, "Doe^John")];
        let thorax = [
            (STUDY_INSTANCE_UID, "1.1"),
            (STUDY_DATE, "20240115"),
            (STUDY_DESCRIPTION, "CT Thorax"),
        ];
        let axial = [
            (SERIES_INSTANCE_UID, "1.1.1"),
            (SERIES_NUMBER, "3"),
            (MODALITY, "CT"),
            (SERIES_DESCRIPTION, "Axial"),
        ];
        let mr = [(SERIES_INSTANCE_UID, "1.1.2"), (SERIES_NUMBER, "1"), (MODALITY, "MR")];
        let older = [(STUDY_INSTANCE_UID, "1.2"), (STUDY_DATE, "20230101")];
        let older_series = [(SERIES_INSTANCE_UID, "1.2.1"), (SERIES_NUMBER, "1"), (MODALITY, "CT")];
        let adams = [(PATIENT_ID, "2"), (PATIENT_NAME, "Adams^Ann")];
        let head = [(STUDY_INSTANCE_UID, "2.1"), (STUDY_DESCRIPTION, "Head")];
        let brain = [
            (SERIES_INSTANCE_UID, "2.1.1"),
            (SERIES_NUMBER, "5"),
            (MODALITY, "CT"),
            (SERIES_DESCRIPTION, "Brain"),
        ];
        let file = |parts: &[&[(Tag, &str)]]| study_dataset(&parts.concat());
        dir_data_from(vec![
            ("a.dcm", file(&[&doe, &thorax, &axial, &[(INSTANCE_NUMBER, "2")]])),
            ("b.dcm", file(&[&doe, &thorax, &axial, &[(INSTANCE_NUMBER, "1")]])),
            ("c.dcm", file(&[&doe, &thorax, &mr])),
            ("d.dcm", file(&[&doe, &older, &older_series])),
            ("e.dcm", file(&[&adams, &head, &brain])),
        ])
    }

    #[test]
    fn test_series_and_study_files_follow_the_study_order() {
        let data = sample_study_data();
        assert_eq!(data.series_files("a.dcm"), ["b.dcm", "a.dcm"]);
        assert_eq!(data.study_files("a.dcm"), ["c.dcm", "b.dcm", "a.dcm"]);
        assert_eq!(data.series_files("e.dcm"), ["e.dcm"]);
        assert!(data.series_files("missing.dcm").is_empty());
        assert_eq!(data.series_files_of(&["a.dcm", "e.dcm", "b.dcm"]), ["e.dcm", "b.dcm", "a.dcm"]);
    }

    #[test]
    fn test_tree_sorted_by_study_with_all_levels() {
        let dicom_data = sample_study_data();
        let tree = dicom_data.tree_sorted_by_study(false);
        assert_eq!(
            outline(&tree),
            [
                "Patient Adams^Ann (ID 2) (1 study)",
                "  Study Head (1 series)",
                "    Series 5 CT Brain (1 file)",
                "      e.dcm",
                "Patient Doe^John (ID 1) (2 studies)",
                "  Study 2023-01-01 (1 series)",
                "    Series 1 CT (1 file)",
                "      d.dcm",
                "  Study 2024-01-15 CT Thorax (2 series)",
                "    Series 1 MR (1 file)",
                "      c.dcm",
                "    Series 3 CT Axial (2 files)",
                "      b.dcm",
                "      a.dcm",
            ]
        );
    }

    #[test]
    fn test_tree_sorted_by_study_compact_merges_single_entries_per_patient_and_study() {
        let dicom_data = sample_study_data();
        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(
            outline(&tree),
            [
                "Study Head · Series 5 CT Brain · Adams^Ann (ID 2) (1 file)",
                "  e.dcm",
                "Patient Doe^John (ID 1) (2 studies)",
                "  Study 2023-01-01 · Series 1 CT (1 file)",
                "    d.dcm",
                "  Study 2024-01-15 CT Thorax (2 series)",
                "    Series 1 MR (1 file)",
                "      c.dcm",
                "    Series 3 CT Axial (2 files)",
                "      b.dcm",
                "      a.dcm",
            ]
        );
    }

    #[test]
    fn test_tree_sorted_by_study_compact_patient_with_one_study_of_several_series() {
        use tags::*;
        let common = [
            (PATIENT_NAME, "Doe^John"),
            (STUDY_INSTANCE_UID, "1.1"),
            (STUDY_DESCRIPTION, "CT Thorax"),
        ];
        let dicom_data = dir_data_from(vec![
            (
                "a.dcm",
                study_dataset(&[&common[..], &[(SERIES_INSTANCE_UID, "1.1.1"), (SERIES_NUMBER, "1")]].concat()),
            ),
            (
                "b.dcm",
                study_dataset(&[&common[..], &[(SERIES_INSTANCE_UID, "1.1.2"), (SERIES_NUMBER, "2")]].concat()),
            ),
        ]);
        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(
            outline(&tree),
            [
                "Study CT Thorax · Doe^John (2 series)",
                "  Series 1 (1 file)",
                "    a.dcm",
                "  Series 2 (1 file)",
                "    b.dcm",
            ]
        );
    }

    #[test]
    fn test_tree_sorted_by_study_single_series_is_top_level() {
        use tags::*;
        let common = [
            (PATIENT_NAME, "Doe^John"),
            (STUDY_INSTANCE_UID, "1.1"),
            (SERIES_INSTANCE_UID, "1.1.1"),
            (MODALITY, "CT"),
        ];
        let dicom_data = dir_data_from(vec![("a.dcm", study_dataset(&common)), ("b.dcm", study_dataset(&common))]);
        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(outline(&tree), ["Study 1.1 · Series CT · Doe^John (2 files)", "  a.dcm", "  b.dcm"]);
    }

    #[test]
    fn test_tree_sorted_by_study_opens_only_the_root() {
        let dicom_data = sample_study_data();
        for compact in [false, true] {
            let tree = dicom_data.tree_sorted_by_study(compact);
            for (id, node) in &tree.nodes {
                assert_eq!(tree.is_open(&id), id == tree.root_id, "{}", node.text);
            }
        }
    }

    fn open_hierarchy(tree: &mut tree_widget::TreeWidget) {
        let mut stack = tree.nodes[tree.root_id].children.clone();
        while let Some(id) = stack.pop() {
            if tree.nodes[id].file.is_none() {
                tree.set_open(id, true);
                stack.extend_from_slice(&tree.nodes[id].children);
            }
        }
    }

    #[test]
    fn test_tree_sorted_by_study_sorts_files_by_instance_number() {
        use tags::*;
        let file = |instance: Option<&str>| {
            let mut values = vec![(STUDY_INSTANCE_UID, "1"), (SERIES_INSTANCE_UID, "1.1")];
            values.extend(instance.map(|instance| (INSTANCE_NUMBER, instance)));
            study_dataset(&values)
        };
        let dicom_data = dir_data_from(vec![
            ("a.dcm", file(None)),
            ("b.dcm", file(Some("10"))),
            ("c.dcm", file(Some("9"))),
            ("d.dcm", file(Some("x"))),
            ("e.dcm", file(Some("9"))),
            ("f.dcm", file(Some("-1"))),
        ]);
        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(
            outline(&tree)[1..],
            ["  f.dcm", "  c.dcm", "  e.dcm", "  b.dcm", "  a.dcm", "  d.dcm"]
        );
    }

    #[test]
    fn test_tree_sorted_by_study_puts_unknown_buckets_last() {
        use tags::*;
        let dicom_data = dir_data_from(vec![
            ("a.dcm", study_dataset(&[(PATIENT_ID, " \0")])),
            ("b.dcm", study_dataset(&[(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "1.1")])),
            (
                "c.dcm",
                study_dataset(&[(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "1.2"), (SERIES_INSTANCE_UID, "1.2.1")]),
            ),
            ("d.dcm", study_dataset(&[(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "")])),
            ("e.dcm", study_dataset(&[(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "1.2")])),
            ("f.dcm", study_dataset(&[(PATIENT_NAME, "Zed")])),
        ]);
        let tree = dicom_data.tree_sorted_by_study(false);
        assert_eq!(
            outline(&tree),
            [
                "Patient Zed (1 study)",
                "  Unknown study (1 series)",
                "    Unknown series (1 file)",
                "      f.dcm",
                "Patient ID 1 (3 studies)",
                "  Study 1.1 (1 series)",
                "    Unknown series (1 file)",
                "      b.dcm",
                "  Study 1.2 (2 series)",
                "    Series 1.2.1 (1 file)",
                "      c.dcm",
                "    Unknown series (1 file)",
                "      e.dcm",
                "  Unknown study (1 series)",
                "    Unknown series (1 file)",
                "      d.dcm",
                "Unknown patient (1 study)",
                "  Unknown study (1 series)",
                "    Unknown series (1 file)",
                "      a.dcm",
            ]
        );
        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(outline(&tree).last().map(String::as_str), Some("  a.dcm"), "{:?}", outline(&tree));
        assert!(outline(&tree).contains(&"Unknown study · Unknown series · Unknown patient (1 file)".to_string()));
    }

    #[test]
    fn test_study_labels_format_date_and_omit_missing_parts() {
        use tags::*;
        let dicom_data = dir_data_from(vec![
            (
                "a.dcm",
                study_dataset(&[
                    (PATIENT_ID, "1"),
                    (STUDY_INSTANCE_UID, "1"),
                    (STUDY_DATE, "2024-1-5"),
                    (SERIES_INSTANCE_UID, "1.1"),
                ]),
            ),
            (
                "b.dcm",
                study_dataset(&[
                    (PATIENT_ID, "2"),
                    (STUDY_INSTANCE_UID, "2"),
                    (STUDY_DATE, "20240105 "),
                    (SERIES_INSTANCE_UID, "2.1"),
                    (SERIES_DESCRIPTION, "Line1\nLine2"),
                ]),
            ),
        ]);
        let tree = dicom_data.tree_sorted_by_study(true);
        let top_level = root_child_texts(&tree);
        assert_eq!(
            top_level,
            [
                "Study 2024-1-5 · Series 1.1 · ID 1 (1 file)",
                "Study 2024-01-05 · Series Line1↵Line2 · ID 2 (1 file)"
            ]
        );
    }

    #[test]
    fn test_tree_sorted_by_study_file_subtrees_equal_filename_order() {
        let dicom_data = sample_study_data();
        let by_filename = dicom_data.tree_sorted_by_filename();
        let file_subtrees = |tree: &tree_widget::TreeWidget| {
            let mut subtrees: Vec<_> = tree
                .nodes
                .iter()
                .filter(|(_, node)| node.file.is_some())
                .map(|(id, _)| subtree_texts(tree, id))
                .collect();
            subtrees.sort();
            subtrees
        };
        assert_eq!(file_subtrees(&by_filename).len(), 5);
        for compact in [false, true] {
            assert_eq!(file_subtrees(&dicom_data.tree_sorted_by_study(compact)), file_subtrees(&by_filename));
        }
    }

    #[test]
    fn test_tree_sorted_by_study_single_file_falls_back_and_empty_does_not_panic() {
        let dicom_data = dicom_data_from(
            "does-not-exist.dcm",
            vec![("does-not-exist.dcm", in_mem_dataset(vec![text_element("Doe^John")]))],
        );
        assert!(is_filename_tree(&dicom_data.tree_sorted_by_study(true)));

        for dicom_data in [dicom_data_from("does-not-exist.dcm", vec![]), dir_data_from(vec![])] {
            for compact in [false, true] {
                let tree = dicom_data.tree_sorted_by_study(compact);
                assert!(tree.nodes[tree.root_id].children.is_empty());
            }
        }
    }

    #[test]
    fn test_trimmed_string() {
        let dataset = study_dataset(&[
            (tags::PATIENT_ID, "  ABC \0"),
            (tags::PATIENT_NAME, " \0"),
            (tags::STUDY_DESCRIPTION, ""),
        ]);
        assert_eq!(trimmed_string(&dataset, tags::PATIENT_ID), Some("ABC".to_string()));
        assert_eq!(trimmed_string(&dataset, tags::PATIENT_NAME), None);
        assert_eq!(trimmed_string(&dataset, tags::STUDY_DESCRIPTION), None);
        assert_eq!(trimmed_string(&dataset, tags::SERIES_DESCRIPTION), None);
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
            tag_stats(dicom_data.datasets_by_filename.values().map(|dataset| &**dataset))[&dicom_dictionary_std::tags::INSTITUTION_ADDRESS],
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
        let comments = |value: &str| DataElement::new(tags::PATIENT_COMMENTS, VR::LT, PrimitiveValue::from(value));
        let dicom_data = dicom_data_from(
            "dir",
            vec![
                ("a", in_mem_dataset(vec![text_element("Same"), comments("1")])),
                ("b", in_mem_dataset(vec![text_element("Same"), comments("2")])),
            ],
        );

        let tree = dicom_data.tree_sorted_by_tag(1);

        assert_eq!(root_child_texts(&tree), vec!["0010".to_string()]);
        let group_0010 = tree.nodes[tree.root_id].children[0];
        assert_eq!(tree.nodes[group_0010].children.len(), 1);
        assert!(tree.nodes.values().all(|node| !node.children.is_empty() || node.source.is_some()));
    }

    /// Open nodes (the hierarchy) below the root, indented by depth.
    fn hierarchy_outline(tree: &tree_widget::TreeWidget) -> Vec<String> {
        fn walk(tree: &tree_widget::TreeWidget, id: tree_widget::Id, depth: usize, out: &mut Vec<String>) {
            for &child in tree.nodes[id].children.iter().filter(|id| tree.is_open(id)) {
                out.push(format!("{}{}", "  ".repeat(depth), tree.nodes[child].text));
                walk(tree, child, depth + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(tree, tree.root_id, 0, &mut out);
        out
    }

    fn source_files_below(tree: &tree_widget::TreeWidget, id: tree_widget::Id) -> BTreeSet<String> {
        let mut files = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            files.extend(tree.nodes[id].source.as_ref().map(|s| s.filename.to_string()));
            stack.extend(&tree.nodes[id].children);
        }
        files
    }

    fn tag_texts_below(tree: &tree_widget::TreeWidget, id: tree_widget::Id, tag: Tag) -> Vec<String> {
        let mut stack = vec![id];
        let mut header = None;
        let mut texts = Vec::new();
        while let Some(id) = stack.pop() {
            let node = &tree.nodes[id];
            if node.source.as_ref().is_some_and(|s| s.tag == tag) && !tree.has_ancestor_with_source(id) {
                header = node.parent_id;
                texts.push(node.text.clone());
            }
            stack.extend(node.children.iter().rev());
        }
        header.map(|id| tree.nodes[id].text.clone()).into_iter().chain(texts).collect()
    }

    /// Patient 1, study 1.1 with three series: 1.1.1 (a, b: StationName differs), 1.1.2 (c, d: InstanceNumber differs)
    /// and 1.1.3 (e). Manufacturer is the same within each series but differs between 1.1.1 and 1.1.2.
    fn per_series_data() -> DicomData {
        use tags::*;
        let file = |series: &str, number: &str, values: &[(Tag, &str)]| {
            let ids = [
                (PATIENT_ID, "1"),
                (STUDY_INSTANCE_UID, "1.1"),
                (SERIES_INSTANCE_UID, series),
                (SERIES_NUMBER, number),
            ];
            study_dataset(&[&ids[..], values].concat())
        };
        dir_data_from(vec![
            ("a.dcm", file("1.1.1", "1", &[(MANUFACTURER, "X"), (STATION_NAME, "S1")])),
            ("b.dcm", file("1.1.1", "1", &[(MANUFACTURER, "X"), (STATION_NAME, "S22")])),
            (
                "c.dcm",
                file("1.1.2", "2", &[(MANUFACTURER, "Y"), (STATION_NAME, "T"), (INSTANCE_NUMBER, "1")]),
            ),
            (
                "d.dcm",
                file("1.1.2", "2", &[(MANUFACTURER, "Y"), (STATION_NAME, "T"), (INSTANCE_NUMBER, "2")]),
            ),
            ("e.dcm", file("1.1.3", "3", &[(MANUFACTURER, "Z")])),
        ])
    }

    #[test]
    fn test_tree_sorted_by_tag_groups_by_series_with_own_tag_subtrees() {
        let dicom_data = per_series_data();
        let tree = dicom_data.tree_sorted_by_tag(0);

        assert_eq!(
            hierarchy_outline(&tree),
            [
                "Study 1.1 · ID 1 (3 series)",
                "  Series 1 (2 files)",
                "  Series 2 (2 files)",
                "  Series 3 (1 file)"
            ]
        );
        let study = tree.nodes[tree.root_id].children[0];
        let series = tree.nodes[study].children.clone();
        let files: Vec<_> = series.iter().map(|&id| source_files_below(&tree, id)).collect();
        assert_eq!(
            files,
            [
                BTreeSet::from(["a.dcm".to_string(), "b.dcm".to_string()]),
                BTreeSet::from(["c.dcm".to_string(), "d.dcm".to_string()]),
                BTreeSet::from(["e.dcm".to_string()]),
            ]
        );
        for &id in &series {
            assert!(tree.nodes[id].children.iter().all(|&group| tree.nodes[group].text.len() == 4));
        }

        assert_eq!(
            tag_texts_below(&tree, series[0], tags::STATION_NAME),
            ["1010 StationName (LO)", "S1 [2] - a.dcm", "S22[3] - b.dcm"]
        );
        assert_eq!(
            tag_texts_below(&tree, series[1], tags::STATION_NAME),
            ["1010 StationName (LO, 1)", "T[1] - c.dcm", "T[1] - d.dcm"],
            "field width and lengths are computed per series"
        );
    }

    #[test]
    fn test_tree_sorted_by_tag_diffs_are_computed_per_series() {
        let dicom_data = per_series_data();
        let tree = dicom_data.tree_sorted_by_tag(1);

        assert_eq!(
            hierarchy_outline(&tree),
            ["Study 1.1 · ID 1 (2 series)", "  Series 1 (2 files)", "  Series 2 (2 files)"],
            "series without differing tags are omitted"
        );
        let study = tree.nodes[tree.root_id].children[0];
        let series = tree.nodes[study].children.clone();
        let tags_below = |id| {
            let mut tags: Vec<Tag> = tree
                .nodes
                .iter()
                .filter(|&(node_id, node)| node.source.is_some() && tree.ancestors_and_self(node_id).contains(&id))
                .map(|(_, node)| node.source.as_ref().unwrap().tag)
                .collect();
            tags.sort();
            tags.dedup();
            tags
        };
        assert_eq!(tags_below(series[0]), [tags::STATION_NAME]);
        assert_eq!(tags_below(series[1]), [tags::INSTANCE_NUMBER]);
        assert!(
            !tree
                .nodes
                .values()
                .any(|node| node.source.as_ref().is_some_and(|s| s.tag == tags::MANUFACTURER)),
            "values differing only between series are no diff"
        );
    }

    #[test]
    fn test_tree_sorted_by_tag_uses_the_compact_hierarchy_of_the_study_order() {
        let dicom_data = sample_study_data();
        let mut by_study = dicom_data.tree_sorted_by_study(true);
        open_hierarchy(&mut by_study);
        let by_tag = dicom_data.tree_sorted_by_tag(0);
        assert_eq!(hierarchy_outline(&by_tag), hierarchy_outline(&by_study));
        assert_eq!(hierarchy_outline(&by_tag).len(), 6);
    }

    #[test]
    fn test_tree_sorted_by_tag_puts_files_without_uids_into_the_unknown_bucket() {
        use tags::*;
        let known = [(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "1.1"), (SERIES_INSTANCE_UID, "1.1.1")];
        let dicom_data = dir_data_from(vec![
            ("a.dcm", study_dataset(&known)),
            ("b.dcm", study_dataset(&known)),
            ("c.dcm", study_dataset(&[(STATION_NAME, "C")])),
            ("d.dcm", study_dataset(&[(STATION_NAME, "D")])),
        ]);

        let tree = dicom_data.tree_sorted_by_tag(0);

        let mut by_study = dicom_data.tree_sorted_by_study(true);
        open_hierarchy(&mut by_study);
        assert_eq!(hierarchy_outline(&tree), hierarchy_outline(&by_study));
        let top_level = &tree.nodes[tree.root_id].children;
        assert_eq!(top_level.len(), 2);
        assert_eq!(
            tree.nodes[top_level[1]].text,
            "Unknown study · Unknown series · Unknown patient (2 files)"
        );
        assert_eq!(
            source_files_below(&tree, top_level[1]),
            BTreeSet::from(["c.dcm".to_string(), "d.dcm".to_string()])
        );
        let tree = dicom_data.tree_sorted_by_tag(1);
        assert_eq!(tree.nodes[tree.root_id].children.len(), 1);
        assert_eq!(tag_texts_below(&tree, tree.root_id, STATION_NAME).len(), 3);
    }

    #[test]
    fn test_tree_sorted_by_tag_single_series_has_no_hierarchy_nodes() {
        use tags::*;
        let ids = [(PATIENT_ID, "1"), (STUDY_INSTANCE_UID, "1.1"), (SERIES_INSTANCE_UID, "1.1.1")];
        let dicom_data = dir_data_from(vec![
            ("a.dcm", study_dataset(&[&ids[..], &[(STATION_NAME, "A")]].concat())),
            ("b.dcm", study_dataset(&[&ids[..], &[(STATION_NAME, "B")]].concat())),
        ]);

        for min_diff in [0, 1] {
            let tree = dicom_data.tree_sorted_by_tag(min_diff);
            assert!(hierarchy_outline(&tree).is_empty());
            assert!(
                root_child_texts(&tree).iter().all(|text| text.len() == 4),
                "{:?}",
                root_child_texts(&tree)
            );
        }
        let tree = dicom_data.tree_sorted_by_tag(1);
        assert_eq!(root_child_texts(&tree), ["0008"]);
    }

    #[test]
    fn test_tree_sorted_by_tag_without_any_differing_series_is_empty() {
        use tags::*;
        let dicom_data = dir_data_from(vec![
            ("a.dcm", study_dataset(&[(PATIENT_ID, "1")])),
            ("b.dcm", study_dataset(&[(PATIENT_ID, "2")])),
        ]);
        let tree = dicom_data.tree_sorted_by_tag(1);
        assert!(tree.nodes[tree.root_id].children.is_empty());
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
                ("a", in_mem_dataset(vec![text_element("AB"), study_element(tags::PATIENT_ID, "1")])),
                ("b", in_mem_dataset(vec![undefined_len, study_element(tags::PATIENT_ID, "1")])),
            ],
        );
        assert_eq!(
            tag_stats(dicom_data.datasets_by_filename.values().map(|dataset| &**dataset))[&dicom_dictionary_std::tags::PATIENT_NAME],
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
            tag_stats(same.datasets_by_filename.values().map(|dataset| &**dataset))[&dicom_dictionary_std::tags::PATIENT_NAME],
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
            tag_stats(differ.datasets_by_filename.values().map(|dataset| &**dataset))[&dicom_dictionary_std::tags::PATIENT_NAME],
            (2, Some(4))
        );
    }

    fn num_distinct_values(tag: Tag, elements: Vec<TagElement>) -> usize {
        let datasets: BTreeMap<String, Dataset> = elements
            .into_iter()
            .enumerate()
            .map(|(i, elem)| (format!("{i}.dcm"), in_mem_dataset(vec![elem])))
            .collect();
        tag_stats(datasets.values())[&tag].0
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

    fn copy_test_dcm(dir: &Path, key: &str) -> PathBuf {
        let path = dir.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(TEST_DCM, &path).unwrap();
        path
    }

    fn keys(dicom_data: &DicomData) -> Vec<&str> {
        dicom_data.datasets_by_filename.keys().map(String::as_str).collect()
    }

    #[test]
    fn test_load_reads_nested_directories_with_relative_path_keys() {
        assert_real_test_dcm();
        let dir = temp_test_dir("nested");
        for key in ["b.dcm", "sub/a.dcm", "sub/deeper/c.dcm", "other/a.dcm"] {
            copy_test_dcm(&dir, key);
        }
        fs::create_dir_all(dir.join("empty/also-empty")).unwrap();
        fs::write(dir.join("sub/notes.txt"), b"not a dicom file").unwrap();
        fs::create_dir_all(dir.join("only-junk")).unwrap();
        fs::write(dir.join("only-junk/x.txt"), b"junk").unwrap();

        let progress_calls = std::sync::Mutex::new(Vec::new());
        let progress = |done: usize, total: usize| progress_calls.lock().unwrap().push((done, total));
        let dicom_data = DicomData::load(&dir, Some(&progress)).unwrap();
        let tree = dicom_data.tree_sorted_by_filename();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(keys(&dicom_data), ["b.dcm", "other/a.dcm", "sub/a.dcm", "sub/deeper/c.dcm"]);
        assert_eq!(dicom_data.file_path("sub/deeper/c.dcm"), dir.join("sub/deeper/c.dcm"));
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            [("only-junk/x.txt", SkipReason::NotDicom), ("sub/notes.txt", SkipReason::NotDicom)]
        );
        let mut calls = progress_calls.into_inner().unwrap();
        calls.sort();
        assert_eq!(calls, (1..=6).map(|done| (done, 6)).collect::<Vec<_>>());
        assert_eq!(
            root_child_texts(&tree),
            ["other/ (1 file)", "sub/ (2 files)", "b.dcm"],
            "empty directories and directories without DICOM files have no node"
        );
    }

    #[test]
    fn test_load_ignores_hidden_entries_and_dicomdir_silently() {
        assert_real_test_dcm();
        let dir = temp_test_dir("hidden");
        copy_test_dcm(&dir, "a.dcm");
        copy_test_dcm(&dir, ".hidden.dcm");
        copy_test_dcm(&dir, ".git/b.dcm");
        copy_test_dcm(&dir, "sub/.c.dcm");
        fs::write(dir.join(".DS_Store"), b"junk").unwrap();
        fs::write(dir.join("DICOMDIR"), b"junk").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/DicomDir"), b"junk").unwrap();

        let dicom_data = DicomData::load(&dir, None).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(keys(&dicom_data), ["a.dcm"]);
        assert_eq!(dicom_data.skipped_files_message(), None);
    }

    #[cfg(unix)]
    #[test]
    fn test_load_follows_symlinked_files_but_not_directories() {
        use std::os::unix::fs::symlink;
        assert_real_test_dcm();
        let dir = temp_test_dir("symlinks");
        let real = copy_test_dcm(&dir, "real/a.dcm");
        symlink(dir.join("real"), dir.join("linked-dir")).unwrap();
        symlink(&dir, dir.join("real/loop")).unwrap();
        symlink(&real, dir.join("linked.dcm")).unwrap();
        symlink(dir.join("missing.dcm"), dir.join("broken.dcm")).unwrap();

        let dicom_data = DicomData::load(&dir, None).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(keys(&dicom_data), ["linked.dcm", "real/a.dcm"]);
        assert_eq!(skipped_names_and_reasons(&dicom_data), [("broken.dcm", SkipReason::Unreadable)]);
    }

    #[cfg(unix)]
    #[test]
    fn test_save_writes_through_a_symlinked_file() {
        assert_real_test_dcm();
        let dir = temp_test_dir("symlink-save");
        let real = copy_test_dcm(&dir, "real/a.dcm");
        std::os::unix::fs::symlink(&real, dir.join("linked.dcm")).unwrap();
        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        dicom_data.datasets_by_filename.remove("real/a.dcm");
        set_patient_name(&mut dicom_data, "linked.dcm", "Linked^Name");

        let result = dicom_data.save_file("linked.dcm");
        let link_is_symlink = fs::symlink_metadata(dir.join("linked.dcm")).unwrap().file_type().is_symlink();
        let saved_name = patient_name_on_disk(&real);
        fs::remove_dir_all(&dir).unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert!(link_is_symlink);
        assert_eq!(saved_name, "Linked^Name");
    }

    #[cfg(unix)]
    #[test]
    fn test_load_reports_directory_with_non_utf8_name_once() {
        use std::os::unix::ffi::OsStrExt;
        assert_real_test_dcm();
        let dir = temp_test_dir("non-utf8-subdir");
        copy_test_dcm(&dir, "a.dcm");
        let bad_dir = dir.join("sub").join(std::ffi::OsStr::from_bytes(b"bad\xff"));
        if let Err(err) = fs::create_dir_all(&bad_dir) {
            eprintln!("skipping test: file system rejects non-UTF-8 file names ({err})");
            fs::remove_dir_all(&dir).unwrap();
            return;
        }
        fs::copy(TEST_DCM, bad_dir.join("x.dcm")).unwrap();
        fs::copy(TEST_DCM, bad_dir.join("y.dcm")).unwrap();

        let dicom_data = DicomData::load(&dir, None).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(keys(&dicom_data), ["a.dcm"]);
        assert_eq!(
            skipped_names_and_reasons(&dicom_data),
            [("sub/bad\u{FFFD}", SkipReason::NonUtf8Name)]
        );
    }

    #[test]
    fn test_load_accepts_trailing_slash_and_dot_paths() {
        assert_real_test_dcm();
        let dir = temp_test_dir("trailing");
        copy_test_dcm(&dir, "sub/a.dcm");
        let with_slash = PathBuf::from(format!("{}/", dir.display()));
        let with_dot = dir.join(".");

        let loaded = [&with_slash, &with_dot].map(|path| DicomData::load(path, None).unwrap());
        let canonical_paths = loaded
            .each_ref()
            .map(|dicom_data| fs::canonicalize(dicom_data.file_path("sub/a.dcm")).unwrap());
        let expected = fs::canonicalize(dir.join("sub/a.dcm")).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        for (dicom_data, path) in loaded.iter().zip(canonical_paths) {
            assert_eq!(keys(dicom_data), ["sub/a.dcm"]);
            assert_eq!(path, expected);
        }
    }

    #[test]
    fn test_tree_sorted_by_filename_shows_directories_first_with_merged_chains() {
        let dataset = || in_mem_dataset(vec![text_element("Doe^John")]);
        let dicom_data = dir_data_from(
            [
                "z.dcm",
                "a/y.dcm",
                "a/x.dcm",
                "a-b/k.dcm",
                "b/c/d/f.dcm",
                "b/c/d/e.dcm",
                "m/n/g.dcm",
                "m/h.dcm",
            ]
            .into_iter()
            .map(|key| (key, dataset()))
            .collect(),
        );
        let tree = dicom_data.tree_sorted_by_filename();
        assert_eq!(
            outline(&tree),
            [
                "a/ (2 files)",
                "  x.dcm",
                "  y.dcm",
                "a-b/ (1 file)",
                "  k.dcm",
                "b/c/d/ (2 files)",
                "  e.dcm",
                "  f.dcm",
                "m/ (2 files)",
                "  n/ (1 file)",
                "    g.dcm",
                "  h.dcm",
                "z.dcm",
            ]
        );
        assert_eq!(
            outline_file_keys(&tree),
            [
                "a/x.dcm",
                "a/y.dcm",
                "a-b/k.dcm",
                "b/c/d/e.dcm",
                "b/c/d/f.dcm",
                "m/n/g.dcm",
                "m/h.dcm",
                "z.dcm"
            ]
        );
    }

    /// File keys of the file nodes in tree order.
    fn outline_file_keys(tree: &tree_widget::TreeWidget) -> Vec<String> {
        let mut keys = Vec::new();
        let mut stack = vec![tree.root_id];
        while let Some(id) = stack.pop() {
            match &tree.nodes[id].file {
                Some(file) => keys.push(file.to_string()),
                None => stack.extend(tree.nodes[id].children.iter().rev()),
            }
        }
        keys
    }

    #[test]
    fn test_tree_sorted_by_filename_flat_directory_and_single_file_are_unchanged() {
        let dataset = || in_mem_dataset(vec![text_element("Doe^John")]);
        let flat = dir_data_from(vec![("b.dcm", dataset()), ("a.dcm", dataset())]);
        let tree = flat.tree_sorted_by_filename();
        assert_eq!(root_child_texts(&tree), ["a.dcm", "b.dcm"]);
        assert_eq!(outline_file_keys(&tree), ["a.dcm", "b.dcm"]);

        let single = dicom_data_from("dir/a.dcm", vec![("a.dcm", dataset())]);
        let tree = single.tree_sorted_by_filename();
        assert_eq!(tree.nodes[tree.root_id].file.as_deref(), Some("a.dcm"));
        assert!(is_filename_tree(&tree));
    }

    #[test]
    fn test_tag_and_study_orders_label_files_by_relative_path() {
        let patient = |name: &str| study_dataset(&[(tags::PATIENT_ID, "1"), (tags::PATIENT_NAME, name)]);
        let dicom_data = dir_data_from(vec![("s1/a.dcm", patient("Doe^John")), ("s2/a.dcm", patient("Doe^Jane"))]);

        let tree = dicom_data.tree_sorted_by_tag(1);
        let texts: Vec<&str> = tree.nodes.values().map(|node| node.text.as_str()).collect();
        assert!(texts.contains(&"Doe^John[8] - s1/a.dcm"), "{texts:?}");
        assert!(texts.contains(&"Doe^Jane[8] - s2/a.dcm"), "{texts:?}");

        let tree = dicom_data.tree_sorted_by_study(true);
        assert_eq!(
            outline(&tree),
            [
                "Unknown study · Unknown series · Doe^John (ID 1) (2 files)",
                "  s1/a.dcm",
                "  s2/a.dcm"
            ]
        );
        assert_eq!(outline_file_keys(&tree), ["s1/a.dcm", "s2/a.dcm"]);
    }

    #[test]
    fn test_dir_node_text_is_not_colored_as_a_tag_group() {
        let spans = crate::theme::node_spans("0010/ (2 files)", 2);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].style, crate::theme::node_spans("x.dcm", 2)[0].style);
    }

    fn patient_name_on_disk(path: &Path) -> String {
        trimmed_string(&file_open::open_file(path).unwrap(), tags::PATIENT_NAME).unwrap_or_default()
    }

    fn set_patient_name(dicom_data: &mut DicomData, key: &str, name: &str) {
        let source = TagSource {
            tag: tags::PATIENT_NAME,
            filename: key.into(),
        };
        dicom_data
            .dicom_obj_for_source_mut(&source)
            .unwrap()
            .put_element(text_element(name));
    }

    #[test]
    fn test_load_reads_headers_only_and_full_dataset_adds_pixel_data() {
        assert_real_test_dcm();
        let dir = temp_test_dir("headers-only");
        copy_test_dcm(&dir, "sub/a.dcm");
        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        set_patient_name(&mut dicom_data, "sub/a.dcm", "Edited^Name");

        let header_has_pixel_data = dicom_data.dataset("sub/a.dcm").unwrap().element(tags::PIXEL_DATA).is_ok();
        let full = dicom_data.full_dataset("sub/a.dcm");
        fs::remove_dir_all(&dir).unwrap();

        assert!(!header_has_pixel_data);
        let full = full.unwrap();
        let original = file_open::open_file(TEST_DCM).unwrap();
        assert_eq!(
            full.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap(),
            original.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap()
        );
        assert_eq!(trimmed_string(&full, tags::PATIENT_NAME).as_deref(), Some("Edited^Name"));
        assert!(dicom_data.full_dataset("missing.dcm").is_err());
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn test_save_file_keeps_pixel_data_and_trailing_elements() {
        assert_real_test_dcm();
        let dir = temp_test_dir("save-full");
        let path = dir.join("sub/a.dcm");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut original = file_open::open_file(TEST_DCM).unwrap();
        original.put(dicom_core::DataElement::new(
            tags::DATA_SET_TRAILING_PADDING,
            VR::OB,
            PrimitiveValue::from(vec![0_u8; 4]),
        ));
        original.write_to_file(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        set_patient_name(&mut dicom_data, "sub/a.dcm", "Saved^Name");

        let result = dicom_data.save_file("sub/a.dcm");
        let saved = file_open::open_file(&path).unwrap();
        let dir_entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        #[cfg(unix)]
        let saved_mode = mode(&path);
        set_patient_name(&mut dicom_data, "sub/a.dcm", "Second^Save");
        let second_result = dicom_data.save_file("sub/a.dcm");
        let second_name = patient_name_on_disk(&path);
        fs::remove_dir_all(&dir).unwrap();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(trimmed_string(&saved, tags::PATIENT_NAME).as_deref(), Some("Saved^Name"));
        assert_eq!(
            saved.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap(),
            original.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap()
        );
        assert!(saved.element(tags::DATA_SET_TRAILING_PADDING).is_ok());
        assert_eq!(dir_entries, ["a.dcm"], "no temporary file left");
        #[cfg(unix)]
        assert_eq!(saved_mode, 0o640);
        assert!(second_result.is_ok(), "saving again after a save: {second_result:?}");
        assert_eq!(second_name, "Second^Save");
    }

    fn rle_file(path: &Path) -> FileDicomObject<InMemDicomObject> {
        let frames: Vec<Vec<u8>> = [[1u16, 2, 3, 4], [500, 600, 700, 800]]
            .iter()
            .map(|samples| crate::pixel_codec::tests::rle_encode(samples, 1, 2))
            .collect();
        let offsets = vec![0, 8 + frames[0].len() as u32];
        let obj = InMemDicomObject::from_element_iter([
            DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.7")),
            DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("2.25.1")),
            DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(2_u16)),
            DataElement::new(tags::COLUMNS, VR::US, PrimitiveValue::from(2_u16)),
            DataElement::new(tags::BITS_ALLOCATED, VR::US, PrimitiveValue::from(16_u16)),
            DataElement::new(tags::PHOTOMETRIC_INTERPRETATION, VR::CS, PrimitiveValue::from("MONOCHROME2")),
            frames_element("2"),
            DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                dicom_core::value::Value::PixelSequence(dicom_core::value::PixelFragmentSequence::new(offsets, frames)),
            ),
        ]);
        let file = obj
            .with_meta(dicom_object::meta::FileMetaTableBuilder::new().transfer_syntax(dicom_dictionary_std::uids::RLE_LOSSLESS))
            .unwrap();
        file.write_to_file(path).unwrap();
        file
    }

    #[test]
    fn test_save_file_keeps_encapsulated_pixel_data() {
        let dir = temp_test_dir("save-encapsulated");
        let rle = rle_file(&dir.join("rle.dcm"));
        fs::copy("testdata-compressed/jpeg-lossless-sv1-signed16.dcm", dir.join("jpeg.dcm")).unwrap();
        let jpeg = file_open::open_file(dir.join("jpeg.dcm")).unwrap();
        let mut dicom_data = DicomData::load(&dir, None).unwrap();

        let mut results = Vec::new();
        for (key, original) in [("rle.dcm", &rle), ("jpeg.dcm", &jpeg)] {
            set_patient_name(&mut dicom_data, key, "Saved^Name");
            let result = dicom_data.save_file(key).map_err(|err| err.to_string());
            let saved = file_open::open_file(dir.join(key)).unwrap();
            let decoded = crate::kitty_image::decode_frame(crate::kitty_image::PixelSource::file(&saved, None), 1);
            results.push((key, result, original.clone(), saved, decoded));
        }
        fs::remove_dir_all(&dir).unwrap();

        for (key, result, original, saved, decoded) in results {
            assert_eq!(result, Ok(()), "{key}");
            assert_eq!(trimmed_string(&saved, tags::PATIENT_NAME).as_deref(), Some("Saved^Name"), "{key}");
            assert_eq!(saved.meta().transfer_syntax(), original.meta().transfer_syntax(), "{key}");
            let pixels = |file: &FileDicomObject<InMemDicomObject>| file.element(tags::PIXEL_DATA).unwrap().value().clone();
            assert!(matches!(pixels(&saved), dicom_core::value::Value::PixelSequence(_)), "{key}");
            assert_eq!(pixels(&saved), pixels(&original), "{key}: offset table and fragments");
            assert!(decoded.is_ok(), "{key}: {decoded:?}");
        }
    }

    #[test]
    fn test_save_file_refuses_when_file_changed_or_vanished_on_disk() {
        assert_real_test_dcm();
        let dir = temp_test_dir("save-changed");
        let changed = copy_test_dcm(&dir, "sub/changed.dcm");
        let deleted = copy_test_dcm(&dir, "sub/deleted.dcm");
        let mut dicom_data = DicomData::load(&dir, None).unwrap();
        set_patient_name(&mut dicom_data, "sub/changed.dcm", "Not^Saved");
        fs::OpenOptions::new()
            .append(true)
            .open(&changed)
            .unwrap()
            .write_all(b"xx")
            .unwrap();
        fs::remove_file(&deleted).unwrap();

        let changed_result = dicom_data.save_file("sub/changed.dcm");
        let deleted_result = dicom_data.save_file("sub/deleted.dcm");
        let changed_bytes = fs::read(&changed).unwrap();
        let deleted_exists = deleted.exists();
        fs::remove_dir_all(&dir).unwrap();

        let err = format!("{:#}", changed_result.unwrap_err());
        assert!(err.contains("changed on disk since loading"), "{err}");
        assert_eq!(changed_bytes.len() as u64, fs::metadata(TEST_DCM).unwrap().len() + 2);
        assert!(deleted_result.is_err());
        assert!(!deleted_exists);
    }
}

#[cfg(test)]
mod load_timing {
    use super::*;
    use std::time::Instant;

    const BENCH_DIR_ENV: &str = "DCMTAGGER_BENCH_DIR";

    fn tree_stats(tree: &tree_widget::TreeWidget) -> String {
        let text_bytes: usize = tree.nodes.values().map(|node| node.text.capacity()).sum();
        let child_bytes: usize = tree
            .nodes
            .values()
            .map(|node| node.children.capacity() * size_of::<tree_widget::Id>())
            .sum();
        let estimate = tree.nodes.len() * size_of::<tree_widget::TreeNode>() + text_bytes + child_bytes;
        format!("{} nodes, ~{} MiB", tree.nodes.len(), estimate >> 20)
    }

    /// Prints load and tree build times for a (large) directory, e.g.
    /// `DCMTAGGER_BENCH_DIR=/path/to/data cargo test --release load_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a directory in DCMTAGGER_BENCH_DIR"]
    fn directory_load_timing() {
        let Some(path) = std::env::var_os(BENCH_DIR_ENV).map(PathBuf::from).filter(|p| p.exists()) else {
            println!("{BENCH_DIR_ENV} not set or missing, skipping");
            return;
        };
        let start = Instant::now();
        let dicom_data = DicomData::load(&path, None).unwrap();
        println!(
            "load: {:?} for {} files ({} skipped), {} threads",
            start.elapsed(),
            dicom_data.num_files(),
            dicom_data.skipped_files.len(),
            thread::available_parallelism().map_or(1, |n| n.get())
        );
        let builds: [(&str, &dyn Fn() -> tree_widget::TreeWidget); 5] = [
            ("1 directory", &|| dicom_data.tree_sorted_by_filename()),
            ("2 tag", &|| dicom_data.tree_sorted_by_tag(0)),
            ("3 tag diffs", &|| dicom_data.tree_sorted_by_tag(1)),
            ("4 study compact", &|| dicom_data.tree_sorted_by_study(true)),
            ("4 study all levels", &|| dicom_data.tree_sorted_by_study(false)),
        ];
        for (name, build) in builds {
            let start = Instant::now();
            let tree = build();
            let elapsed = start.elapsed();
            println!("order {name}: {elapsed:?}, {}", tree_stats(&tree));
        }
    }
}
