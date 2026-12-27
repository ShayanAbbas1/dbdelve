//! Cell references only mean something in the canvas that produced them.
//! Replacing the canvas on load, edit or refresh also replaces this history.

use super::*;
use std::collections::VecDeque;

// Bound per-tab undo memory even after a long series of slider changes.
const STEPS: usize = 32;

#[derive(PartialEq)]
struct Filters {
    selections: Vec<Selection>,
    ranges: Vec<(usize, usize)>,
}

#[derive(Default)]
pub(super) struct FilterHistory {
    entries: VecDeque<Filters>,
    current: usize,
}

impl Canvas {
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
