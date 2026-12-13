//! Delimiter-grouped folder tree for key-value results (e.g. Redis keys).
//!
//! Builds an arena-backed prefix tree referencing row indices in `ResultGrid`
//! without duplicating cell values, and flattens visible rows for virtualized
//! `uniform_list` rendering.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::UniformListScrollHandle;

pub(crate) const DEFAULT_DELIMITER: &str = ":";

/// What an empty segment shows, since it has no text of its own.
pub(crate) const EMPTY_SEGMENT_LABEL: &str = "(empty)";

/// The text a segment shows. A segment spelled exactly like the empty
/// indicator is quoted, so a real `(empty)` folder is not read as the
/// placeholder; a label that already starts with a quote is quoted again, so
/// that escaping never maps two distinct segments to one label. The
/// underlying key and its navigation are untouched.
pub(crate) fn segment_label(segment: &str) -> String {
    match segment {
        "" => EMPTY_SEGMENT_LABEL.to_string(),
        _ if segment == EMPTY_SEGMENT_LABEL || segment.starts_with('"') => {
            format!("\"{segment}\"")
        }
        _ => segment.to_string(),
    }
}

/// How many folder levels a key is grouped into. A deeper key keeps its
/// remaining segments as one leaf, so it stays reachable and the recursive
/// finalize/flatten never walk an arbitrarily deep path.
const MAX_FOLDER_DEPTH: usize = 32;

