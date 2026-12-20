use std::collections::{BTreeSet, HashMap, HashSet};

use dicom_core::Tag;
use dicom_object::InMemDicomObject;

use crate::dicom::{self, DicomData, ElementPath, SeqStep};
use crate::tree_widget::{Id, TreeWidget};

/// Files changed since load or last save, with the top-level tags that differ from their saved state.
pub struct Modifications<'a> {
    pub files: &'a BTreeSet<String>,
    pub tags: &'a HashMap<String, HashSet<Tag>>,
    pub saved: &'a dyn Fn(&str) -> Option<&'a InMemDicomObject>,
    pub current: &'a DicomData,
}

/// Nodes showing a modification: file nodes of modified files, element nodes whose element differs from the saved state,
/// "Item n" nodes added since, and all their ancestors.
///
/// With file nodes (filename and study order) only the subtrees of the modified files are walked. The tag-sorted trees
/// have none, so the walk starts at the root but skips the element nodes of tag headers whose tag is not modified in any
/// file, i.e. it visits the hierarchy, group and tag header nodes plus the element nodes of modified tags.
pub fn modified_nodes(tree: &TreeWidget, modifications: &Modifications) -> HashSet<Id> {
    let mut marks = HashSet::new();
    if modifications.files.is_empty() {
        return marks;
    }
    if tree.has_file_nodes() {
        for file in modifications.files {
            if let Some(file_id) = tree.file_node(file) {
                mark_with_ancestors(tree, &mut marks, file_id);
                mark_top_level_elements(tree, &mut marks, file_id, modifications);
            }
        }
    } else {
        let all_tags: HashSet<Tag> = modifications.tags.values().flatten().copied().collect();
        let mut stack = vec![tree.root_id];
        while let Some(id) = stack.pop() {
            let node = &tree.nodes[id];
            if node.source.is_some() {
                mark_element(tree, &mut marks, id, modifications);
                continue;
            }
            let is_header_of_unmodified_tag = node
                .children
                .first()
                .and_then(|&child| tree.nodes[child].source.as_ref())
                .is_some_and(|source| !all_tags.contains(&source.tag));
            if !is_header_of_unmodified_tag {
                stack.extend(&node.children);
            }
        }
    }
    marks
}

/// Marks the top-level element nodes below the file node `file_id` (through group nodes) that are modified.
fn mark_top_level_elements(tree: &TreeWidget, marks: &mut HashSet<Id>, file_id: Id, modifications: &Modifications) {
    let mut stack = vec![file_id];
    while let Some(id) = stack.pop() {
        let node = &tree.nodes[id];
        if node.source.is_some() {
            mark_element(tree, marks, id, modifications);
        } else {
            stack.extend(&node.children);
        }
    }
}

/// Marks the top-level element node `id` if its tag is modified in its file, then the modified nodes inside it.
fn mark_element(tree: &TreeWidget, marks: &mut HashSet<Id>, id: Id, modifications: &Modifications) {
    let Some(source) = &tree.nodes[id].source else { return };
    if !modifications
        .tags
        .get(&*source.filename)
        .is_some_and(|tags| tags.contains(&source.tag))
    {
        return;
    }
    mark_with_ancestors(tree, marks, id);
    let Some(saved) = (modifications.saved)(&source.filename) else {
        return;
    };
    let mut stack = tree.nodes[id].children.clone();
    while let Some(child) = stack.pop() {
        if nested_node_differs(tree, child, saved, modifications.current) {
            mark_with_ancestors(tree, marks, child);
        }
        stack.extend(&tree.nodes[child].children);
    }
}

fn nested_node_differs(tree: &TreeWidget, id: Id, saved: &InMemDicomObject, current: &DicomData) -> bool {
    let node = &tree.nodes[id];
    if node.source.is_some() {
        let Some(path) = element_path(tree, id) else { return false };
        return match (dicom::element_in(saved, &path), current.element_at(&path)) {
            (Some(old), Some(new)) => !dicom::same_element(old, new),
            (None, None) => false,
            _ => true,
        };
    }
    let Some(sequence_id) = node.parent_id.filter(|&parent| tree.nodes[parent].source.is_some()) else {
        return false;
    };
    element_path(tree, sequence_id)
        .and_then(|path| dicom::element_in(saved, &path))
        .and_then(|sequence| sequence.items())
        .is_none_or(|items| node.sibling_index >= items.len())
}

/// Path of the element of node `id`: ancestors with a source are sequences, an "Item n" node gives the item index.
pub fn element_path(tree: &TreeWidget, id: Id) -> Option<ElementPath> {
    let source = tree.nodes.get(id)?.source.as_ref()?;
    let mut parents = Vec::new();
    let mut item = 0;
    let mut current = tree.nodes[id].parent_id;
    while let Some(ancestor_id) = current {
        let ancestor = &tree.nodes[ancestor_id];
        match &ancestor.source {
            Some(sequence) => {
                parents.push(SeqStep { tag: sequence.tag, item });
                item = 0;
            }
            None if ancestor.parent_id.is_some_and(|parent| tree.nodes[parent].source.is_some()) => item = ancestor.sibling_index,
            None => break,
        }
        current = ancestor.parent_id;
    }
    parents.reverse();
    Some(ElementPath {
        filename: source.filename.clone(),
        parents,
        tag: source.tag,
    })
}

fn mark_with_ancestors(tree: &TreeWidget, marks: &mut HashSet<Id>, id: Id) {
    let mut current = Some(id);
    while let Some(id) = current
        && marks.insert(id)
    {
        current = tree.nodes[id].parent_id;
    }
}
