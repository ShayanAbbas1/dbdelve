//! Delimiter-grouped folder tree for key-value results (e.g. Redis keys).
//!
//! Builds an arena-backed prefix tree referencing row indices in `ResultGrid`
//! without duplicating cell values, and flattens visible rows for virtualized
//! `uniform_list` rendering.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) const DEFAULT_DELIMITER: &str = ":";

/// What an empty segment shows, since it has no text of its own.
pub(crate) const EMPTY_SEGMENT_LABEL: &str = "(empty)";

/// The text a segment shows. A segment spelled exactly like the empty
/// indicator is quoted, so a real `(empty)` folder is not read as the
/// placeholder -- the underlying key and its navigation are untouched.
pub(crate) fn segment_label(segment: &str) -> String {
    match segment {
        "" => EMPTY_SEGMENT_LABEL.to_string(),
        EMPTY_SEGMENT_LABEL => format!("\"{segment}\""),
        _ => segment.to_string(),
    }
}

/// How many folder levels a key is grouped into. A deeper key keeps its
/// remaining segments as one leaf, so it stays reachable and the recursive
/// finalize/flatten never walk an arbitrarily deep path.
const MAX_FOLDER_DEPTH: usize = 32;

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
    /// Build a prefix tree from `(row_index, key)` pairs using `delimiter`.
    ///
    /// An empty `delimiter` produces a flat root-level list of keys.
    pub(crate) fn build<'a>(keys: impl Iterator<Item = (usize, &'a str)>, delimiter: &str) -> Self {
        let mut nodes = vec![KeyNode::Folder {
            prefix: String::new(),
            segment: String::new(),
            key_count: 0,
            children: Vec::new(),
        }];

        if delimiter.is_empty() {
            let mut root_children = Vec::new();
            for (row_index, key) in keys {
                let idx = nodes.len();
                nodes.push(KeyNode::Key {
                    segment: key.to_string(),
                    row_index,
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

        for (row_index, key) in keys {
            let segments: Vec<&str> = key.split(delimiter).collect();
            let folders_in_path = segments.len().saturating_sub(1);
            let split_at = folders_in_path.min(MAX_FOLDER_DEPTH);
            // The leaf is the rest of the key from the last folder, which a key
            // deeper than the cap keeps whole rather than losing its tail.
            let leaf = match segments.get(split_at) {
                Some(seg) => {
                    let start = seg.as_ptr() as usize - key.as_ptr() as usize;
                    &key[start..]
                }
                None => "",
            };
            let mut parent = 0usize;
            for &seg in &segments[..split_at] {
                // Offsets into `key` rather than a running byte count: a
                // leading or repeated delimiter must not put the prefix cut
                // inside a multibyte character.
                let end = seg.as_ptr() as usize - key.as_ptr() as usize + seg.len();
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
            let idx = nodes.len();
            nodes.push(KeyNode::Key {
                segment: leaf.to_string(),
                row_index,
            });
            if let KeyNode::Folder { children, .. } = &mut nodes[parent] {
                children.push(idx);
            }
        }

        let mut tree = Self { nodes };
        tree.finalize(0);
        tree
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
}

impl KeyTreeState {
    pub(crate) fn new(delimiter: String) -> Self {
        Self {
            enabled: false,
            delimiter,
            expanded: HashSet::new(),
            tree: None,
            visible: Arc::new(Vec::new()),
            rows_id: u64::MAX,
            built_delimiter: String::new(),
        }
    }

    /// Ensure `tree` and `visible` are up to date for `(rows_id, delimiter)`.
    /// Rebuilds only when `rows_id` or `delimiter` changed.
    pub(crate) fn sync<'a>(&mut self, rows_id: u64, keys: impl FnOnce() -> Vec<(usize, &'a str)>) {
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
        KeyTree::build(keys.iter().copied().enumerate(), delimiter)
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
        assert_eq!(segments, vec!["", "é", "x", "é", "x"]);
    }

    #[test]
    fn keys_deeper_than_the_cap_keep_their_tail_as_one_leaf() {
        let deep: String = (0..40)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let expected_tail: String = (MAX_FOLDER_DEPTH..40)
            .map(|i| format!("s{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let tree = build_from(&[deep.as_str()], ":");

        let folders = tree
            .nodes
            .iter()
            .filter(|node| matches!(node, KeyNode::Folder { prefix, .. } if !prefix.is_empty()))
            .count();
        assert_eq!(folders, MAX_FOLDER_DEPTH);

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
        let tree = KeyTree::build(keys.iter().map(String::as_str).enumerate(), ":");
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
    fn sync_follows_a_filtered_subset_keeping_expanded() {
        let mut state = KeyTreeState::new(DEFAULT_DELIMITER.to_string());
        state.enabled = true;
        let all = [
            (0, "app:db:one"),
            (1, "app:db:two"),
            (2, "app:cache"),
            (3, "bin:item"),
            (4, "plain_key"),
        ];
        state.sync(1, || all.to_vec());
        state.toggle_folder("app");
        state.toggle_folder("app:db");
        assert_eq!(labels(&state).len(), 7);

        // What a `MATCH app:db:one` filter lands: a new grid, so a new
        // `rows_id`, and only the matching key.
        state.sync(2, || vec![(0, "app:db:one")]);

        assert_eq!(state.rows_id, 2);
        assert_eq!(state.delimiter, DEFAULT_DELIMITER);
        assert!(state.expanded.contains("app"));
        assert!(state.expanded.contains("app:db"));
        let rows: Vec<(String, Option<usize>)> = labels(&state);
        assert_eq!(
            rows,
            vec![
                ("app".to_string(), Some(1)),
                ("db".to_string(), Some(1)),
                ("one".to_string(), None),
            ]
        );
        assert!(!rows.iter().any(|(label, _)| label == "bin"));
        assert!(!rows.iter().any(|(label, _)| label == "plain_key"));
    }

    #[test]
    fn sync_rebuilds_with_the_active_delimiter() {
        let mut state = KeyTreeState::new("/".to_string());
        state.enabled = true;
        state.sync(1, || vec![(0, "a/b/c"), (1, "a/d")]);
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
        state.sync(2, || vec![(0, "a/d")]);
        assert_eq!(state.delimiter, "/");
        assert!(state.expanded.contains("a"));
        assert_eq!(
            labels(&state),
            vec![("a".to_string(), Some(1)), ("d".to_string(), None)]
        );
    }
}
