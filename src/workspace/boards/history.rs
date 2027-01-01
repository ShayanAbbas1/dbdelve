//! Cell references belong to one set of snapshots. Edits preserve compatible
//! references. Refresh remaps them by exact value, including SQL NULL.

use super::*;
use std::collections::VecDeque;

// Bound per-tab undo memory even after a long series of slider changes.
const STEPS: usize = 32;

#[derive(Clone, PartialEq)]
struct Filters {
    controls: visual::controls::Values,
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
    fn retained_key(&self, key: Selection, next: &Self) -> Option<Selection> {
        let source = &self.sets[key.dataset].data;
        let value = source.rows[key.row].get(key.column);
        if let Some(set) = next.sets.get(key.dataset) {
            if Arc::ptr_eq(source, &set.data) {
                return Some(key);
            }
            let row = set
                .data
                .rows
                .iter()
                .position(|r| r.get(key.column) == value)?;
            return Some(Selection { row, ..key });
        }
        (0..next.sets.len()).find_map(|dataset| {
            let column = self.linked_column(key, dataset)?;
            let rows = &next.sets[dataset].data.rows;
            let row = rows.iter().position(|r| r.get(column) == value)?;
            Some(Selection {
                dataset,
                column,
                row,
            })
        })
    }

    // Match ranges by dataset, column and the original endpoint values.
    // Labels may be shortened for display and cannot serve as keys.
    pub(super) fn inherit_filters(&mut self, previous: &Self) {
        let old: Vec<_> = previous
            .sets
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.range.as_ref().map(|r| (i, r)))
            .collect();
        let mut mapping = Vec::new();
        for (i, set) in self.sets.iter().enumerate() {
            if let Some(range) = &set.range {
                let from = old
                    .iter()
                    .position(|(j, r)| *j == i && r.column == range.column);
                let old = &old;
                mapping.push(move |entry: Option<&Filters>| {
                    let Some(index) = from else {
                        return (range.first, range.last);
                    };
                    let (_, source) = old[index];
                    let bounds = entry.map_or((source.first, source.last), |f| f.ranges[index]);
                    range.remap(&set.data, source, &previous.sets[i].data, bounds)
                });
            }
        }
        let active: Vec<_> = mapping.iter().map(|remap| remap(None)).collect();
        // Multi-select histories commonly share all but one key. Look up a
        // changed row only once across the entire history.
        let mut remapped = HashMap::new();
        let mut selections = |keys: &[Selection]| {
            keys.iter()
                .filter_map(|&s| {
                    *remapped
                        .entry(s)
                        .or_insert_with(|| previous.retained_key(s, self))
                })
                .collect()
        };
        let active_keys = selections(&previous.selections);
        let mut history = FilterHistory::default();
        for (index, entry) in previous.history.entries.iter().enumerate() {
            // A layout edit can remove or repurpose an ID. Preserve other
            // steps, including options only visible at their own filter.
            let controls = self
                .program
                .controls
                .iter()
                .map(|spec| {
                    let value = entry
                        .controls
                        .get(&spec.id)
                        .filter(|v| {
                            std::mem::discriminant(*v) == std::mem::discriminant(&spec.value)
                        })
                        .cloned()
                        .unwrap_or_else(|| spec.kind.initial());
                    (spec.id.clone(), value)
                })
                .collect();
            let next = Filters {
                controls,
                selections: selections(&entry.selections),
                ranges: mapping.iter().map(|remap| remap(Some(entry))).collect(),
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
        self.settle_control_history();
        self.selections = active_keys;
        for (range, bounds) in self
            .sets
            .iter_mut()
            .filter_map(|s| s.range.as_mut())
            .zip(active)
        {
            (range.first, range.last) = bounds;
        }
        self.recompute_rows();
    }

    // The current entry needs the value actually returned to Luau, which
    // can fall back when choices change. A drag commits only on release.
    pub(super) fn settle_control_history(&mut self) {
        if !self.program.dragging
            && let Some(current) = self.history.entries.get_mut(self.history.current)
        {
            current.controls = self.program.values();
        }
    }

    pub(super) fn remember_filters(&mut self) {
        let next = Filters {
            controls: self.program.values(),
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
        self.program.resetting = false;
        self.program.dragging = false;
        for spec in &mut self.program.controls {
            spec.value = entry
                .controls
                .get(&spec.id)
                .cloned()
                .unwrap_or_else(|| spec.kind.initial());
        }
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
