//! A selection is a cell in one of the original reads. Link columns by
//! exact, unambiguous names, never by index across two different schemas.
//! No join is performed. Each dataset keeps its own grain and row order.

use super::*;

pub(super) struct Projection {
    pub(super) data: Arc<db::QueryResult>,
    // A map, an export and a Luau worker can all outlive this filter.
    // Give them the same immutable index instead of copying it per frame.
    pub(super) rows: Arc<[usize]>,
    pub(super) pending_rows: Option<Arc<[usize]>>,
    pub(super) page: usize,
    pub(super) column_page: usize,
    // Unlinked datasets ignore the range. An unmatched row in a linked
    // dataset returns only when the entire range is visible.
    range_rows: Vec<(usize, Vec<Option<usize>>)>,
    pub(super) range: Option<OrderedRange>,
    pub(super) filter: Option<usize>,
    pub(super) filters: Arc<Vec<Category>>,
    // (category index, linked selection index), refreshed with the visible rows.
    pub(super) checked: Vec<(usize, usize)>,
}

impl Projection {
    pub(super) fn new(data: &Arc<db::QueryResult>) -> Self {
        Self {
            data: data.clone(),
            rows: Arc::default(),
            pending_rows: None,
            page: 0,
            column_page: 0,
            range_rows: vec![],
            range: None,
            filter: None,
            filters: Arc::default(),
            checked: Vec::new(),
        }
    }
}

fn unique(data: &db::QueryResult, name: &str) -> Option<usize> {
    let mut matches = data
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name == name);
    let (column, _) = matches.next()?;
    matches.next().is_none().then_some(column)
}

fn linked(sets: &[Projection], from: usize, column: usize, to: usize) -> Option<usize> {
    if from == to {
        return Some(column);
    }
    let data = &sets[from].data;
    let name = &data.columns[column].name;
    if name.trim().is_empty() || unique(data, name).is_none() {
        return None;
    }
    unique(&sets[to].data, name)
}

impl Canvas {
    pub(super) fn new(board: Board) -> Result<Self, String> {
        board.validate_local()?;
        let columns: Vec<_> = board.datasets().map(|d| d.columns.as_slice()).collect();
        let spec = visual::parse_columns(&board.source, &columns)?;
        let mut canvas = Self::from_spec(board, spec);
        canvas.recompute();
        Ok(canvas)
    }

