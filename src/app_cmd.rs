use std::collections::BTreeSet;

use dicom_core::Tag;

use crate::app::App;
use crate::dicom::{TagElement, TagSource};

pub trait AppCmd: std::fmt::Debug {
    fn execute(&self, app: &mut App);
    fn undo(&self, app: &mut App);
}

/// One top-level element of one file before and after a change; `None` means the element is absent.
#[derive(Debug, Clone)]
pub struct ElementChange {
    pub filename: String,
    pub tag: Tag,
    pub old: Option<TagElement>,
    pub new: Option<TagElement>,
}

impl ElementChange {
    /// Inserting or removing an element changes the tree structure, not only node texts.
    pub fn is_structural(&self) -> bool {
        self.old.is_some() != self.new.is_some()
    }
}

/// Any number of element changes (replace, insert, remove) across files as one undo step with one tree refresh.
#[derive(Debug, Clone)]
pub struct BatchEditCmd {
    /// Describes the change in the status messages, e.g. `(0020,1041) in 12 files`.
    pub label: String,
    pub changes: Vec<ElementChange>,
}

impl BatchEditCmd {
    pub fn new(label: impl Into<String>, changes: Vec<ElementChange>) -> Self {
        Self {
            label: label.into(),
            changes,
        }
    }

    /// Replaces one existing element.
    pub fn single(filename: String, old_element: TagElement, new_element: TagElement) -> Self {
        let tag = new_element.header().tag;
        Self::new(
            tag.to_string(),
            vec![ElementChange {
                filename,
                tag,
                old: Some(old_element),
                new: Some(new_element),
            }],
        )
    }

    fn apply(&self, app: &mut App, undo: bool, helper_text: &str) {
        let mut sources = Vec::with_capacity(self.changes.len());
        let mut files = BTreeSet::new();
        let mut structural = false;
        let changes: Box<dyn Iterator<Item = &ElementChange>> = if undo {
            Box::new(self.changes.iter().rev())
        } else {
            Box::new(self.changes.iter())
        };
        for change in changes {
            let source = TagSource {
                tag: change.tag,
                filename: change.filename.as_str().into(),
            };
            let Some(dataset) = app.dicom_data.dicom_obj_for_source_mut(&source) else {
                continue;
            };
            match if undo { &change.old } else { &change.new } {
                Some(element) => {
                    dataset.put_element(element.clone());
                }
                None => {
                    dataset.remove_element(change.tag);
                }
            }
            structural |= change.is_structural();
            files.insert(change.filename.as_str());
            sources.push(source);
        }
        for file in &files {
            app.refresh_image_dataset(file);
            app.modified_files.insert(file.to_string());
        }
        app.refresh_after_batch(&sources, structural);
        app.info(format!("{helper_text} {}", self.label));
    }
}

impl AppCmd for BatchEditCmd {
    fn execute(&self, app: &mut App) {
        self.apply(app, false, "Update: applied");
    }

    fn undo(&self, app: &mut App) {
        self.apply(app, true, "Undo: reverted");
    }
}
