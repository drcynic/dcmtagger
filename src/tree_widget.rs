use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use crate::dicom::TagSource;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{StatefulWidget, Widget},
};
use slotmap::SlotMap;

pub type Id = slotmap::DefaultKey;

#[derive(Debug, Default)]
pub struct TreeNode {
    pub text: String,
    pub children: Vec<Id>,
    pub parent_id: Option<Id>,
    pub source: Option<TagSource>,
    /// Key of the file whose subtree starts at this node (the root for a single-file input).
    pub file: Option<Arc<str>>,
}

impl TreeNode {
    pub fn new(text: String, source: Option<TagSource>) -> Self {
        Self {
            text,
            children: Vec::new(),
            parent_id: None,
            source,
            file: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct TreeWidget {
    pub root_id: Id,
    pub visible_start_id: Id,
    pub selected_id: Id,
    pub open_nodes: HashSet<Id>,
    pub nodes: SlotMap<Id, TreeNode>,
}

impl TreeWidget {
    pub fn new(root_text: String) -> Self {
        let mut nodes = SlotMap::new();
        let root_id = nodes.insert(TreeNode::new(root_text, None));
        Self {
            root_id,
            visible_start_id: root_id,
            selected_id: root_id,
            open_nodes: HashSet::new(),
            nodes,
        }
    }

    pub fn add_child(&mut self, text: &str, parent_id: Id, source: Option<TagSource>) -> Id {
        let mut child = TreeNode::new(text.to_string(), source);
        child.parent_id = Some(parent_id);
        let child_id = self.nodes.insert(child);
        if let Some(parent) = self.nodes.get_mut(parent_id) {
            parent.children.push(child_id);
        }
        child_id
    }

    /// The first file node below the root in tree order, not descending into file subtrees.
    pub fn first_file_node(&self) -> Option<Id> {
        let mut stack: Vec<Id> = self.nodes.get(self.root_id)?.children.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            let node = self.nodes.get(id)?;
            if node.file.is_some() {
                return Some(id);
            }
            stack.extend(node.children.iter().rev());
        }
        None
    }

    /// The ancestor-or-self of `node_id` that is the node of a file.
    pub fn file_node_of(&self, node_id: Id) -> Option<Id> {
        self.ancestors_and_self(node_id)
            .into_iter()
            .find(|&id| self.nodes[id].file.is_some())
    }

    pub fn has_ancestor_with_source(&self, node_id: Id) -> bool {
        let mut parent_id = self.nodes.get(node_id).and_then(|node| node.parent_id);
        while let Some(id) = parent_id
            && let Some(parent) = self.nodes.get(id)
        {
            if parent.source.is_some() {
                return true;
            }
            parent_id = parent.parent_id;
        }
        false
    }

    /// Source of the node itself, else of its nearest ancestor, else of its first descendant in tree order.
    pub fn nearest_source(&self, node_id: Id) -> Option<&TagSource> {
        let mut id = Some(node_id);
        while let Some(current) = id
            && let Some(node) = self.nodes.get(current)
        {
            if node.source.is_some() {
                return node.source.as_ref();
            }
            id = node.parent_id;
        }
        let mut stack = vec![node_id];
        while let Some(current) = stack.pop() {
            let node = self.nodes.get(current)?;
            if node.source.is_some() {
                return node.source.as_ref();
            }
            stack.extend(node.children.iter().rev());
        }
        None
    }

    /// The node followed by its ancestors up to the root.
    pub fn ancestors_and_self(&self, node_id: Id) -> Vec<Id> {
        let mut ids = Vec::new();
        let mut id = Some(node_id);
        while let Some(current) = id
            && let Some(node) = self.nodes.get(current)
        {
            ids.push(current);
            id = node.parent_id;
        }
        ids
    }

    /// Child indices leading from `ancestor` down to `node_id`; `None` if `ancestor` is not an ancestor of (or equal to) it.
    pub fn index_path(&self, ancestor: Id, node_id: Id) -> Option<Vec<usize>> {
        let mut path = Vec::new();
        let mut id = node_id;
        while id != ancestor {
            let parent_id = self.nodes.get(id)?.parent_id?;
            path.push(self.nodes.get(parent_id)?.children.iter().position(|&child| child == id)?);
            id = parent_id;
        }
        path.reverse();
        Some(path)
    }

    pub fn node_at_path(&self, start: Id, path: &[usize]) -> Option<Id> {
        path.iter()
            .try_fold(start, |id, &index| self.nodes.get(id)?.children.get(index).copied())
            .filter(|&id| self.nodes.contains_key(id))
    }

    pub fn is_open(&self, node_id: &Id) -> bool {
        self.open_nodes.contains(node_id)
    }

    pub fn toggle_selected(&mut self) {
        self.toggle(self.selected_id);
    }

    pub fn toggle(&mut self, node_id: Id) {
        if self.open_nodes.contains(&node_id) {
            self.open_nodes.remove(&node_id);
        } else {
            self.open_nodes.insert(node_id);
        }
    }

    /// Opens the node and all its ancestors; returns the ids that were closed before.
    pub fn open(&mut self, node_id: Id) -> Vec<Id> {
        let mut newly_opened = Vec::new();
        let mut next_id = Some(node_id);
        while let Some(id) = next_id {
            if self.open_nodes.insert(id) {
                newly_opened.push(id);
            }
            next_id = self.nodes.get(id).and_then(|node| node.parent_id);
        }
        newly_opened
    }

    pub fn close(&mut self, node_id: Id) {
        self.open_nodes.remove(&node_id);
    }

    pub fn select_next(&mut self, offset: usize) {
        for _ in 0..offset {
            if let Some(next_id) = self.next_visible(self.selected_id) {
                self.selected_id = next_id;
            } else {
                break;
            }
        }
    }

    pub fn select_prev(&mut self, offset: usize) {
        for _ in 0..offset {
            if let Some(next_id) = self.prev_visible(self.selected_id) {
                self.selected_id = next_id;
            } else {
                break;
            }
        }
    }

    /// Returns the node itself if it is visible, otherwise its topmost collapsed ancestor; the root if the node or one of
    /// its ancestors no longer exists.
    pub fn nearest_visible(&self, node_id: Id) -> Id {
        let mut candidate = node_id;
        let mut id = node_id;
        loop {
            let Some(node) = self.nodes.get(id) else {
                return self.root_id;
            };
            match node.parent_id {
                Some(parent_id) => {
                    if !self.open_nodes.contains(&parent_id) {
                        candidate = parent_id;
                    }
                    id = parent_id;
                }
                None if id == self.root_id => return candidate,
                None => return self.root_id,
            }
        }
    }

    /// Moves selection and scroll start onto visible nodes and scrolls so that the selection is within `page_size` rows.
    /// `visible` must be the result of `visible_nodes()`; returns the index of the selection in it.
    pub fn scroll_to_selection(&mut self, visible: &[Id], page_size: usize) -> usize {
        self.selected_id = self.nearest_visible(self.selected_id);
        self.visible_start_id = self.nearest_visible(self.visible_start_id);
        let index_of = |node_id: Id| visible.iter().position(|&id| id == node_id).unwrap_or(0);
        let sel_idx = index_of(self.selected_id);
        let start_idx = index_of(self.visible_start_id);
        let page_size = page_size.max(1);
        if sel_idx < start_idx {
            self.visible_start_id = self.selected_id;
        } else if sel_idx - start_idx >= page_size
            && let Some(&start_id) = visible.get(sel_idx + 1 - page_size)
        {
            self.visible_start_id = start_id;
        }
        sel_idx
    }

    pub fn visible_nodes(&self) -> Vec<Id> {
        let mut v = Vec::new();
        self.gen_visible_nodes_recursive(&mut v, self.root_id);
        v
    }

    fn gen_visible_nodes_recursive(&self, v: &mut Vec<Id>, id: Id) {
        v.push(id);
        if let Some(node) = self.nodes.get(id)
            && self.open_nodes.contains(&id)
        {
            for child_id in &node.children {
                self.gen_visible_nodes_recursive(v, *child_id);
            }
        }
    }

    pub fn next(&self, cur_id: Id, only_opened: bool) -> Option<Id> {
        let cur = self.nodes.get(cur_id)?;
        if !cur.children.is_empty() && (self.open_nodes.contains(&cur_id) || !only_opened) {
            Some(cur.children[0])
        } else {
            let mut cur_id = cur_id;
            let mut parent_id_opt = cur.parent_id;
            loop {
                {
                    let parent_id = parent_id_opt?;
                    if let Some(sibling_id) = self.next_sibling(parent_id, cur_id) {
                        return Some(sibling_id);
                    }
                    cur_id = parent_id;
                    parent_id_opt = self.nodes.get(parent_id)?.parent_id;
                }
            }
        }
    }

    pub fn next_visible(&self, cur_id: Id) -> Option<Id> {
        self.next(cur_id, true)
    }

    pub fn prev(&self, cur_id: Id, only_opened: bool) -> Option<Id> {
        let cur = self.nodes.get(cur_id)?;

        let parent_id = cur.parent_id?;
        if let Some(sibling_id) = self.prev_sibling(parent_id, cur_id) {
            let mut cur_id = sibling_id;
            loop {
                let cur = self.nodes.get(cur_id)?;
                match cur.children.last() {
                    Some(&last_child) if self.open_nodes.contains(&cur_id) || !only_opened => cur_id = last_child,
                    _ => return Some(cur_id),
                }
            }
        } else {
            Some(parent_id)
        }
    }

    pub fn prev_visible(&self, cur_id: Id) -> Option<Id> {
        self.prev(cur_id, true)
    }

    pub fn select_next_sibling(&mut self) {
        if let Some(sel_node) = self.nodes.get(self.selected_id)
            && let Some(parent_id) = sel_node.parent_id
            && let Some(sibling) = self.next_sibling(parent_id, self.selected_id)
        {
            self.selected_id = sibling;
        }
    }

    pub fn select_prev_sibling(&mut self) {
        if let Some(sel_node) = self.nodes.get(self.selected_id)
            && let Some(parent_id) = sel_node.parent_id
            && let Some(sibling) = self.prev_sibling(parent_id, self.selected_id)
        {
            self.selected_id = sibling;
        }
    }

    fn next_sibling(&self, parent_id: Id, cur_id: Id) -> Option<Id> {
        let parent = self.nodes.get(parent_id)?;
        let index = parent.children.iter().position(|&id| id == cur_id)?;
        if index + 1 < parent.children.len() {
            Some(parent.children[index + 1])
        } else {
            None
        }
    }

    fn prev_sibling(&self, parent_id: Id, cur_id: Id) -> Option<Id> {
        let parent = self.nodes.get(parent_id)?;
        let index = parent.children.iter().position(|&id| id == cur_id)?;
        if index > 0 { Some(parent.children[index - 1]) } else { None }
    }

    pub fn level(&self, node_id: Id) -> VecDeque<bool> {
        let mut node_id = node_id;
        let mut level = VecDeque::new();
        while let Some(parent_id) = self.nodes.get(node_id).and_then(|node| node.parent_id) {
            level.push_front(self.is_last_siblings(node_id));
            node_id = parent_id;
        }
        level.push_front(true); // root is handled differently
        level
    }

    pub fn is_last_siblings(&self, node_id: Id) -> bool {
        if let Some(node) = self.nodes.get(node_id)
            && let Some(parent_id) = node.parent_id
            && let Some(parent) = self.nodes.get(parent_id)
        {
            parent.children.last() == Some(&node_id)
        } else {
            false
        }
    }

    pub fn expand_recursive(&mut self, id: Id) {
        if let Some(cur) = self.nodes.get(id)
            && !cur.children.is_empty()
        {
            self.open_nodes.insert(id);
            let children = cur.children.clone(); // otherwise borrowing conflict with &mut self
            for child_id in children {
                self.expand_recursive(child_id);
            }
        }
    }

    pub fn collapse_recursive(&mut self, id: Id) {
        if let Some(cur) = self.nodes.get(id)
            && !cur.children.is_empty()
        {
            self.open_nodes.remove(&id);
            let children = cur.children.clone(); // otherwise borrowing conflict with &mut self
            for child_id in children {
                self.collapse_recursive(child_id);
            }
        }
    }

    pub fn siblings(&self, key: Id) -> Vec<Id> {
        if let Some(parent_id) = self.nodes.get(key).and_then(|node| node.parent_id) {
            self.nodes.get(parent_id).map_or(vec![], |parent| parent.children.clone())
        } else {
            vec![]
        }
    }
}

pub type NodeHighlighter = fn(&str, usize) -> Vec<Span<'static>>;

pub struct TreeWidgetRenderer<'a> {
    block: ratatui::widgets::Block<'a>,
    highlight_style: Style,
    guide_style: Style,
    highlighter: NodeHighlighter,
}

impl<'a> TreeWidgetRenderer<'a> {
    pub fn new() -> Self {
        Self {
            block: ratatui::widgets::Block::default(),
            highlight_style: Style::default(),
            guide_style: Style::default(),
            highlighter: |text, _| vec![Span::raw(text.to_string())],
        }
    }