    pub(super) fn from_spec(board: Board, spec: visual::Board) -> Self {
        let mut sets: Vec<_> = board.datasets().map(Projection::new).collect();
        for (i, set) in sets.iter_mut().enumerate() {
            let definition = spec.filters.iter().find(|f| f.dataset == i);
            let (filter, range) = match definition {
                Some(f) => (f.filter, f.range),
                None if i == 0 => (spec.filter, spec.range),
                None => continue,
            };
            if filter.is_none() && range.is_none() {
                continue;
            }
            let rows: Vec<_> = (0..set.data.rows.len()).collect();
            set.filter = filter;
            if let Some(x) = filter {
                set.filters = Arc::new(categories(&set.data, &rows, i, x, true).0);
            }
            set.range = range.and_then(|column| OrderedRange::new(&set.data, &rows, i, column));
        }
        // Cache exact period matches in both directions. An unlinked range
        // must leave unrelated datasets alone even during a slider drag.
        for from in 0..sets.len() {
            let Some(column) = sets[from].range.as_ref().map(|r| r.column) else {
                continue;
            };
            if !(0..sets.len()).any(|to| to != from && linked(&sets, from, column, to).is_some()) {
                continue;
            }
            let data = sets[from].data.clone();
            let periods: HashMap<_, _> = data
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| (row.get(column), i))
                .collect();
            for to in 0..sets.len() {
                if from != to
                    && let Some(other) = linked(&sets, from, column, to)
                {
                    let set = &mut sets[to];
                    let matches = set
                        .data
                        .rows
                        .iter()
                        .map(|row| periods.get(&row.get(other)).copied())
                        .collect();
                    set.range_rows.push((from, matches));
                }
            }
        }
        let mut canvas = Self {
            revision: edits::next_id(),
            program: Default::default(),
            generation: Rc::new(()),
            history: Default::default(),
            motion: Default::default(),
            entrance: Default::default(),
            sets,
            board,
            spec,
            selections: vec![],
            views: vec![],
        };
        canvas.remember_filters();
        canvas
    }

    pub(super) fn updated(&self, data: Vec<Arc<db::QueryResult>>) -> Result<Board, String> {
        if data.len() != self.sets.len()
            || self.board.datasets().zip(&data).any(|(a, b)| {
                !a.columns
                    .iter()
                    .map(|c| &c.name)
                    .eq(b.columns.iter().map(|c| &c.name))
            })
        {
            return Err(
                crate::i18n::t("boards.datasets.columns_changed_start_a_new_board_from").into(),
            );
        }
        let mut board = self.board.clone();
        board.page_offset = None;
        board.data = data[0].clone();
        for (dataset, rows) in board.extra.iter_mut().zip(data.into_iter().skip(1)) {
            dataset.data = rows;
        }
        Ok(board)
    }

    // A derived category can drill down only if it identifies a real
    // source value in an unambiguously named column. Never reinterpret
    // computed row numbers as offsets in the original result.
    pub(super) fn source_key(&self, key: Selection) -> Option<Selection> {
        if let Some(set) = self.sets.get(key.dataset) {
            return (key.column < set.data.columns.len() && key.row < set.data.rows.len())
                .then_some(key);
        }
        let data = &self
            .program
            .computed
            .get(key.dataset - self.sets.len())?
            .data;
        let name = &data.columns.get(key.column)?.name;
        let value = data.rows.get(key.row)?.get(key.column);
        self.sets.iter().enumerate().find_map(|(dataset, set)| {
            let column = unique(&set.data, name)?;
            let row = set.data.rows.iter().position(|r| r.get(column) == value)?;
            Some(Selection {
                dataset,
                column,
                row,
            })
        })
    }

    pub(super) fn matching(&self, key: Selection) -> Option<usize> {
        let value = self.sets.get(key.dataset)?.data.rows[key.row].get(key.column);
        self.selections.iter().position(|s| {
            self.linked_column(*s, key.dataset) == Some(key.column)
                && self.sets[s.dataset].data.rows[s.row].get(s.column) == value
        })
    }

    pub(super) fn selected(&self, key: Selection) -> bool {
        self.matching(key).is_some()
    }

    pub(super) fn toggle(&mut self, key: Selection) {
        if let Some(i) = self.matching(key) {
            self.selections.remove(i);
        } else {
            self.selections.push(key);
        }
        self.remember_filters();
        self.recompute();
    }

    pub(super) fn linked_column(&self, key: Selection, dataset: usize) -> Option<usize> {
        linked(&self.sets, key.dataset, key.column, dataset)
    }

    #[cfg(test)]
    pub(super) fn select(&mut self, selection: Option<Selection>) {
        self.select_keys(selection.as_slice());
    }

    pub(super) fn select_keys(&mut self, keys: &[Selection]) {
        if keys.is_empty() {
            self.program.resetting = !self.program.controls.is_empty();
            self.program.dragging = false;
            for spec in &mut self.program.controls {
                spec.value = spec.kind.initial();
            }
            self.selections.clear();
            for range in self.sets.iter_mut().filter_map(|s| s.range.as_mut()) {
                range.reset();
            }
        }
        for &key in keys {
            // A linked dataset can express the same filter with a different
            // source row. Keep its original key and position in the chip row.
            if self.selected(key)
                && self
                    .selections
                    .iter()
                    .filter(|&&s| self.linked_column(s, key.dataset) == Some(key.column))
                    .count()
                    == 1
            {
                continue;
            }
            self.forget(key.dataset, key.column);
            self.selections.push(key);
        }
        self.remember_filters();
        self.recompute();
    }

    fn forget(&mut self, dataset: usize, column: usize) {
        self.selections
            .retain(|s| linked(&self.sets, s.dataset, s.column, dataset) != Some(column));
    }

    pub(super) fn clear_column(&mut self, dataset: usize, column: usize) {
        self.forget(dataset, column);
        self.remember_filters();
        self.recompute();
    }

    fn filtered(&self, dataset: usize) -> Arc<[usize]> {
        let rows = &self.sets[dataset].data.rows;
        // Union exact values within a column, then intersect columns and ranges.
        // SQL NULL remains distinct from both an empty cell and the text "NULL".
        let mut filters: HashMap<usize, HashSet<Option<&str>>> = HashMap::new();
        for &s in &self.selections {
            if let Some(column) = self.linked_column(s, dataset) {
                filters
                    .entry(column)
                    .or_default()
                    .insert(self.sets[s.dataset].data.rows[s.row].get(s.column));
            }
        }
        let set = &self.sets[dataset];
        let range = set.range.as_ref().filter(|r| r.active());
        let linked_ranges: Vec<_> = set
            .range_rows
            .iter()
            .filter_map(|(from, shared)| {
                self.sets[*from]
                    .range
                    .as_ref()
                    .filter(|r| r.active())
                    .map(|r| (r, shared))
            })
            .collect();
        if filters.is_empty() && range.is_none() && linked_ranges.is_empty() {
            return (0..rows.len()).collect();
        }
        (0..rows.len())
            .filter(|&i| {
                range.is_none_or(|r| r.contains(i))
                    && linked_ranges
                        .iter()
                        .all(|(r, shared)| shared[i].is_some_and(|row| r.contains(row)))
                    && filters
                        .iter()
                        .all(|(&column, values)| values.contains(&rows[i].get(column)))
            })
            .collect()
    }

    fn checked_filters(&self, dataset: usize) -> Vec<(usize, usize)> {
        let set = &self.sets[dataset];
        let Some(column) = set.filter else {
            return Vec::new();
        };
        if set.filters.len() <= 5 || self.selections.is_empty() {
            return Vec::new();
        }
        let mut values: HashMap<_, _> = self
            .selections
            .iter()
            .enumerate()
            .filter(|(_, s)| self.linked_column(**s, dataset) == Some(column))
            .map(|(i, s)| (self.sets[s.dataset].data.rows[s.row].get(s.column), i))
            .collect();
        let mut checked = Vec::with_capacity(values.len());
        for (i, category) in set.filters.iter().enumerate() {
            if values.is_empty() {
                break;
            }
            if let Some(index) = values.remove(&set.data.rows[category.key.row].get(column)) {
                checked.push((i, index));
            }
        }
        checked
    }

    pub(super) fn recompute_rows(&mut self) {
        for i in 0..self.sets.len() {
            self.sets[i].checked = self.checked_filters(i);
            let rows = self.filtered(i);
            let set = &mut self.sets[i];
            // Keep raw tables and maps on the same revision as computed cards
            // until the worker accepts this selection.
            if self.program.active && !self.views.is_empty() {
                set.pending_rows = Some(rows);
            } else {
                set.rows = rows;
                set.page = 0;
            }
        }
    }

    pub(super) fn recompute(&mut self) {
        self.revision = edits::next_id();
        self.recompute_rows();
        if self.program.active {
            // Old cards stay visible while the script runs. Invalidate their
            // queued actions as soon as their source rows change.
            self.generation = Rc::new(());
            self.program.dirty = true;
        } else {
            self.project_cards();
        }
    }

    pub(super) fn start_entrance(&mut self, opening: bool) {
        // Start only after the projection is ready, never while Luau is
        // pending, on a viewport change or at every step of a slider drag.
        let animate = self.spec.animate
            && !self.program.dragging
            && !self
                .sets
                .iter()
                .any(|set| set.range.as_ref().is_some_and(|r| r.dragging));
        let charts = self
            .views
            .iter()
            .rposition(|v| v.content.is_chart())
            .map_or(0, |i| i + 1);
        self.entrance = chart_motion::Entrance::new(if animate { charts } else { 0 }, opening);
    }

    pub(super) fn project_cards(&mut self) {
        self.revision = edits::next_id();
        self.generation = Rc::new(());
        let opening = self.views.is_empty();
        self.views = self
            .spec
            .cards
            .iter()
            .enumerate()
            .map(|(index, card)| {
                if let Some(Some(error)) = self.program.errors.get(index) {
                    return View {
                        skipped: 0,
                        content: Content::Error(error.clone()),
                        caption: String::new(),
                    };
                }
                let set = self.projection(card.dataset);
                let mut view = project(&set.data, card, &set.rows);
                if self.spec.animate
                    && let Content::Ranking(rank) = &mut view.content
                {
                    // Computed rows are rebuilt after every selection. Only
                    // raw snapshots retain the previous row identities.
                    let previous = self
                        .views
                        .get(index)
                        .filter(|_| card.dataset < self.sets.len());
                    rank.animate(previous, &set.data, card.aggregate);
                }
                view
            })
            .collect();
        self.start_entrance(opening);
        if self.spec.animate {
            self.motion.update(&self.views);
        } else {
            self.motion = Default::default();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use board_data::Dataset;

    fn example() -> Canvas {
        Canvas::new(Board {
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            name: "Pipeline".into(),
            source: r#"{"title":"Pipeline","filter":0,"range":1,"cards":[
                {"kind":"kpi","title":"Events","aggregate":"count"},
                {"kind":"kpi","title":"Cost","dataset":1,"y":0,"aggregate":"sum"},
                {"kind":"table","title":"Inventory","dataset":2}
            ]}"#
            .into(),
            data: Arc::new(db::result(
                &["region", "month"],
                &[
                    &[Some("West"), Some("Jan")],
                    &[Some("East"), Some("Feb")],
                    &[None, Some("Mar")],
                ],
            )),
            refresh: None,
            extra: vec![
                Dataset {
                    data: Arc::new(db::result(
                        &["cost", "month", "region"],
                        &[
                            &[Some("9"), Some("Feb"), Some("East")],
                            &[Some("3"), Some("Apr"), Some("East")],
                            &[Some("7"), Some("Jan"), Some("West")],
                            &[Some("5"), Some("Jan"), None],
                            &[Some("6"), Some("Jan"), Some("NULL")],
                        ],
                    )),
                    refresh: None,
                },
                Dataset {
                    data: Arc::new(db::result(
                        &["region", "region", "Month"],
                        &[&[Some("East"), Some("West"), Some("Apr")]],
                    )),
                    refresh: None,
                },
            ],
        })
        .unwrap()
    }

    #[test]
    fn visible_indices_are_shared_until_a_new_filter_is_projected() {
        let mut c = example();
        let before = c.inputs();
        assert!(Arc::ptr_eq(&before[0].rows, &c.sets[0].rows));
        let all = before[0].rows.len();
        c.select(Some(c.sets[0].filters[0].key));
        assert!(c.sets[0].rows.len() < all);
        assert_eq!(before[0].rows.len(), all);
        assert!(!Arc::ptr_eq(&before[0].rows, &c.sets[0].rows));
        assert!(Arc::ptr_eq(&c.inputs()[0].rows, &c.sets[0].rows));
    }

    #[test]
    fn names_and_filters_resolve_locally_and_history_restores_both_ranges() {
        let mut b = example().board;
        b.source = r#"return dashboard {
            title="Test", tone="positive", filters={
                {dataset=0,filter="region",range="month"},
                {dataset=1,filter="cost",range="month"},
            },cards={
                kpi {title="Sum",dataset=1,y="cost",aggregate="sum",tone="danger"},
                line {title="Sales",dataset=1,x="month",y="cost",group="region"}
            }
        }"#
        .into();
        let mut c = Canvas::new(b.clone()).unwrap();
        assert_eq!(c.filter_label(0, 1), "Dataset 0 · month");
        assert_eq!(c.filter_label(1, 1), "Dataset 1 · month");
        assert_ne!(
            control_id("board-filter-0", 0),
            control_id("board-filter-0", 1)
        );
        assert_eq!(c.spec.cards[1].group, Some(2));
        assert_eq!(c.spec.cards[0].tone, Some(visual::Tone::Danger));
        assert_eq!(c.spec.tone, visual::Tone::Positive);
        c.sets[1].range.as_mut().unwrap().last = 0;
        c.remember_filters();
        c.recompute();
        assert_eq!(c.sets[0].rows.as_ref(), [1]);
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        c.sets[0].range.as_mut().unwrap().last = 0;
        c.select(Some(c.sets[1].filters[0].key));
        assert!(c.sets[0].rows.is_empty() && c.sets[1].rows.is_empty());
        assert!(c.navigate(false));
        assert_eq!(c.sets[0].rows.as_ref(), [1]);
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        c.select(None);
        assert_eq!(c.sets[0].rows.len(), 3);
        assert_eq!(c.sets[1].rows.len(), 5);
        for bad in [
            b.source.replace("dataset=1,filter", "dataset=0,filter"),
            b.source.replace("dataset=1,filter", "dataset=3,filter"),
            b.source.replace("positive", "#123456"),
            b.source.replace("group=\"region\"", "group=\"month\""),
        ] {
            let mut invalid = b.clone();
            invalid.source = bad;
            assert!(Canvas::new(invalid).is_err());
        }
        b.source = r#"{"title":"Rows","filters":[{"dataset":2,"filter":"region"}],"cards":[{"kind":"table","title":"Rows"}]}"#.into();
        assert!(Canvas::new(b.clone()).err().unwrap().contains("Ambiguous"));
        b.source = b.source.replace("\"region\"", "0");
        assert!(Canvas::new(b).is_ok());
    }

    #[test]
    fn multiple_values_link_by_exact_value_and_intersect_other_columns() {
        let mut c = example();
        let east = c.sets[0].filters[1].key;
        let null = c.sets[0].filters[2].key;
        let linked = Selection {
            dataset: 1,
            column: 2,
            row: 1,
        };
        c.toggle(east);
        c.toggle(null);
        assert_eq!(c.sets[0].rows.as_ref(), [1, 2]);
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1, 3]);
        assert_eq!(c.sets[2].rows.as_ref(), [0]);
        c.toggle(linked);
        assert_eq!(c.sets[1].rows.as_ref(), [3]);
        c.toggle(linked);
        c.toggle(Selection {
            dataset: 0,
            column: 1,
            row: 1,
        });
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        assert!(c.navigate(false));
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1, 3]);
        c.select(Some(east));
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1]);
    }

    #[test]
    fn matching_columns_link_in_both_directions_without_joining_or_guessing() {
        let mut c = example();
        c.select(Some(Selection {
            dataset: 1,
            column: 2,
            row: 1,
        }));
        assert!(c.selected(c.sets[0].filters[1].key));
        assert_eq!(c.sets[0].rows.as_ref(), [1]);
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1]);
        assert_eq!(c.sets[2].rows.as_ref(), [0]);
        assert!(matches!(c.views[1].content, Content::Kpi(_, Some(12.))));
        c.select(Some(c.sets[0].filters[2].key));
        assert_eq!(c.selections.len(), 1);
        assert_eq!(c.sets[1].rows.as_ref(), [3]);
        c.clear_column(1, 2);
        assert!(c.selections.is_empty());
        c.select(Some(Selection {
            dataset: 2,
            column: 1,
            row: 0,
        }));
        assert_eq!(c.sets[0].rows.len(), 3);
        assert_eq!(c.sets[1].rows.len(), 5);
    }

    #[test]
    fn linked_filters_navigate_as_one_step_without_recording_equivalent_keys() {
        let mut c = example();
        let east = c.sets[0].filters[1].key;
        let linked_east = Selection {
            dataset: 1,
            column: 2,
            row: 1,
        };
        let feb = Selection {
            dataset: 1,
            column: 1,
            row: 0,
        };
        c.select_keys(&[linked_east, feb]);
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        c.clear_column(1, 1);
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1]);
        assert!(c.navigate(false));
        c.select(Some(east));
        assert!(c.navigate(true));
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1]);
        assert!(c.navigate(false));
        assert!(c.navigate(false));
        assert!(!c.navigate(false));
        assert_eq!(c.sets[1].rows.len(), 5);
        c.select(None);
        assert!(c.can_navigate(true));
        c.select(Some(c.sets[0].filters[2].key));
        assert!(!c.navigate(true));
        assert_eq!(c.sets[1].rows.as_ref(), [3]);
        let fresh = Canvas::new(c.board.clone()).unwrap();
        assert!(!fresh.can_navigate(false) && !fresh.can_navigate(true));
    }

    #[test]
    fn history_caps_both_directions_and_restores_range_with_selection() {
        let mut c = example();
        for i in 0..40 {
            c.select(Some(c.sets[0].filters[i % 2].key));
        }
        for _ in 0..32 {
            assert!(c.navigate(false));
        }
        assert!(!c.navigate(false));
        for _ in 0..32 {
            assert!(c.navigate(true));
        }
        assert!(!c.navigate(true));
        c.sets[0].range.as_mut().unwrap().last = 1;
        c.remember_filters();
        c.select(None);
        assert_eq!(c.sets[1].rows.len(), 5);
        assert!(c.navigate(false));
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        assert!(c.navigate(false));
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1]);
    }

    #[test]
    fn restricted_range_compares_values_instead_of_row_positions() {
        let mut c = example();
        c.sets[0].range.as_mut().unwrap().last = 1;
        c.recompute();
        assert_eq!(c.sets[0].rows.as_ref(), [0, 1]);
        assert_eq!(c.sets[1].rows.as_ref(), [0, 2, 3, 4]);
        assert_eq!(c.sets[2].rows.as_ref(), [0]);
        c.select(Some(c.sets[0].filters[1].key));
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        c.select(None);
        assert_eq!(c.sets[1].rows.len(), 5);
    }

    // The original secondary range filter, independent of cached row links.
    fn by_value(c: &Canvas, dataset: usize) -> Arc<[usize]> {
        let rows = &c.sets[dataset].data.rows;
        let Some(r) = c.sets[0].range.as_ref().filter(|r| r.active()) else {
            return (0..rows.len()).collect();
        };
        let Some(column) = linked(&c.sets, 0, r.column, dataset) else {
            return (0..rows.len()).collect();
        };
        let names: HashSet<_> = c
            .board
            .data
            .rows
            .iter()
            .enumerate()
            .filter(|(i, _)| r.contains(*i))
            .map(|(_, row)| row.get(r.column))
            .collect();
        (0..rows.len())
            .filter(|&i| names.contains(&rows[i].get(column)))
            .collect()
    }

    #[test]
    fn linked_periods_match_raw_values_at_every_endpoint_and_after_refresh() {
        let mut b = example().board;
        b.data = Arc::new(db::result(
            &["region", "month"],
            &[
                &[Some("West"), None],
                &[Some("East"), Some("NULL")],
                &[Some("West"), Some("")],
                &[Some("West"), None],
            ],
        ));
        b.extra[0].data = Arc::new(db::result(
            &["cost", "region", "month"],
            &[
                &[Some("1"), None, Some("")],
                &[Some("2"), None, None],
                &[Some("3"), None, Some("NULL")],
                &[Some("4"), None, Some("Apr")],
                &[Some("5"), None, None],
            ],
        ));
        b.extra[1].data = Arc::new(db::result(&["month", "month"], &[&[Some("Apr"), None]]));
        let mut c = Canvas::new(b).unwrap();
        let end = c.sets[0].range.as_ref().unwrap().last;
        for first in 0..=end {
            for last in first..=end {
                let r = c.sets[0].range.as_mut().unwrap();
                r.first = first;
                r.last = last;
                assert_eq!(c.filtered(1), by_value(&c, 1));
                assert_eq!(c.filtered(2).as_ref(), [0]);
            }
        }
        c.select(None);
        assert_eq!(c.sets[1].rows.as_ref(), [0, 1, 2, 3, 4]);
        let mut next: Vec<_> = c.board.datasets().cloned().collect();
        next[0] = Arc::new(db::result(
            &["region", "month"],
            &[&[Some("West"), Some("Apr")], &[Some("East"), None]],
        ));
        let mut refreshed = Canvas::new(c.updated(next).unwrap()).unwrap();
        refreshed.sets[0].range.as_mut().unwrap().last = 0;
        assert_eq!(refreshed.filtered(1).as_ref(), [3]);
    }

    #[test]
    #[ignore = "local timing comparison, run with --ignored --nocapture"]
    fn benchmark_linked_range_filter() {
        use std::{hint::black_box, time::Instant};
        let mut b = example().board;
        let periods: Vec<_> = (0..1000).map(|i| format!("Period {i:04}")).collect();
        let rows: Vec<_> = periods
            .iter()
            .map(|p| [Some("1"), Some(p.as_str())])
            .collect();
        let mut refs: Vec<_> = rows.iter().map(|row| row.as_slice()).collect();
        b.data = Arc::new(db::result(&["region", "month"], &refs));
        refs.reverse();
        b.extra[0].data = Arc::new(db::result(&["cost", "month"], &refs));
        b.extra[1].data = Arc::new(db::result(&["item"], &[]));
        let mut c = Canvas::new(b).unwrap();
        c.sets[0].range.as_mut().unwrap().last = 499;
        assert_eq!(c.filtered(1), by_value(&c, 1));
        let mut time = |filter: fn(&Canvas, usize) -> Arc<[usize]>| {
            let start = Instant::now();
            for i in 0..1000 {
                let r = c.sets[0].range.as_mut().unwrap();
                r.first = i % 500;
                r.last = r.first + 499;
                black_box(filter(black_box(&c), 1));
            }
            start.elapsed()
        };
        println!(
            "1,000 secondary filters over 2,000 total rows. By value {:?}, cached {:?}",
            time(by_value),
            time(Canvas::filtered)
        );
    }

    #[test]
    fn a_changed_or_missing_secondary_schema_rejects_the_entire_update() {
        let c = example();
        let mut next: Vec<_> = c.board.datasets().cloned().collect();
        assert!(c.updated(next.clone()).is_ok());
        next[1] = next[0].clone();
        assert!(c.updated(next).is_err());
        assert!(c.updated(vec![]).is_err());
        assert_eq!(c.sets[1].rows.len(), 5);
    }
}
