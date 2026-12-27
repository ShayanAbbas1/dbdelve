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
        self.selections = previous
            .selections
            .iter()
            .copied()
            .filter(|s| s.dataset < count)
            .collect();
        self.history = previous.history.clone();
        for entry in &mut self.history.entries {
            entry.selections.retain(|s| s.dataset < count);
            entry.ranges = mapping
                .iter()
                .map(|&(from, defaults)| from.map_or(defaults, |i| entry.ranges[i]))
                .collect();
        }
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