    pub fn block(mut self, block: ratatui::widgets::Block<'a>) -> Self {
        self.block = block;
        self
    }

    pub const fn selection_style(mut self, style: Style) -> Self {
        self.highlight_style = style;
        self
    }

    pub const fn guide_style(mut self, style: Style) -> Self {
        self.guide_style = style;
        self
    }

    pub const fn highlighter(mut self, highlighter: NodeHighlighter) -> Self {
        self.highlighter = highlighter;
        self
    }

    fn render_node(&self, area: Rect, buf: &mut Buffer, node_id: Id, state: &TreeWidget, lvl: &mut VecDeque<bool>) {
        let Some(node) = state.nodes.get(node_id) else {
            return;
        };
        let lvl = lvl.make_contiguous();
        let depth = lvl.len().saturating_sub(1);
        let tree = lvl[..depth]
            .iter()
            .skip(1)
            .map(|b| if *b { "   " } else { "│  " })
            .collect::<String>();
        let is_root = node.parent_id.is_none();
        let branch = if is_root {
            ""
        } else if lvl.last() == Some(&true) {
            "└─"
        } else {
            "├─"
        };
        let fold = if node.children.is_empty() {
            if is_root { "" } else { "─ " }
        } else if state.is_open(&node_id) {
            "▾ "
        } else {
            "▸ "
        };

        let is_selected = node_id == state.selected_id;
        if is_selected {
            buf.set_style(area, self.highlight_style);
        }
        let mut spans = vec![Span::styled(format!("{tree}{branch}{fold}"), self.guide_style)];
        spans.extend((self.highlighter)(&node.text, depth));
        let mut line = Line::from(spans);
        if is_selected {
            line = line.patch_style(Style::default().add_modifier(Modifier::BOLD));
        }
        line.render(area, buf);
    }
}

impl<'a> StatefulWidget for TreeWidgetRenderer<'a> {
    type State = TreeWidget;