/// How many bytes of a key are grouped into folders. Past it the remaining
/// segments stay one leaf, so a long key never holds a copy of itself at every
/// folder level.
const MAX_GROUPED_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyNode {
    Folder {
        /// Full prefix up to this folder, used as the stable identity in `expanded`.
        prefix: String,
        /// Display segment for this folder level.
        segment: String,
        /// Total descendant keys (leaves) under this folder.
        key_count: usize,
        /// Direct child node indices, sorted (folders first, then keys).
        children: Vec<usize>,
    },
    Key {
        /// Display segment for this leaf key.
        segment: String,
        /// Index into `QueryResult::rows` to read key, type, ttl, value in O(1).
        row_index: usize,
        /// The key's type, when the result named one: a chain of folders is
        /// only merged when every leaf under it shares this. `None` means the
        /// result named no type, and those leaves count as one kind.
        type_name: Option<Arc<str>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VisibleRow {
    pub(crate) node_index: usize,
    pub(crate) depth: usize,
    pub(crate) is_expanded: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct KeyTree {
    nodes: Vec<KeyNode>,
}

impl KeyTree {
    /// Build a prefix tree from `(row_index, key, type)` triples using
    /// `delimiter`, then fold every unbranched chain of folders whose leaves
    /// share a type into a single folder (see [`Self::compressed`]).
    ///
    /// An empty `delimiter` produces a flat root-level list of keys.
    pub(crate) fn build<'a>(
        keys: impl Iterator<Item = (usize, &'a str, Option<&'a str>)>,
        delimiter: &str,
    ) -> Self {
        let mut nodes = vec![KeyNode::Folder {
            prefix: String::new(),
            segment: String::new(),
            key_count: 0,
            children: Vec::new(),
        }];
        // One `Arc` per distinct type, so the string is held once rather than
        // once per row.
        let mut types: HashMap<&'a str, Arc<str>> = HashMap::new();
        let mut intern = |name: Option<&'a str>| {
            name.map(|name| types.entry(name).or_insert_with(|| Arc::from(name)).clone())
        };

        if delimiter.is_empty() {
            let mut root_children = Vec::new();
            for (row_index, key, type_name) in keys {
                let idx = nodes.len();
                nodes.push(KeyNode::Key {
                    segment: key.to_string(),
                    row_index,
                    type_name: intern(type_name),
                });
                root_children.push(idx);
            }
            if let KeyNode::Folder {
                children,
                key_count,
                ..
            } = &mut nodes[0]
            {
                *key_count = root_children.len();
                *children = root_children;
            }
            let mut tree = Self { nodes };
            tree.finalize(0);
            return tree;
        }

        // Maps (parent_node_index, segment) -> folder_node_index for O(1) lookup.
        let mut folders: HashMap<(usize, &str), usize> = HashMap::new();

        for (row_index, key, type_name) in keys {
            // One more than the cap, so a key with a great many delimiters
            // never allocates a segment per delimiter: the last item is the
            // untouched remainder, kept whole as the leaf.
            let segments: Vec<&str> = key.splitn(MAX_FOLDER_DEPTH + 1, delimiter).collect();
            let mut parent = 0usize;
            // Where the leaf starts, as a segment index: the last chunk unless
            // the grouped prefix grows past its byte cap first.
            let mut leaf_at = segments.len() - 1;
            for (at, &seg) in segments[..segments.len() - 1].iter().enumerate() {
                // Offsets into `key` rather than a running byte count: a
                // leading or repeated delimiter must not put the prefix cut
                // inside a multibyte character.
                let end = seg.as_ptr() as usize - key.as_ptr() as usize + seg.len();
                if end > MAX_GROUPED_BYTES {
                    // Deeper grouping would hold an ever longer copy of the key
                    // per folder: the rest stays one leaf under what was
                    // grouped so far.
                    leaf_at = at;
                    break;
                }
                let folder_idx = if let Some(&existing) = folders.get(&(parent, seg)) {
                    existing
                } else {
                    let idx = nodes.len();
                    let prefix = key[..end].to_string();
                    nodes.push(KeyNode::Folder {
                        prefix,
                        segment: seg.to_string(),
                        key_count: 0,
                        children: Vec::new(),
                    });
                    if let KeyNode::Folder { children, .. } = &mut nodes[parent] {
                        children.push(idx);
                    }
                    folders.insert((parent, seg), idx);
                    idx
                };
                parent = folder_idx;
            }
            let leaf = match segments.get(leaf_at) {
                Some(seg) => {
                    let start = seg.as_ptr() as usize - key.as_ptr() as usize;
                    &key[start..]
                }
                None => "",
            };
            let idx = nodes.len();
            nodes.push(KeyNode::Key {
                segment: leaf.to_string(),
                row_index,
                type_name: intern(type_name),
            });
            if let KeyNode::Folder { children, .. } = &mut nodes[parent] {
                children.push(idx);
            }
        }

        let mut tree = Self { nodes };
        tree.finalize(0);
        tree.compressed(delimiter)
    }

    fn finalize(&mut self, node_idx: usize) -> usize {
        let children = match &self.nodes[node_idx] {
            KeyNode::Key { .. } => return 1,
            KeyNode::Folder { children, .. } => children.clone(),
        };

        let mut total = 0usize;
        for &child in &children {
            total += self.finalize(child);
        }

        let mut sorted = children;
        sorted.sort_by(|&a, &b| {
            let order_a = match &self.nodes[a] {
                KeyNode::Folder { segment, .. } => (0u8, segment.as_str()),
                KeyNode::Key { segment, .. } => (1u8, segment.as_str()),
            };
            let order_b = match &self.nodes[b] {
                KeyNode::Folder { segment, .. } => (0u8, segment.as_str()),
                KeyNode::Key { segment, .. } => (1u8, segment.as_str()),
            };
            order_a.cmp(&order_b)
        });

        if let KeyNode::Folder {
            key_count,
            children,
            ..
        } = &mut self.nodes[node_idx]
        {
            *key_count = total;
            *children = sorted;
        }
        total
    }

    pub(crate) fn node(&self, index: usize) -> Option<&KeyNode> {
        self.nodes.get(index)
    }

    /// A copy with each unbranched chain of folders folded into one node: root,
    /// `a`, `b`, `c` with only leaves under `c` becomes root and one `a:b:c`
    /// folder to open instead of three. The fold stops at a branch (a folder
    /// with several children, a key among them) or where the leaves under the
    /// chain do not all share a type, which are then left as built. Prefixes,
    /// which identify a folder in `expanded`, are the deepest one's, so a fold
    /// never changes what a toggle means for the leaves.
    fn compressed(&self, delimiter: &str) -> Self {
        let mut nodes = vec![KeyNode::Folder {
            prefix: String::new(),
            segment: String::new(),
            key_count: 0,
            children: Vec::new(),
        }];
        let root_children = self.copy_compressed(0, &mut nodes, delimiter);
        if let KeyNode::Folder { children, .. } = &mut nodes[0] {
            *children = root_children;
        }
        let mut tree = Self { nodes };
        tree.finalize(0);
        tree
    }

    /// Copy `folder`'s children into `out`, folding each folder child's
    /// unbranched chain, and return their indices in `out`.
    fn copy_compressed(
        &self,
        folder: usize,
        out: &mut Vec<KeyNode>,
        delimiter: &str,
    ) -> Vec<usize> {
        let Some(KeyNode::Folder { children, .. }) = self.nodes.get(folder) else {
            return Vec::new();
        };
        let children = children.clone();
        let mut copied = Vec::with_capacity(children.len());
        for child in children {
            match &self.nodes[child] {
                KeyNode::Key {
                    segment,
                    row_index,
                    type_name,
                } => {
                    copied.push(out.len());
                    out.push(KeyNode::Key {
                        segment: segment.clone(),
                        row_index: *row_index,
                        type_name: type_name.clone(),
                    });
                }
                KeyNode::Folder {
                    prefix, segment, ..
                } => {
                    let mut deepest = child;
                    let mut label = segment.clone();
                    let mut prefix = prefix.clone();
                    // Fold while the chain stays one folder deep and every
                    // leaf below it is the same kind.
                    if self.homogeneous(child) {
                        while let Some(next) = self.only_folder_child(deepest) {
                            let KeyNode::Folder {
                                prefix: next_prefix,
                                segment: next_segment,
                                ..
                            } = &self.nodes[next]
                            else {
                                break;
                            };
                            label.push_str(delimiter);
                            label.push_str(next_segment);
                            prefix = next_prefix.clone();
                            deepest = next;
                        }
                    }
                    let nested = self.copy_compressed(deepest, out, delimiter);
                    let idx = out.len();
                    out.push(KeyNode::Folder {
                        prefix,
                        segment: label,
                        key_count: 0,
                        children: nested,
                    });
                    copied.push(idx);
                }
            }
        }
        copied
    }

    /// The only child of `folder`, when it is a folder: a chain to fold.
    fn only_folder_child(&self, folder: usize) -> Option<usize> {
        let KeyNode::Folder { children, .. } = self.nodes.get(folder)? else {
            return None;
        };
        match children.as_slice() {
            [only] if matches!(self.nodes.get(*only), Some(KeyNode::Folder { .. })) => Some(*only),
            _ => None,
        }
    }

    /// Whether every leaf under `node` names the same type, or none does.
    fn homogeneous(&self, node: usize) -> bool {
        fn walk(nodes: &[KeyNode], node: usize) -> Option<Option<Arc<str>>> {
            match &nodes[node] {
                KeyNode::Key { type_name, .. } => Some(type_name.clone()),
                KeyNode::Folder { children, .. } => {
                    let mut common: Option<Option<Arc<str>>> = None;
                    for &child in children {
                        let found = walk(nodes, child)?;
                        if let Some(existing) = &common
                            && *existing != found
                        {
                            return None;
                        }
                        common = Some(found);
                    }
                    Some(common.unwrap_or(None))
                }
            }
        }
        walk(&self.nodes, node).is_some()
    }

    /// Flatten visible rows according to `expanded` folder prefixes.
    pub(crate) fn flatten(&self, expanded: &HashSet<String>) -> Vec<VisibleRow> {
        let mut out = Vec::new();
        self.flatten_children(0, 0, expanded, &mut out);
        out
    }

    fn flatten_children(
        &self,
        parent: usize,
        depth: usize,
        expanded: &HashSet<String>,
        out: &mut Vec<VisibleRow>,
    ) {
        let Some(KeyNode::Folder { children, .. }) = self.nodes.get(parent) else {
            return;
        };
        for &child in children {
            match self.nodes.get(child) {
                Some(KeyNode::Folder { prefix, .. }) => {
                    let is_expanded = expanded.contains(prefix);
                    out.push(VisibleRow {
                        node_index: child,
                        depth,
                        is_expanded,
                    });
                    if is_expanded {
                        self.flatten_children(child, depth + 1, expanded, out);
                    }
                }
                Some(KeyNode::Key { .. }) => {
                    out.push(VisibleRow {
                        node_index: child,
                        depth,
                        is_expanded: false,
                    });
                }
                None => {}
            }
        }
    }
}

/// Per-tab UI state for the key folder tree view.
#[derive(Clone, Debug)]
pub(crate) struct KeyTreeState {
    pub(crate) enabled: bool,
    pub(crate) delimiter: String,
    pub(crate) expanded: HashSet<String>,
    pub(crate) tree: Option<Arc<KeyTree>>,
    pub(crate) visible: Arc<Vec<VisibleRow>>,
    pub(crate) rows_id: u64,
    pub(crate) built_delimiter: String,
    /// The row the keyboard or a click put the ring on, as a position in
    /// `visible`: a folder has none of its own, so the grid's selection alone
    /// cannot draw it. `None` until the tree is reached, when the grid's
    /// selected row says where the ring is.
    pub(crate) cursor: Option<usize>,
    /// Where the list was scrolled to, kept per tab so switching away and back
    /// finds the same offset.
    pub(crate) scroll: UniformListScrollHandle,
}

impl KeyTreeState {
    /// Where the ring is: the tree's own once it has been reached, else the
    /// key on `grid_row`, the row the grid shows. One answer for drawing it
    /// and for every key that moves or acts on it, so they cannot disagree.
    pub(crate) fn ring(&self, grid_row: Option<usize>) -> Option<usize> {
        self.cursor.or_else(|| {
            let row = grid_row?;
            let tree = self.tree.as_ref()?;
            self.visible.iter().position(|visible| {
                matches!(
                    tree.node(visible.node_index),
                    Some(KeyNode::Key { row_index, .. }) if *row_index == row
                )
            })
        })
    }

    pub(crate) fn new(delimiter: String) -> Self {
        Self {
            enabled: false,
            delimiter,
            expanded: HashSet::new(),
            tree: None,
            visible: Arc::new(Vec::new()),
            rows_id: u64::MAX,
            built_delimiter: String::new(),
            cursor: None,
            scroll: UniformListScrollHandle::new(),
        }
    }

    /// Ensure `tree` and `visible` are up to date for `(rows_id, delimiter)`.
    /// Rebuilds only when `rows_id` or `delimiter` changed.
    ///
    /// `keys` yields `(row, key, type)`: the type is what lets an unbranched
    /// chain of folders fold into one, and is `None` where the result names
    /// none.
    pub(crate) fn sync<'a>(
        &mut self,
        rows_id: u64,
        keys: impl FnOnce() -> Vec<(usize, &'a str, Option<&'a str>)>,
    ) {
        if self.tree.is_some() && self.rows_id == rows_id && self.built_delimiter == self.delimiter
        {
            return;
        }
        let pairs = keys();
        let tree = KeyTree::build(pairs.into_iter(), &self.delimiter);
        self.visible = Arc::new(tree.flatten(&self.expanded));
        self.tree = Some(Arc::new(tree));
        self.rows_id = rows_id;
        self.built_delimiter = self.delimiter.clone();
        // The positions name rows of a result that is gone.
        self.cursor = None;
    }

    pub(crate) fn toggle_folder(&mut self, prefix: &str) {
        if !self.expanded.remove(prefix) {
            self.expanded.insert(prefix.to_string());
        }
        if let Some(tree) = &self.tree {
            self.visible = Arc::new(tree.flatten(&self.expanded));
        }
    }

    pub(crate) fn set_delimiter(&mut self, delimiter: String) {
        if self.delimiter != delimiter {
            self.delimiter = delimiter;
            // Force rebuild on next sync without touching Redis.
            self.tree = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_from(keys: &[&str], delimiter: &str) -> KeyTree {
        KeyTree::build(
            keys.iter()
                .copied()
                .enumerate()
                .map(|(row, key)| (row, key, None)),
            delimiter,
        )
    }

    fn build_typed(keys: &[(&str, &str)], delimiter: &str) -> KeyTree {
        KeyTree::build(
            keys.iter()
                .enumerate()
                .map(|(row, (key, kind))| (row, *key, Some(*kind))),
            delimiter,
        )
    }

    #[test]
    fn empty_input_and_empty_delimiter() {
        let empty = build_from(&[], ":");
        assert!(empty.flatten(&HashSet::new()).is_empty());

        let flat = build_from(&["user:1", "user:2", "alpha"], "");
        let rows = flat.flatten(&HashSet::new());
        assert_eq!(rows.len(), 3);
        let names: Vec<&str> = rows
            .iter()
            .map(|r| match flat.node(r.node_index).unwrap() {
                KeyNode::Key { segment, .. } => segment.as_str(),
                KeyNode::Folder { .. } => panic!("expected key"),
            })
            .collect();
        assert_eq!(names, vec!["alpha", "user:1", "user:2"]);
    }

    #[test]
    fn nested_hierarchy_counts_and_flatten() {
        let tree = build_from(
            &[
                "user:1",
                "user:2",
                "user:profile:1",
                "session:abc",
                "leaderboard",
            ],
            ":",
        );
        let mut expanded = HashSet::new();
        let collapsed = tree.flatten(&expanded);
        assert_eq!(collapsed.len(), 3); // session, user, leaderboard

        let labels: Vec<(&str, usize)> = collapsed
            .iter()
            .map(|r| match tree.node(r.node_index).unwrap() {
                KeyNode::Folder {
                    segment, key_count, ..
                } => (segment.as_str(), *key_count),
                KeyNode::Key { segment, .. } => (segment.as_str(), 1),
            })
            .collect();
        assert_eq!(
            labels,
            vec![("session", 1), ("user", 3), ("leaderboard", 1)]
        );

        expanded.insert("user".to_string());
        let open_user = tree.flatten(&expanded);
        assert_eq!(open_user.len(), 6); // session, user, profile, 1, 2, leaderboard
    }

    #[test]
    fn repeated_and_edge_delimiters_do_not_collide() {
        let tree = build_from(&["a:b", "a::b", ":a", "a:"], ":");
        let mut expanded = HashSet::new();
        expanded.insert("".to_string());
        expanded.insert("a".to_string());
        expanded.insert("a:".to_string());
        let rows = tree.flatten(&expanded);
        let leaf_rows: Vec<usize> = rows
            .iter()
            .filter_map(|r| match tree.node(r.node_index)? {
                KeyNode::Key { row_index, .. } => Some(*row_index),
                KeyNode::Folder { .. } => None,
            })
            .collect();
        assert_eq!(leaf_rows.len(), 4);
    }

    #[test]
    fn an_empty_segment_is_not_read_as_a_literal_empty_label() {
        assert_eq!(segment_label(""), EMPTY_SEGMENT_LABEL);
        assert_eq!(segment_label(EMPTY_SEGMENT_LABEL), "\"(empty)\"");
        assert_eq!(segment_label("user"), "user");
        // Only the exact indicator is quoted: anything else keeps its text.
        assert_eq!(segment_label(" (empty)"), " (empty)");
    }

    #[test]
    fn escaping_the_empty_marker_never_collides_with_a_real_label() {
        // A label that already spells the quoted form quotes again, so the
        // marker, the literal and the escaped literal stay three labels.
        assert_eq!(segment_label("\"(empty)\""), "\"\"(empty)\"\"");
        let labels: Vec<String> = ["", "(empty)", "\"(empty)\"", "\"\"", "\"", "é"]
            .iter()
            .map(|segment| segment_label(segment))
            .collect();
        let mut distinct = labels.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), labels.len());
        // ...and the real key is what the folder toggles, never the label.
        assert_eq!(labels[5], "é");
    }

    #[test]
    fn a_long_key_groups_only_within_the_byte_cap() {
        // Eight 64-byte segments pass the cap; the ninth and the rest stay one
        // leaf, which keeps naming its row.
        let key: String = (0..20)
            .map(|i| format!("{i:064}"))
            .collect::<Vec<_>>()
            .join(":");
        let tree = build_from(&[key.as_str()], ":");

        let mut expanded = HashSet::new();
        for node in &tree.nodes {
            if let KeyNode::Folder { prefix, .. } = node {
                assert!(prefix.len() <= MAX_GROUPED_BYTES, "{prefix:?}");
                expanded.insert(prefix.clone());
            }
        }
        let leaves: Vec<(usize, &str)> = tree
            .flatten(&expanded)
            .iter()
            .filter_map(|row| match tree.node(row.node_index)? {
                KeyNode::Key {
                    segment, row_index, ..
                } => Some((*row_index, segment.as_str())),
                KeyNode::Folder { .. } => None,
            })
            .collect();
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].0, 0);
        // The ungrouped tail keeps its delimiters rather than being lost.
        assert!(leaves[0].1.contains(':'));
    }

    #[test]
    fn many_delimiters_stay_within_the_depth_cap() {
        let key = vec!["a"; 5_000].join(":");
        let tree = build_from(&[key.as_str()], ":");
        let folders = tree
            .nodes
            .iter()
            .filter(|node| matches!(node, KeyNode::Folder { prefix, .. } if !prefix.is_empty()))
            .count();
        assert!(folders <= MAX_FOLDER_DEPTH);

        let mut expanded = HashSet::new();
        for node in &tree.nodes {
            if let KeyNode::Folder { prefix, .. } = node {
                expanded.insert(prefix.clone());
            }
        }
        let leaf = tree
            .flatten(&expanded)
            .into_iter()
            .find_map(|row| match tree.node(row.node_index)? {
                KeyNode::Key {
                    segment, row_index, ..
                } => Some((*row_index, segment.as_str())),
                KeyNode::Folder { .. } => None,
            })
            .expect("the deep key stays reachable");
        assert_eq!(leaf.0, 0);
        assert!(leaf.1.contains(':'));
    }

    #[test]
    fn multibyte_segments_and_empty_leading_segments_keep_char_boundaries() {
        // A leading empty segment makes a naive byte count cut inside `é`.
        let tree = build_from(&[":é:x", "é:x"], ":");
        let mut expanded = HashSet::new();
        expanded.insert("".to_string());
        expanded.insert(":é".to_string());
        expanded.insert("é".to_string());
        let rows = tree.flatten(&expanded);
        let segments: Vec<&str> = rows
            .iter()
            .filter_map(|row| match tree.node(row.node_index)? {
                KeyNode::Folder { segment, .. } | KeyNode::Key { segment, .. } => {
                    Some(segment.as_str())
                }
            })
            .collect();
        // The leading empty folder folded with `é` into one `:é` label.
        assert_eq!(segments, vec![":é", "x", "é", "x"]);
    }

    #[test]
    fn keys_deeper_than_the_cap_keep_their_tail_as_one_leaf() {
        let deep: String = (0..40)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let expected_head: String = (0..MAX_FOLDER_DEPTH)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let expected_tail: String = (MAX_FOLDER_DEPTH..40)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let tree = build_from(&[deep.as_str()], ":");

        // The capped chain folds into a single folder, its label the first
        // `MAX_FOLDER_DEPTH` segments and no deeper.
        let folders: Vec<&KeyNode> = tree
            .nodes
            .iter()
            .filter(|node| matches!(node, KeyNode::Folder { prefix, .. } if !prefix.is_empty()))
            .collect();
        assert_eq!(folders.len(), 1);
        assert!(matches!(
            folders[0],
            KeyNode::Folder { segment, .. } if segment == &expected_head
        ));

        let expanded: HashSet<String> = tree
            .nodes
            .iter()
            .filter_map(|node| match node {
                KeyNode::Folder { prefix, .. } => Some(prefix.clone()),
                KeyNode::Key { .. } => None,
            })
            .collect();
        let tail = tree
            .flatten(&expanded)
            .into_iter()
            .find_map(|row| match tree.node(row.node_index)? {
                KeyNode::Key {
                    segment,
                    row_index: 0,
                    ..
                } => Some(segment.as_str()),
                _ => None,
            })
            .expect("the deep key stays reachable");
        assert_eq!(tail, expected_tail);
    }

    #[test]
    fn key_that_is_both_prefix_and_leaf() {
        let tree = build_from(&["user", "user:1"], ":");
        let mut expanded = HashSet::new();
        let rows = tree.flatten(&expanded);
        // Folder "user" (count 1) and Key "user" (row_index 0) coexist at root.
        assert_eq!(rows.len(), 2);
        assert!(matches!(
            tree.node(rows[0].node_index),
            Some(KeyNode::Folder {
                segment,
                key_count: 1,
                ..
            }) if segment == "user"
        ));
        assert!(matches!(
            tree.node(rows[1].node_index),
            Some(KeyNode::Key {
                segment,
                row_index: 0,
                ..
            }) if segment == "user"
        ));

        expanded.insert("user".to_string());
        let open = tree.flatten(&expanded);
        assert_eq!(open.len(), 3);
    }

    #[test]
    fn large_keyset_builds_and_flattens_cleanly() {
        let keys: Vec<String> = (0..10_000)
            .map(|i| format!("ns{}:group{}:item:{i}", i % 10, i % 100))
            .collect();
        let tree = KeyTree::build(
            keys.iter()
                .map(String::as_str)
                .enumerate()
                .map(|(row, key)| (row, key, None)),
            ":",
        );
        let mut expanded = HashSet::new();
        expanded.insert("ns0".to_string());
        let visible = tree.flatten(&expanded);
        assert!(!visible.is_empty());
    }

    /// Labels of the visible rows, with a folder's key count.
    fn labels(state: &KeyTreeState) -> Vec<(String, Option<usize>)> {
        let tree = state.tree.as_ref().expect("a built tree");
        state
            .visible
            .iter()
            .map(
                |row| match tree.node(row.node_index).expect("a visible node") {
                    KeyNode::Folder {
                        segment, key_count, ..
                    } => (segment.clone(), Some(*key_count)),
                    KeyNode::Key { segment, .. } => (segment.clone(), None),
                },
            )
            .collect()
    }

    #[test]
    fn ring_is_the_cursor_else_the_grid_rows_key() {
        let mut state = KeyTreeState::new(DEFAULT_DELIMITER.to_string());
        state.sync(1, || vec![(0, "one", None), (1, "two", None)]);
        let at = state.ring(Some(1)).expect("row 1 is a visible key");
        let tree = state.tree.clone().expect("synced");
        assert!(matches!(
            tree.node(state.visible[at].node_index),
            Some(KeyNode::Key { row_index: 1, .. })
        ));
        assert_eq!(state.ring(None), None);
        state.cursor = Some(0);
        assert_eq!(state.ring(Some(1)), Some(0));
    }

    #[test]
    fn sync_follows_a_filtered_subset_keeping_expanded() {
        let mut state = KeyTreeState::new(DEFAULT_DELIMITER.to_string());
        state.enabled = true;
        let all = [
            (0, "app:db:one", None),
            (1, "app:db:two", None),
            (2, "app:cache", None),
            (3, "bin:item", None),
            (4, "plain_key", None),
        ];
        state.sync(1, || all.to_vec());
        state.toggle_folder("app");
        state.toggle_folder("app:db");
        assert_eq!(labels(&state).len(), 7);

        // What a `MATCH app:db:one` filter lands: a new grid, so a new
        // `rows_id`, and only the matching key.
        state.sync(2, || vec![(0, "app:db:one", None)]);

        assert_eq!(state.rows_id, 2);
        assert_eq!(state.delimiter, DEFAULT_DELIMITER);
        assert!(state.expanded.contains("app"));
        assert!(state.expanded.contains("app:db"));
        // The remaining key folds its unbranched chain into one `app:db`
        // folder, still expanded.
        let rows: Vec<(String, Option<usize>)> = labels(&state);
        assert_eq!(
            rows,
            vec![("app:db".to_string(), Some(1)), ("one".to_string(), None),]
        );
        assert!(!rows.iter().any(|(label, _)| label == "bin"));
        assert!(!rows.iter().any(|(label, _)| label == "plain_key"));
    }

    #[test]
    fn sync_rebuilds_with_the_active_delimiter() {
        let mut state = KeyTreeState::new("/".to_string());
        state.enabled = true;
        state.sync(1, || vec![(0, "a/b/c", None), (1, "a/d", None)]);
        state.toggle_folder("a");
        assert_eq!(
            labels(&state),
            vec![
                ("a".to_string(), Some(2)),
                ("b".to_string(), Some(1)),
                ("d".to_string(), None),
            ]
        );

        // A `key = a/d` filter: same delimiter, expanded folder kept, and the
        // counts follow the one key left.
        state.sync(2, || vec![(0, "a/d", None)]);
        assert_eq!(state.delimiter, "/");
        assert!(state.expanded.contains("a"));
        assert_eq!(
            labels(&state),
            vec![("a".to_string(), Some(1)), ("d".to_string(), None)]
        );
    }

    #[test]
    fn unbranched_same_type_chain_folds_into_one_folder() {
        let tree = build_typed(&[("app:db:one", "string"), ("app:db:two", "string")], ":");
        // Nothing to open: the chain is one folder, so each leaf appears as
        // soon as it is expanded rather than after two folders.
        let collapsed = tree.flatten(&HashSet::new());
        assert_eq!(collapsed.len(), 1);
        let Some(KeyNode::Folder {
            prefix,
            segment,
            key_count,
            ..
        }) = tree.node(collapsed[0].node_index)
        else {
            panic!("the chain should fold into a folder");
        };
        assert_eq!(segment, "app:db");
        assert_eq!(prefix, "app:db");
        assert_eq!(*key_count, 2);

        let mut expanded = HashSet::new();
        expanded.insert(prefix.clone());
        let leaves: Vec<(&str, usize)> = tree
            .flatten(&expanded)
            .iter()
            .filter_map(|row| match tree.node(row.node_index)? {
                KeyNode::Key {
                    segment, row_index, ..
                } => Some((segment.as_str(), *row_index)),
                KeyNode::Folder { .. } => None,
            })
            .collect();
        // Row indices survive the fold, so the grid and the panel stay in step.
        assert_eq!(leaves, vec![("one", 0), ("two", 1)]);
    }

    #[test]
    fn a_chain_of_mixed_types_is_left_as_built() {
        let tree = build_typed(&[("app:db:one", "string"), ("app:db:two", "hash")], ":");
        let collapsed = tree.flatten(&HashSet::new());
        assert_eq!(collapsed.len(), 1);
        // Not folded past the first folder: the group's leaves differ in type.
        assert!(matches!(
            tree.node(collapsed[0].node_index),
            Some(KeyNode::Folder { segment, .. }) if segment == "app"
        ));

        let mut expanded = HashSet::new();
        expanded.insert("app".to_string());
        let next: Vec<&str> = tree
            .flatten(&expanded)
            .iter()
            .filter_map(|row| match tree.node(row.node_index)? {
                KeyNode::Folder { segment, .. } => Some(segment.as_str()),
                KeyNode::Key { .. } => None,
            })
            .collect();
        assert_eq!(next, vec!["app", "db"]);
    }

    #[test]
    fn a_branch_stops_the_fold() {
        let tree = build_typed(&[("app:db:one", "string"), ("app:cache:x", "string")], ":");
        // `app` has two subfolders, so it is not folded away; each child is a
        // folder holding only a leaf, so neither folds either.
        let collapsed = tree.flatten(&HashSet::new());
        assert_eq!(collapsed.len(), 1);
        assert!(matches!(
            tree.node(collapsed[0].node_index),
            Some(KeyNode::Folder { segment, .. }) if segment == "app"
        ));

        let mut expanded = HashSet::new();
        expanded.insert("app".to_string());
        let folders: Vec<&str> = tree
            .flatten(&expanded)
            .iter()
            .filter_map(|row| match tree.node(row.node_index)? {
                KeyNode::Folder { segment, .. } => Some(segment.as_str()),
                KeyNode::Key { .. } => None,
            })
            .collect();
        assert_eq!(folders, vec!["app", "cache", "db"]);
    }

    /// The expansion a filter that folds a chain leaves behind, on the states
    /// the review named: `app` open with `db` either closed or open.
    fn folded_chain_expansion(db_open: bool) -> Vec<(String, Option<usize>)> {
        let mut state = KeyTreeState::new(DEFAULT_DELIMITER.to_string());
        state.enabled = true;
        state.sync(1, || {
            vec![
                (0, "app:db:one", Some("string")),
                (1, "app:cache:x", Some("string")),
            ]
        });
        state.toggle_folder("app");
        if db_open {
            state.toggle_folder("app:db");
        }
        // A `MATCH app:db:*` leaves one key, folding `app` and `db` into one
        // node whose logical prefix is `app:db`.
        state.sync(2, || vec![(0, "app:db:one", Some("string"))]);
        labels(&state)
    }

    #[test]
    fn a_filter_does_not_open_a_folder_the_user_had_closed() {
        // `app` was open and `db` closed: the folded node is a row of its own,
        // not an excuse to show `db`'s contents.
        assert_eq!(
            folded_chain_expansion(false),
            vec![("app:db".to_string(), Some(1))]
        );
    }

    #[test]
    fn a_filter_restores_the_expansion_of_a_folder_the_user_had_open() {
        assert_eq!(
            folded_chain_expansion(true),
            vec![("app:db".to_string(), Some(1)), ("one".to_string(), None),]
        );
    }

    #[test]
    fn clearing_the_filter_brings_the_logical_folders_back_expanded() {
        let mut state = KeyTreeState::new(DEFAULT_DELIMITER.to_string());
        state.enabled = true;
        state.sync(1, || {
            vec![
                (0, "app:db:one", Some("string")),
                (1, "app:cache:x", Some("string")),
            ]
        });
        state.toggle_folder("app");
        state.toggle_folder("app:db");
        state.sync(2, || vec![(0, "app:db:one", Some("string"))]);
        // `app` and `app:db` survived the fold, so the clear brings back the
        // folders the user had opened and no other.
        state.sync(3, || {
            vec![
                (0, "app:db:one", Some("string")),
                (1, "app:cache:x", Some("string")),
            ]
        });
        assert_eq!(
            labels(&state),
            vec![
                ("app".to_string(), Some(2)),
                ("cache".to_string(), Some(1)),
                ("db".to_string(), Some(1)),
                ("one".to_string(), None),
            ]
        );
    }
}
