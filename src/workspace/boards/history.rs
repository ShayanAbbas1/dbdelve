//! Cell references belong to one set of snapshots. Edits preserve compatible
//! references while replacing or refreshing the data starts a new history.

use super::*;
use std::collections::VecDeque;

// Bound per-tab undo memory even after a long series of slider changes.
const STEPS: usize = 32;

#[derive(Clone, PartialEq)]
struct Filters {
    selections: Vec<Selection>,
    ranges: Vec<(usize, usize)>,
}

#[derive(Clone, Default)]
pub(super) struct FilterHistory {
    entries: VecDeque<Filters>,
    current: usize,
}

impl Canvas {
    // Undoing an append can remove the row that identifies a linked
    // selection. Use the same name and exact value as normal filtering.
    fn retained_key(&self, key: Selection, count: usize) -> Option<Selection> {
        if key.dataset < count {
            return Some(key);
        }
        let value = self.sets[key.dataset].data.rows[key.row].get(key.column);
        (0..count).find_map(|dataset| {
            let column = self.linked_column(key, dataset)?;
            let rows = &self.sets[dataset].data.rows;
            let row = rows.iter().position(|r| r.get(column) == value)?;
            Some(Selection {
                dataset,
                column,
                row,
            })
        })
    }

    // An edit keeps the original rows in order and can append or undo
    // datasets. Match ranges by dataset and column, not slider position.
    pub(super) fn inherit_filters(&mut self, previous: &Self) {
        let old: Vec<_> = previous
            .sets
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.range.as_ref().map(|r| (i, r)))
            .collect();
        let mut mapping = Vec::new();
        for (i, set) in self.sets.iter_mut().enumerate() {
            if let Some(range) = &mut set.range {
                let from = old
                    .iter()
                    .position(|(j, r)| *j == i && r.column == range.column);
                mapping.push((from, (range.first, range.last)));
                if let Some(index) = from {
                    let (_, source) = old[index];
                    range.first = source.first;
                    range.last = source.last;
                }
            }
        }
        let count = self.sets.len();
        let selections = |keys: &[Selection]| {
            keys.iter()
                .filter_map(|&s| previous.retained_key(s, count))
                .collect()
        };
        self.selections = selections(&previous.selections);
        let mut history = FilterHistory::default();
        for (index, entry) in previous.history.entries.iter().enumerate() {
            let next = Filters {
                selections: selections(&entry.selections),
                ranges: mapping
                    .iter()
                    .map(|&(from, defaults)| from.map_or(defaults, |i| entry.ranges[i]))
                    .collect(),
            };
            // Removing a control can collapse several steps into one.
            // Keep the cursor on that step even with forward history.
            if history.entries.back() != Some(&next) {
                history.entries.push_back(next);
            }
            if index == previous.history.current {
                history.current = history.entries.len() - 1;
            }
        }
        self.history = history;
        self.recompute_rows();
    }

    pub(super) fn remember_filters(&mut self) {
        let next = Filters {
            selections: self.selections.clone(),
            ranges: self
                .sets
                .iter()
                .filter_map(|s| s.range.as_ref())
                .map(|r| (r.first, r.last))
                .collect(),
        };
        let history = &mut self.history;
        // A drag that ends where it began must not discard the forward path.
        if history.entries.get(history.current) == Some(&next) {
            return;
        }
        history.entries.truncate(history.current + 1);
        if history.entries.len() > STEPS {
            history.entries.pop_front();
        }
        history.entries.push_back(next);
        history.current = history.entries.len() - 1;
    }

    pub(super) fn can_navigate(&self, forward: bool) -> bool {
        if forward {
            self.history.current + 1 < self.history.entries.len()
        } else {
            self.history.current > 0
        }
    }

    pub(super) fn navigate(&mut self, forward: bool) -> bool {
        if !self.can_navigate(forward) {
            return false;
        }
        let history = &mut self.history;
        if forward {
            history.current += 1;
        } else {
            history.current -= 1;
        }
        let entry = &history.entries[history.current];
        self.selections.clone_from(&entry.selections);
        for (range, &(first, last)) in self
            .sets
            .iter_mut()
            .filter_map(|s| s.range.as_mut())
            .zip(&entry.ranges)
        {
            range.reset();
            range.first = first;
            range.last = last;
        }
        self.recompute();
        true
    }
}