    fn render(self, area: Rect, buf: &mut Buffer, state: &mut Self::State) {
        let tree_area = self.block.inner(area);
        self.block.clone().render(area, buf);

        let mut node_id = state.visible_start_id;
        for y in tree_area.y..tree_area.y + tree_area.height {
            let area = Rect::new(tree_area.x, y, tree_area.width, 1);
            self.render_node(area, buf, node_id, state, &mut state.level(node_id));

            if let Some(next_id) = state.next_visible(node_id) {
                node_id = next_id;
            } else {
                break; // nothing more to draw -> break
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_tree_widget() {
        let tree_widget = TreeWidget::new("root".to_string());
        let root_node = tree_widget.nodes.get(tree_widget.root_id).unwrap();
        assert_eq!(root_node.text, "root".to_string());
        assert!(root_node.parent_id.is_none());
        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
        assert!(tree_widget.open_nodes.is_empty());
    }

    #[test]
    fn test_add_child() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child_id = tree_widget.add_child("child", tree_widget.root_id, None);
        let root_node = tree_widget.nodes.get(tree_widget.root_id).unwrap();
        let child_node = tree_widget.nodes.get(child_id).unwrap();
        assert_eq!(root_node.children.len(), 1);
        assert_eq!(root_node.children[0], child_id);
        assert_eq!(child_node.text, "child");
        assert_eq!(child_node.parent_id, Some(tree_widget.root_id));
    }

    #[test]
    fn test_toggle_root() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        tree_widget.add_child("child", tree_widget.root_id, None);
        assert!(!tree_widget.is_open(&tree_widget.root_id));

        tree_widget.toggle(tree_widget.root_id);
        assert!(tree_widget.is_open(&tree_widget.root_id));
    }

    #[test]
    fn test_toggle_child() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        tree_widget.add_child("child2", child1_id, None);
        tree_widget.add_child("child3", child1_id, None);
        tree_widget.add_child("child4", tree_widget.root_id, None);
        tree_widget.add_child("child5", tree_widget.root_id, None);
        assert!(!tree_widget.is_open(&child1_id));

        tree_widget.toggle(tree_widget.root_id);
        tree_widget.toggle(child1_id);
        assert!(tree_widget.is_open(&child1_id));
    }

    #[test]
    fn test_next_on_closed_root() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        tree_widget.add_child("child1", tree_widget.root_id, None);

        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
    }

    #[test]
    fn test_next_on_open_root() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child_id = tree_widget.add_child("child", tree_widget.root_id, None);

        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
        tree_widget.open(tree_widget.root_id);
        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child_id);
    }

    #[test]
    fn test_next_for_closed_children() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.open(tree_widget.root_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child1_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child5_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child6_id);
    }

    #[test]
    fn test_next_for_opented_children() {
        // root
        // ├─child1
        // │ ├─child2
        // │ ├─child3
        // │   ├─child4
        // ├─child5
        // ├─child6
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        let child2_id = tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        let child4_id = tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.open(tree_widget.root_id);
        tree_widget.open(child1_id);
        tree_widget.open(child3_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child1_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child2_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child3_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child4_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child5_id);

        tree_widget.select_next(1);
        assert_eq!(tree_widget.selected_id, child6_id);
    }

    #[test]
    fn test_prev_for_closed_children() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.selected_id = child6_id;
        tree_widget.open(tree_widget.root_id);
        assert_eq!(tree_widget.selected_id, child6_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child5_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child1_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
    }

    #[test]
    fn test_prev_for_opented_children() {
        // root
        // ├─child1
        // │ ├─child2
        // │ ├─child3
        // │   ├─child4
        // ├─child5
        // ├─child6
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        let child2_id = tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        let child4_id = tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.open(tree_widget.root_id);
        tree_widget.open(child1_id);
        tree_widget.open(child3_id);
        tree_widget.selected_id = child6_id;

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child5_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child4_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child3_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child2_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, child1_id);

        tree_widget.select_prev(1);
        assert_eq!(tree_widget.selected_id, tree_widget.root_id);
    }

    #[test]
    fn test_level() {
        // root
        // ├─child1
        // │ ├─child2
        // │ └─child3
        // │   └─child4
        // ├─child5
        // └─child6
        //   └─child7
        //     └─child8
        //       └─child9
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        let child2_id = tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        let child4_id = tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        let child7_id = tree_widget.add_child("child7", child6_id, None);
        let child8_id = tree_widget.add_child("child8", child7_id, None);
        let child9_id = tree_widget.add_child("child9", child8_id, None);

        assert_eq!(tree_widget.level(tree_widget.root_id), [true]);
        assert_eq!(tree_widget.level(child1_id), [true, false]);
        assert_eq!(tree_widget.level(child2_id), [true, false, false]);
        assert_eq!(tree_widget.level(child3_id), [true, false, true]);
        assert_eq!(tree_widget.level(child4_id), [true, false, true, true]);
        assert_eq!(tree_widget.level(child5_id), [true, false]);
        assert_eq!(tree_widget.level(child6_id), [true, true]);
        assert_eq!(tree_widget.level(child7_id), [true, true, true]);
        assert_eq!(tree_widget.level(child8_id), [true, true, true, true]);
        assert_eq!(tree_widget.level(child9_id), [true, true, true, true, true]);
    }

    #[test]
    fn test_visible_nodes_with_idx_closed() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.open(tree_widget.root_id);

        let vni = tree_widget.visible_nodes();
        assert_eq!(vni.len(), 4);
        assert_eq!(vni.iter().position(|&id| id == tree_widget.root_id).unwrap(), 0);
        assert_eq!(vni.iter().position(|&id| id == child1_id).unwrap(), 1);
        assert_eq!(vni.iter().position(|&id| id == child5_id).unwrap(), 2);
        assert_eq!(vni.iter().position(|&id| id == child6_id).unwrap(), 3);
    }

    #[test]
    fn test_visible_nodes_with_idx_all_open() {
        let mut tree_widget = TreeWidget::new("root".to_string());
        let child1_id = tree_widget.add_child("child1", tree_widget.root_id, None);
        let child2_id = tree_widget.add_child("child2", child1_id, None);
        let child3_id = tree_widget.add_child("child3", child1_id, None);
        let child4_id = tree_widget.add_child("child4", child3_id, None);
        let child5_id = tree_widget.add_child("child5", tree_widget.root_id, None);
        let child6_id = tree_widget.add_child("child6", tree_widget.root_id, None);
        tree_widget.open(tree_widget.root_id);
        tree_widget.open(child1_id);
        tree_widget.open(child3_id);

        let vni = tree_widget.visible_nodes();
        assert_eq!(vni.len(), 7);
        assert_eq!(vni.iter().position(|&id| id == tree_widget.root_id).unwrap(), 0);
        assert_eq!(vni.iter().position(|&id| id == child1_id).unwrap(), 1);
        assert_eq!(vni.iter().position(|&id| id == child2_id).unwrap(), 2);
        assert_eq!(vni.iter().position(|&id| id == child3_id).unwrap(), 3);
        assert_eq!(vni.iter().position(|&id| id == child4_id).unwrap(), 4);
        assert_eq!(vni.iter().position(|&id| id == child5_id).unwrap(), 5);
        assert_eq!(vni.iter().position(|&id| id == child6_id).unwrap(), 6);
    }

    #[test]
    fn test_has_ancestor_with_source_only_for_nodes_nested_in_sequences() {
        let source = |tag| {
            Some(TagSource {
                tag,
                filename: "a.dcm".into(),
            })
        };
        let mut tree = TreeWidget::new("root".to_string());
        let group_id = tree.add_child("0008", tree.root_id, None);
        let seq_id = tree.add_child("sequence", group_id, source(dicom_core::Tag(0x0008, 0x1115)));
        let item_id = tree.add_child("Item 1", seq_id, None);
        let nested_id = tree.add_child("nested", item_id, source(dicom_core::Tag(0x0008, 0x1150)));

        assert!(!tree.has_ancestor_with_source(seq_id));
        assert!(tree.has_ancestor_with_source(item_id));
        assert!(tree.has_ancestor_with_source(nested_id));
        assert!(!tree.has_ancestor_with_source(tree.root_id));
    }

    #[test]
    fn nearest_source_prefers_own_then_ancestor_then_first_descendant() {
        let source = |tag, filename: &str| {
            Some(TagSource {
                tag,
                filename: filename.into(),
            })
        };
        let mut tree = TreeWidget::new("root".to_string());
        let file_id = tree.add_child("a.dcm", tree.root_id, None);
        let empty_group_id = tree.add_child("0002", file_id, None);
        let group_id = tree.add_child("0008", file_id, None);
        let seq_id = tree.add_child("sequence", group_id, source(dicom_core::Tag(0x0008, 0x1115), "a.dcm"));
        let item_id = tree.add_child("Item 1", seq_id, None);
        tree.add_child("nested", item_id, source(dicom_core::Tag(0x0008, 0x1150), "nested.dcm"));
        tree.add_child("b.dcm", tree.root_id, None);

        let filename = |id| tree.nearest_source(id).map(|s| &*s.filename);
        assert_eq!(filename(seq_id), Some("a.dcm"));
        assert_eq!(filename(item_id), Some("a.dcm"));
        assert_eq!(filename(group_id), Some("a.dcm"));
        assert_eq!(filename(file_id), Some("a.dcm"));
        assert_eq!(filename(empty_group_id), None);
        assert_eq!(filename(tree.root_id), Some("a.dcm"));
    }

    #[test]
    fn index_path_and_node_at_path_round_trip() {
        let (mut tree, child_id, grandchild_id, leaf_id) = sample_tree();
        let sibling_id = tree.add_child("sibling", child_id, None);

        assert_eq!(tree.index_path(tree.root_id, leaf_id), Some(vec![0, 0, 0]));
        assert_eq!(tree.index_path(child_id, sibling_id), Some(vec![1]));
        assert_eq!(tree.index_path(child_id, child_id), Some(vec![]));
        assert_eq!(tree.index_path(grandchild_id, sibling_id), None);
        assert_eq!(tree.node_at_path(tree.root_id, &[0, 0, 0]), Some(leaf_id));
        assert_eq!(tree.node_at_path(child_id, &[1]), Some(sibling_id));
        assert_eq!(tree.node_at_path(child_id, &[]), Some(child_id));
        assert_eq!(tree.node_at_path(child_id, &[2]), None);
        assert_eq!(tree.ancestors_and_self(leaf_id), [leaf_id, grandchild_id, child_id, tree.root_id]);
    }

    fn sample_tree() -> (TreeWidget, Id, Id, Id) {
        let mut tree = TreeWidget::new("root".to_string());
        let child_id = tree.add_child("child", tree.root_id, None);
        let grandchild_id = tree.add_child("grandchild", child_id, None);
        let leaf_id = tree.add_child("leaf", grandchild_id, None);
        (tree, child_id, grandchild_id, leaf_id)
    }

    #[test]
    fn open_also_opens_the_root() {
        let (mut tree, child_id, grandchild_id, _) = sample_tree();
        let newly_opened = tree.open(grandchild_id);
        assert_eq!(newly_opened, [grandchild_id, child_id, tree.root_id]);
        assert!(tree.open(grandchild_id).is_empty());
    }

    #[test]
    fn nearest_visible_is_topmost_collapsed_ancestor() {
        let (mut tree, child_id, grandchild_id, leaf_id) = sample_tree();
        assert_eq!(tree.nearest_visible(leaf_id), tree.root_id);
        tree.open(tree.root_id);
        assert_eq!(tree.nearest_visible(leaf_id), child_id);
        tree.open(grandchild_id);
        tree.close(child_id);
        assert_eq!(tree.nearest_visible(leaf_id), child_id);
        tree.open(child_id);
        assert_eq!(tree.nearest_visible(leaf_id), leaf_id);
    }

    #[test]
    fn nearest_visible_of_removed_or_orphaned_node_is_root() {
        let (mut tree, child_id, grandchild_id, leaf_id) = sample_tree();
        tree.open(leaf_id);
        tree.nodes.remove(child_id);
        assert_eq!(tree.nearest_visible(child_id), tree.root_id);
        assert_eq!(tree.nearest_visible(grandchild_id), tree.root_id);
        let orphan_id = tree.add_child("orphan", child_id, None);
        assert_eq!(tree.nearest_visible(orphan_id), tree.root_id);
    }

    #[test]
    fn scroll_to_selection_keeps_selection_within_page() {
        let mut tree = TreeWidget::new("root".to_string());
        let ids: Vec<_> = (0..10).map(|i| tree.add_child(&format!("child{i}"), tree.root_id, None)).collect();
        tree.open(tree.root_id);
        let visible = tree.visible_nodes();

        tree.selected_id = ids[9];
        assert_eq!(tree.scroll_to_selection(&visible, 3), 10);
        assert_eq!(tree.visible_start_id, ids[7]);

        tree.selected_id = ids[2];
        assert_eq!(tree.scroll_to_selection(&visible, 3), 3);
        assert_eq!(tree.visible_start_id, ids[2]);

        tree.selected_id = ids[4];
        assert_eq!(tree.scroll_to_selection(&visible, 0), 5);
        assert_eq!(tree.visible_start_id, ids[4]);
    }

    #[test]
    fn missing_ids_do_not_panic() {
        let (mut tree, child_id, _, leaf_id) = sample_tree();
        tree.nodes.remove(child_id);
        assert_eq!(tree.level(child_id), [true]);
        assert!(!tree.is_last_siblings(child_id));
        assert!(!tree.has_ancestor_with_source(leaf_id));
        let orphan_id = tree.add_child("orphan", child_id, None);
        assert_eq!(tree.nodes[orphan_id].parent_id, Some(child_id));
    }

    #[test]
    fn renderer_skips_missing_nodes() {
        let (mut tree, child_id, _, _) = sample_tree();
        tree.open(child_id);
        tree.visible_start_id = child_id;
        tree.nodes.remove(child_id);
        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        TreeWidgetRenderer::new().render(area, &mut buf, &mut tree);
        assert_eq!(buf, Buffer::empty(area));
    }
}
