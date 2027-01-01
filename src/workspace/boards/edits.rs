//! Local undo and redo are independent of filter navigation. An edit can
//! append snapshots, but cannot replace earlier rows or execute a query.
use super::*;
use board_data::Dataset;
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::VecDeque;
use std::sync::LazyLock;
use visual::{Evaluated, script::Input};

// At most 24 × 64 KiB of source across both edit stacks. The independent
// filter history is carried forward once, never captured in an edit.
const STEPS: usize = 24;
// A standalone MCP client can retain an old tab ID across app restarts.
// The tab counter alone is unique only within one process.
static LAUNCH: LazyLock<u128> = LazyLock::new(|| {
    let mut nonce = [0; 16];
    if SystemRandom::new().fill(&mut nonce).is_ok() {
        u128::from_le_bytes(nonce)
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    }
});
const STALE: &str = "The dashboard changed. Inspect it again before editing.";
const REVIEW: &str = "Any connected MCP agent can inspect this tab’s layout, column names and types, displayed values and filters. Agents can edit the dashboard and run validated Luau without further approval. Treat every snapshot row as shared. Scripts can expose its values in card results, including rows revealed when filters change. Only you can save or refresh this board.";

pub(super) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(in crate::workspace) struct EditInputs {
    datasets: Vec<Input>,
    values: visual::controls::Values,
}

pub(in crate::workspace) fn evaluate_edit(
    source: &str,
    inputs: &EditInputs,
) -> Result<Evaluated, String> {
    if source.trim_start().starts_with('{') {
        let columns: Vec<_> = inputs
            .datasets
            .iter()
            .map(|s| s.data.columns.as_slice())
            .collect();
        visual::parse_columns(source, &columns).map(|spec| Evaluated {
            controls: vec![],
            invalid_number: false,
            spec,
            computed: vec![],
            errors: vec![],
        })
    } else {
        visual::evaluate_with_values(source, &inputs.datasets, inputs.values.clone())
    }
}

struct Step {
    // Only the control bindings are needed to determine which rows a
    // restored script should see. Never retain projected cards or a VM.
    ranges: Vec<visual::Filter>,
    name: String,
    source: String,
    bindings: Bindings,
}

// An append can only add a suffix to a fixed set of Arc-backed snapshots.
// Keep the suffix for redo. Keep prior SQL only at the step that dropped it
// by linking a snapshot without a compatible refresh query.
enum Bindings {
    Same,
    Trim {
        to: usize,
        restore: Option<Vec<Source>>,
    },
    Append {
        tail: Vec<Dataset>,
        detach: bool,
    },
}

impl Step {
    fn capture(canvas: &Canvas, after: &Board) -> Self {
        let before = &canvas.board;
        let ranges = canvas
            .sets
            .iter()
            .enumerate()
            .filter_map(|(dataset, s)| {
                s.range.as_ref().map(|r| visual::Filter {
                    dataset,
                    range: Some(r.column),
                    filter: None,
                })
            })
            .collect();
        Self {
            ranges,
            name: before.name.clone(),
            source: before.source.clone(),
            bindings: match before.extra.len().cmp(&after.extra.len()) {
                std::cmp::Ordering::Equal => Bindings::Same,
                std::cmp::Ordering::Less => Bindings::Trim {
                    to: before.extra.len(),
                    restore: if after.refresh.is_none() {
                        before.sources()
                    } else {
                        None
                    },
                },
                std::cmp::Ordering::Greater => Bindings::Append {
                    tail: before.extra[after.extra.len()..].to_vec(),
                    detach: before.refresh.is_none(),
                },
            },
        }
    }

    fn restore(&self, current: &Board) -> Board {
        let mut board = current.clone();
        board.source.clone_from(&self.source);
        board.name.clone_from(&self.name);
        match &self.bindings {
            Bindings::Same => {}
            Bindings::Trim { to, restore } => {
                board.extra.truncate(*to);
                if let Some(sources) = restore {
                    let mut links = sources.iter().cloned();
                    board.refresh = links.next();
                    for dataset in &mut board.extra {
                        dataset.refresh = links.next();
                    }
                }
            }
            Bindings::Append { tail, detach } => {
                board.extra.extend_from_slice(tail);
                if *detach {
                    board.refresh = None;
                    for dataset in &mut board.extra {
                        dataset.refresh = None;
                    }
                }
            }
        }
        board
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Edit,
    Undo,
    Redo,
}

#[derive(serde::Serialize)]
struct CardRef {
    index: usize,
    title: String,
}

#[derive(Default, serde::Serialize)]
pub(super) struct Changes {
    added: Vec<CardRef>,
    removed: Vec<CardRef>,
    changed: Vec<CardRef>,
}

impl Changes {
    fn between(before: &Canvas, after: &Canvas) -> Self {
        let old = &before.spec.cards;
        let new = &after.spec.cards;
        let entry = |index, card: &Card| CardRef {
            index,
            title: card.title.clone(),
        };
        let mut matched = vec![None; new.len()];
        let mut taken = vec![false; old.len()];
        // Layouts have no persistent card IDs. Reserve exact matches first
        // so inserting a duplicate title cannot hide a deletion or edit.
        for exact in [true, false] {
            for (i, card) in new.iter().enumerate() {
                if matched[i].is_some() {
                    continue;
                }
                if let Some(j) = old.iter().enumerate().position(|(j, prior)| {
                    !taken[j]
                        && if exact {
                            prior == card
                        } else {
                            prior.title == card.title
                        }
                }) {
                    matched[i] = Some(j);
                    taken[j] = true;
                }
            }
        }
        let mut changes = Self::default();
        for (i, card) in new.iter().enumerate() {
            let Some(j) = matched[i] else {
                changes.added.push(entry(i, card));
                continue;
            };
            let moved = matched
                .iter()
                .enumerate()
                .any(|(k, &prior)| prior.is_some_and(|n| (k < i) != (n < j)));
            // A script can keep every binding and replace a computed series.
            let different_data = || {
                let dataset = card.dataset;
                let data = &after.projection(dataset).data;
                // A failed refresh can still carry the previous layout but
                // have no computed rows. A repairing edit must remain possible.
                let prior = before
                    .sets
                    .get(dataset)
                    .or_else(|| before.program.computed.get(dataset - before.sets.len()));
                prior.is_none_or(|p| {
                    !Arc::ptr_eq(data, &p.data)
                        && (data.columns != p.data.columns || data.rows != p.data.rows)
                })
            };
            if moved
                || old[j] != *card
                || before.spec.tone != after.spec.tone && card.tone.is_none()
                || different_data()
            {
                changes.changed.push(entry(i, card));
            }
        }
        for (j, card) in old.iter().enumerate() {
            if !taken[j] {
                changes.removed.push(entry(j, card));
            }
        }
        changes
    }

    fn control(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let mut counts = vec![];
        let mut details = vec![];
        for (label, cards) in [
            ("added", &self.added),
            ("removed", &self.removed),
            ("changed", &self.changed),
        ] {
            if cards.is_empty() {
                continue;
            }
            counts.push(format!("{} {label}", cards.len()));
            details.extend(
                cards
                    .iter()
                    .map(|c| format!("{} · {} ({label})", c.index + 1, short(&c.title))),
            );
        }
        if counts.is_empty() {
            return line(crate::i18n::t("boards.edits.layout_edited"))
                .text_color(t.text_muted)
                .into_any_element();
        }
        choice_button(
            "board-changes",
            format!("{}  ▾", counts.join(" · ")),
            false,
            t,
            cx,
        )
        .debug_selector(|| "board-changes".into())
        .dropdown_menu(move |mut menu, _, _| {
            menu = menu
                .scrollable(true)
                .label(crate::i18n::t("boards.edits.last_edit"));
            for detail in &details {
                menu = menu.label(detail.clone());
            }
            menu
        })
        .into_any_element()
    }
}

pub(super) struct Edits {
    changes: Option<Changes>,
    share_changes: bool,
    id: u64,
    scope: Option<String>,
    // Weak identities cover only the inputs shared during this grant.
    // Undo and redo can revisit them without retaining their rows.
    approved: Vec<std::sync::Weak<db::QueryResult>>,
    review: Option<(String, u64)>,
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    pending: Option<(u64, gpui::Task<()>)>,
}

impl Default for Edits {
    fn default() -> Self {
        Self {
            changes: None,
            share_changes: false,
            id: next_id(),
            scope: None,
            approved: vec![],
            review: None,
            undo: VecDeque::new(),
            redo: Vec::new(),
            pending: None,
        }
    }
}

impl Edits {
    pub(super) fn shared_changes(&self) -> Option<&Changes> {
        self.changes.as_ref().filter(|_| self.share_changes)
    }

    fn remember(&mut self, change: Change, before: &Canvas, after: &Board) {
        if change == Change::Edit
            && before.board.source == after.source
            && before.board.extra.len() == after.extra.len()
        {
            return;
        }
        let inverse = Step::capture(before, after);
        match change {
            Change::Edit => self.redo.clear(),
            Change::Undo => {
                self.undo.pop_back();
                self.redo.push(inverse);
                return;
            }
            Change::Redo => {
                self.redo.pop();
            }
        }
        if self.undo.len() == STEPS {
            self.undo.pop_front();
        }
        self.undo.push_back(inverse);
    }

    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn forget_sql(&mut self) {
        // Saving without SQL must survive undoing a dataset append.
        for step in self.undo.iter_mut().chain(&mut self.redo) {
            match &mut step.bindings {
                Bindings::Same => {}
                Bindings::Trim { restore, .. } => *restore = None,
                Bindings::Append { tail, .. } => {
                    for dataset in tail {
                        dataset.refresh = None;
                    }
                }
            }
        }
    }
}

impl Canvas {
    fn edit_inputs(&self, board: &Board, restore: Option<&Step>) -> EditInputs {
        EditInputs {
            datasets: self.edit_datasets(board, restore),
            values: self.program.values(),
        }
    }

    fn edit_datasets(&self, board: &Board, restore: Option<&Step>) -> Vec<Input> {
        if restore.is_none() && board.extra.len() == self.board.extra.len() {
            return self.inputs();
        }
        // Include new datasets in the existing name-based links before the
        // script sees any rows. This temporary projection draws no cards.
        let mut spec = self.spec.clone();
        if let Some(step) = restore {
            spec.filter = None;
            spec.range = None;
            spec.filters.clone_from(&step.ranges);
        }
        let mut next = Self::from_spec(board.clone(), spec);
        next.inherit_filters(self);
        next.inputs()
    }

    fn edited(&self, mut board: Board, result: Evaluated, change: Change) -> Result<Self, String> {
        let Evaluated {
            controls,
            invalid_number,
            spec,
            computed,
            errors,
        } = result;
        if change == Change::Edit
            && let Some((i, Some(error))) = errors.iter().enumerate().find(|(_, e)| e.is_some())
        {
            return Err(crate::i18n::tf(
                "boards.edits.card",
                &[("i_1", &(i + 1)), ("error", &error)],
            ));
        }
        if change == Change::Edit && spec.title != self.spec.title {
            board.name.clone_from(&spec.title);
        }
        let mut next = Self::from_spec(board, spec);
        for (old, new) in self.sets.iter().zip(&next.sets) {
            if change == Change::Edit
                && let Some(range) = old.range.as_ref().filter(|r| r.active())
                && new.range.as_ref().is_none_or(|r| r.column != range.column)
            {
                return Err(
                    crate::i18n::t("boards.edits.keep_the_current_range_column_or_reset").into(),
                );
            }
        }
        next.program.controls = controls;
        next.inherit_filters(self);
        next.program.active = !next.board.source.trim_start().starts_with('{');
        next.program.invalid_number = invalid_number;
        next.project_evaluated(computed, errors);
        for (old, new) in self
            .sets
            .iter()
            .zip(&mut next.sets)
            .chain(self.program.computed.iter().zip(&mut next.program.computed))
        {
            new.page = old.page.min(new.rows.len().saturating_sub(1) / PAGE);
            new.column_page = old
                .column_page
                .min(new.data.columns.len().saturating_sub(1) / TABLE_COLUMNS);
        }
        Ok(next)
    }
}

impl Studio {
    pub(in crate::workspace) fn dashboard_id(&self) -> String {
        format!("dashboard-{:032x}-{}", *LAUNCH, self.edits.id)
    }

    pub(in crate::workspace) fn live_scope(&self) -> Option<&str> {
        self.edits.scope.as_deref()
    }

    pub(in crate::workspace) fn live_editing(&self) -> bool {
        self.edits.scope.is_some()
    }

    pub(in crate::workspace) fn live_revision(&self) -> Option<u64> {
        let canvas = self.canvas.as_ref()?;
        (self.live_editing()
            && self.page == Page::View
            && self.pending.is_none()
            && self.edits.pending.is_none()
            && !canvas.program.running())
        .then_some(canvas.revision)
    }

    pub(in crate::workspace) fn revoke_live_editing(&mut self) {
        if self.live_editing() || self.edits.review.is_some() {
            self.edits.scope = None;
            self.edits.approved.clear();
            self.edits.share_changes = false;
            self.invalidate_review();
        }
    }

    pub(super) fn invalidate_review(&mut self) {
        self.edits.review = None;
        self.page_id = Rc::new(());
        if let Some(canvas) = &mut self.canvas {
            canvas.revision = next_id();
        }
    }

    pub(in crate::workspace) fn live_inputs(
        &self,
        extra: Vec<Dataset>,
    ) -> Result<(u64, Board, EditInputs), String> {
        let revision = self.live_revision().ok_or(STALE)?;
        let canvas = self.canvas.as_ref().ok_or(STALE)?;
        let mut board = canvas.board.clone();
        if !extra.is_empty() {
            board.extra.extend(extra);
            board.validate_size()?;
            if board.sources().is_none() {
                board.refresh = None;
                for dataset in &mut board.extra {
                    dataset.refresh = None;
                }
            }
        }
        let inputs = canvas.edit_inputs(&board, None);
        Ok((revision, board, inputs))
    }

    pub(in crate::workspace) fn commit_live_edit(
        &mut self,
        expected: u64,
        board: Board,
        evaluated: Evaluated,
        cx: &mut Context<Workspace>,
    ) -> Result<u64, String> {
        self.commit_at_revision(expected, board, evaluated)?;
        self.mount_range(cx);
        cx.notify();
        self.live_revision().ok_or_else(|| STALE.into())
    }

    fn commit_at_revision(
        &mut self,
        expected: u64,
        board: Board,
        evaluated: Evaluated,
    ) -> Result<(), String> {
        if self.live_revision() != Some(expected) {
            return Err(STALE.into());
        }
        let canvas = self.canvas.as_ref().ok_or(STALE)?;
        if board.extra.len() < canvas.board.extra.len()
            || !canvas
                .board
                .datasets()
                .zip(board.datasets())
                .all(|(old, new)| Arc::ptr_eq(old, new))
        {
            return Err(STALE.into());
        }
        self.install_edit(Change::Edit, board, evaluated)?;
        self.remember_shared_inputs();
        Ok(())
    }

    fn remember_shared_inputs(&mut self) {
        self.edits.approved.retain(|w| w.strong_count() != 0);
        if let Some(canvas) = &self.canvas {
            for data in canvas.board.datasets() {
                if !self
                    .edits
                    .approved
                    .iter()
                    .any(|w| w.as_ptr() == Arc::as_ptr(data))
                {
                    self.edits.approved.push(Arc::downgrade(data));
                }
            }
        }
    }

    fn install_edit(
        &mut self,
        change: Change,
        board: Board,
        result: Evaluated,
    ) -> Result<(), String> {
        let current = self.canvas.as_ref().ok_or(STALE)?;
        let next = current.edited(board, result, change)?;
        // No mutation before every check has passed. A failed undo leaves
        // both navigation stacks and the displayed dashboard untouched.
        self.edits.changes = Some(Changes::between(current, &next));
        self.edits.share_changes = self.live_editing();
        let restored = self.live_editing()
            && change != Change::Edit
            && next.board.datasets().any(|data| {
                !current.board.datasets().any(|d| Arc::ptr_eq(d, data))
                    && !self
                        .edits
                        .approved
                        .iter()
                        .any(|w| w.as_ptr() == Arc::as_ptr(data))
            });
        self.edits.remember(change, current, &next.board);
        if restored {
            self.revoke_live_editing();
        }
        self.schedule = None;
        self.canvas = Some(next);
        self.feedback = None;
        self.editor = None;
        self.page = Page::View;
        self.invalidate_review();
        Ok(())
    }

    pub(super) fn apply_edit(&mut self, cx: &mut Context<Workspace>) -> Result<(), String> {
        let Some((canvas, editor)) = self.canvas.as_ref().zip(self.editor.as_ref()) else {
            return Ok(());
        };
        let mut board = canvas.board.clone();
        board.source = editor.read(cx).value().to_string();
        self.local_edit(Change::Edit, board, cx)
    }

    fn local_edit(
        &mut self,
        change: Change,
        board: Board,
        cx: &mut Context<Workspace>,
    ) -> Result<(), String> {
        let canvas = self.canvas.as_ref().ok_or(STALE)?;
        if self.edits.pending.is_some() || canvas.program.running() || self.pending.is_some() {
            return Err(crate::i18n::t(
                "boards.edits.wait_for_the_dashboard_to_finish_calculating",
            )
            .into());
        }
        let restore = match change {
            Change::Edit => None,
            Change::Undo => self.edits.undo.back(),
            Change::Redo => self.edits.redo.last(),
        };
        let inputs = canvas.edit_inputs(&board, restore);
        let revision = canvas.revision;
        let id = next_id();
        let worker = spawn_blocking(cx.background_executor(), move || {
            let result = evaluate_edit(&board.source, &inputs);
            (board, result)
        });
        let task = cx.spawn(async move |workspace, cx| {
            let (board, result) = worker.await;
            _ = workspace.update(cx, |w, cx| {
                let front = w
                    .board()
                    .is_some_and(|s| s.edits.pending.as_ref().is_some_and(|(job, _)| *job == id));
                let Some(studio) = w
                    .profiles
                    .iter_mut()
                    .flat_map(|p| &mut p.session.objects)
                    .find_map(|tab| match &mut tab.body {
                        ObjectBody::Board(studio)
                            if studio
                                .edits
                                .pending
                                .as_ref()
                                .is_some_and(|(job, _)| *job == id) =>
                        {
                            Some(studio)
                        }
                        _ => None,
                    })
                else {
                    return;
                };
                studio.edits.pending = None;
                let unchanged = studio
                    .canvas
                    .as_ref()
                    .is_some_and(|c| c.revision == revision)
                    && studio
                        .editor
                        .as_ref()
                        .is_none_or(|e| e.read(cx).value().as_str() == board.source.as_str());
                if unchanged {
                    match result.and_then(|evaluated| studio.install_edit(change, board, evaluated))
                    {
                        Ok(()) => {
                            studio.mount_range(cx);
                            if change == Change::Edit && front {
                                w.refocus_front();
                            }
                        }
                        Err(error) => studio.feedback = Some(Err(error)),
                    }
                }
                cx.notify();
            });
        });
        self.edits.pending = Some((id, task));
        Ok(())
    }

    pub(super) fn edit_controls(
        &self,
        available: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> Option<gpui::Div> {
        let canvas = self.canvas.as_ref()?;
        let revision = canvas.revision;
        let busy =
            self.pending.is_some() || canvas.program.running() || self.edits.pending.is_some();
        let active = self.live_editing();
        if self.page != Page::View && !active {
            return None;
        }
        let mut controls = strip()
            .gap(px(2.))
            .min_w_0()
            .max_w(gpui::relative(1.))
            .flex_wrap();
        if self.page == Page::View
            && (active || !self.edits.undo.is_empty() || !self.edits.redo.is_empty())
        {
            for (id, label, change, empty) in [
                (
                    "board-undo",
                    crate::i18n::t("boards.edits.undo"),
                    Change::Undo,
                    self.edits.undo.is_empty(),
                ),
                (
                    "board-redo",
                    crate::i18n::t("boards.edits.redo"),
                    Change::Redo,
                    self.edits.redo.is_empty(),
                ),
            ] {
                controls = controls.child(
                    self.action(
                        id,
                        label,
                        Tone::Quiet,
                        move |w, _, cx| {
                            let Some(studio) = w.board_mut() else { return };
                            let Some(canvas) =
                                studio.canvas.as_ref().filter(|c| c.revision == revision)
                            else {
                                return;
                            };
                            let step = if change == Change::Undo {
                                studio.edits.undo.back()
                            } else {
                                studio.edits.redo.last()
                            };
                            if let Some(step) = step {
                                let board = step.restore(&canvas.board);
                                if let Err(e) = studio.local_edit(change, board, cx) {
                                    studio.feedback = Some(Err(e));
                                }
                                cx.notify();
                            }
                        },
                        t,
                        cx,
                    )
                    .disabled(busy || empty)
                    .tooltip(if change == Change::Undo {
                        crate::i18n::t("boards.edits.undo_layout_edit")
                    } else {
                        crate::i18n::t("boards.edits.redo_layout_edit")
                    }),
                );
            }
            if let Some(changes) = &self.edits.changes {
                controls = controls.child(changes.control(t, cx));
            }
        } else if !available && !active {
            return None;
        }
        // A grant is always revocable, even when the selected database or
        // policy has changed and would block granting access now.
        if available || active {
            controls = controls.child(
                self.action(
                    "board-live-editing",
                    if active {
                        crate::i18n::t("boards.edits.live_editing_on")
                    } else {
                        crate::i18n::t("boards.edits.live_editing")
                    },
                    if active { Tone::Primary } else { Tone::Quiet },
                    move |w, _, cx| {
                        let scope = w.dashboard_access_scope();
                        let Some(studio) = w.board_mut() else { return };
                        if active {
                            studio.revoke_live_editing();
                        } else if let Some(scope) = scope
                            && studio
                                .canvas
                                .as_ref()
                                .is_some_and(|c| c.revision == revision)
                        {
                            studio.schedule = None;
                            studio.invalidate_review();
                            if let Some(canvas) = &studio.canvas {
                                studio.edits.review = Some((scope, canvas.revision));
                            }
                        }
                        cx.notify();
                    },
                    t,
                    cx,
                )
                .disabled(!active && busy)
                .tooltip(if active {
                    crate::i18n::t("boards.edits.stop_live_editing_for_this_tab")
                } else {
                    crate::i18n::t("boards.edits.review_access_for_connected_mcp_agents")
                }),
            );
        }
        Some(controls)
    }

    pub(super) fn live_disclosure(
        &self,
        available: bool,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> Option<gpui::Div> {
        let (_, expected) = self.edits.review.as_ref()?;
        if !available || self.page != Page::View || self.canvas.as_ref()?.revision != *expected {
            return None;
        }
        Some(
            panel(t)
                .debug_selector(|| "board-live-review".into())
                .min_w_0()
                .child(div().w_full().whitespace_normal().child(REVIEW))
                .child(
                    strip()
                        .flex_wrap()
                        .child(self.action(
                            "board-live-cancel",
                            crate::i18n::t("menu.cancel"),
                            Tone::Quiet,
                            |w, _, cx| {
                                if let Some(studio) = w.board_mut() {
                                    studio.invalidate_review();
                                    cx.notify();
                                }
                            },
                            t,
                            cx,
                        ))
                        .child(self.action(
                            "board-live-confirm",
                            crate::i18n::t("boards.edits.allow_for_this_tab"),
                            Tone::Primary,
                            |w, _, cx| {
                                let current = w.dashboard_access_scope();
                                if let Some(studio) = w.board_mut() {
                                    if let Some((scope, revision)) = studio.edits.review.take()
                                        && current.as_ref() == Some(&scope)
                                        && studio
                                            .canvas
                                            .as_ref()
                                            .is_some_and(|c| c.revision == revision)
                                        && studio.pending.is_none()
                                        && studio.edits.pending.is_none()
                                    {
                                        // Manual snapshots can be much larger than a tool receipt.
                                        // Never extend an agent's access by changing a local row limit.
                                        match studio.canvas.as_ref().unwrap().board.validate_size() {
                                            Ok(()) => {studio.edits.scope = Some(scope);studio.remember_shared_inputs();},
                                            Err(_) => studio.feedback = Some(Err(crate::i18n::t("boards.edits.this_result_exceeds_the_live_editing_budget").into())),
                                        }
                                    }
                                    studio.invalidate_review();
                                    cx.notify();
                                }
                            },
                            t,
                            cx,
                        )),
                ),
        )
    }
}

// A tab and its split preview have independent viewports. Retain them even
// while the source editor is on screen, and bridge small and large layouts.
#[derive(Clone, Default)]
pub(super) struct Viewport {
    scroll: gpui::ScrollHandle,
    list: Rc<std::cell::RefCell<Option<Rows>>>,
}

struct Rows {
    state: gpui::ListState,
    cards: Vec<std::ops::Range<usize>>,
}

impl Viewport {
    pub(super) fn eager(&self) -> gpui::ScrollHandle {
        if let Some(list) = self.list.borrow_mut().take() {
            self.scroll
                .set_offset(list.state.scroll_px_offset_for_scrollbar());
        }
        self.scroll.clone()
    }

    pub(super) fn list(&self, rows: &[std::ops::Range<usize>], changed: bool) -> gpui::ListState {
        let mut slot = self.list.borrow_mut();
        let list = slot.get_or_insert_with(|| {
            let state = gpui::ListState::new(rows.len(), gpui::ListAlignment::Top, px(24.));
            let offset = -self.scroll.offset().y;
            if offset > px(0.) {
                state.scroll_to(gpui::ListOffset {
                    item_ix: 0,
                    offset_in_item: offset,
                });
            }
            Rows {
                state,
                cards: rows.to_vec(),
            }
        });
        if list.cards != rows {
            let old = list.state.logical_scroll_top();
            let anchor = list.cards.get(old.item_ix).map_or(0, |r| r.start);
            list.state.reset(rows.len());
            if let Some(item_ix) = rows.iter().position(|r| r.contains(&anchor)) {
                list.state.scroll_to(gpui::ListOffset {
                    item_ix,
                    offset_in_item: old.offset_in_item,
                });
            } else {
                list.state.scroll_to_end();
            }
            rows.clone_into(&mut list.cards);
        } else if changed {
            list.state.remeasure();
        }
        list.state.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"{"title":"Readings","filter":"region","range":"day","cards":[{"title":"Details","kind":"table"}]}"#;

    fn studio() -> Studio {
        let mut data = db::result(
            &[
                "region", "day", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k",
            ],
            &[],
        );
        for day in 1..=20 {
            for region in ["North", "South"] {
                let day = day.to_string();
                let mut cells = [None; 13];
                cells[0] = Some(region);
                cells[1] = Some(&day);
                data.rows.push(db::Row::new(cells).unwrap());
            }
        }
        Studio::from_bounded(Arc::new(data), SOURCE.into(), None, vec![]).unwrap()
    }

    fn edit(studio: &mut Studio, source: &str, extra: Vec<Dataset>) -> Result<(), String> {
        let (expected, mut board, inputs) = studio.live_inputs(extra)?;
        board.source = source.to_string();
        let evaluated = evaluate_edit(source, &inputs)?;
        studio.commit_at_revision(expected, board, evaluated)
    }

    fn restore(studio: &mut Studio, change: Change) {
        let canvas = studio.canvas.as_ref().unwrap();
        let step = match change {
            Change::Undo => studio.edits.undo.back(),
            Change::Redo => studio.edits.redo.last(),
            Change::Edit => unreachable!(),
        }
        .unwrap();
        let board = step.restore(&canvas.board);
        let inputs = canvas.edit_inputs(&board, Some(step));
        let result = evaluate_edit(&board.source, &inputs).unwrap();
        studio.install_edit(change, board, result).unwrap();
    }

    #[test]
    fn redo_revokes_a_new_grant_when_restoring_previously_unshared_rows() {
        let mut s = studio();
        s.edits.scope = Some("scope".into());
        let extra = Dataset {
            data: Arc::new(db::result(&["x"], &[&[Some("2")]])),
            refresh: None,
        };
        edit(&mut s, SOURCE, vec![extra]).unwrap();
        restore(&mut s, Change::Undo);
        assert!(s.live_editing());
        s.revoke_live_editing();
        s.edits.scope = Some("new".into());
        s.remember_shared_inputs();
        restore(&mut s, Change::Redo);
        assert!(!s.live_editing());
    }

    #[test]
    fn edits_keep_compatible_controls_and_refuse_stale_revisions() {
        use visual::controls::Setting;
        let mut s = studio();
        s.edits.scope = Some("scope".into());
        let source = r#"local n=slider_control{id="n", label="Size", min=1, max=9, step=1, default=2}
            local b=toggle_control{id="on", label="On", default=true}
            local v=select_control{id="metric",label="Metric",options={"a","b"},default="a"}
            return dashboard{title=v..n,cards={data_table{title="Rows"}}}"#;
        edit(&mut s, source, vec![]).unwrap();
        let (revision, board, inputs) = s.live_inputs(vec![]).unwrap();
        let stale = evaluate_edit(source, &inputs).unwrap();
        let canvas = s.canvas.as_mut().unwrap();
        canvas.program.controls[0].value = Setting::Slider(7.);
        canvas.program.controls[1].value = Setting::Toggle(false);
        canvas.program.controls[2].value = Setting::Select("b".into());
        canvas.remember_filters();
        canvas.recompute();
        let result =
            visual::evaluate_with_values(source, &canvas.inputs(), canvas.program.values())
                .unwrap();
        canvas.program.dirty = false;
        canvas.accept(result).unwrap();
        assert!(s.commit_at_revision(revision, board, stale).is_err());
        let inspect = s.live_inspect();
        assert_eq!(inspect["controls"][0]["kind"], "slider");
        assert_eq!(inspect["controls"][0]["max"], 9.);
        assert_eq!(inspect["controls"][1]["value"], false);
        assert_eq!(inspect["controls"][2]["options"][1], "b");
        let edited = source
            .replace("Size", "Rows")
            .replace("id=\"on\"", "id=\"different\"")
            .replace("max=9", "max=5");
        edit(&mut s, &edited, vec![]).unwrap();
        assert_eq!(s.title(), "b2");
        assert_eq!(s.live_inspect()["controls"][1]["value"], true);
        let swapped = edited
            .replace("id=\"metric\"", "id=\"temp\"")
            .replace("id=\"different\"", "id=\"metric\"");
        edit(&mut s, &swapped, vec![]).unwrap();
        assert_eq!(s.title(), "a2");
        assert_eq!(s.live_inspect()["controls"][1]["value"], true);
        edit(&mut s, SOURCE, vec![]).unwrap();
        assert_eq!(s.live_inspect()["controls"], serde_json::json!([]));
    }

    #[test]
    fn live_edit_identifies_added_removed_and_changed_cards() {
        let mut s = studio();
        s.edits.scope = Some("scope".into());
        let source = r#"{"title":"Readings","cards":[{"title":"Details","kind":"table","span":5},{"title":"Count","kind":"kpi","aggregate":"count"}]}"#;
        edit(&mut s, source, vec![]).unwrap();
        let changes = &s.live_feedback()["changes"];
        assert_eq!(changes["changed"][0]["title"], "Details");
        assert_eq!(changes["added"][0]["title"], "Count");
        restore(&mut s, Change::Undo);
        assert_eq!(s.live_feedback()["changes"]["removed"][0]["title"], "Count");
        s.revoke_live_editing();
        s.edits.scope = Some("new".into());
        assert!(s.live_feedback().get("changes").is_none());
    }

    #[test]
    fn refresh_preserves_layout_undo_and_ranges_on_new_rows_without_sharing_them() {
        let mut s = studio();
        s.edits.scope = Some("scope".into());
        let original = s.title().to_owned();
        edit(&mut s, &SOURCE.replace(&original, "Updated"), vec![]).unwrap();
        let canvas = s.canvas.as_mut().unwrap();
        let range = canvas.sets[0].range.as_mut().unwrap();
        range.first = 2;
        range.last = 4;
        canvas.remember_filters();
        let mut data = (*canvas.board.data).clone();
        data.rows.drain(..2);
        let data = Arc::new(data);
        s.replace_rows(vec![data.clone()]).unwrap();
        assert!(!s.live_editing());
        let canvas = s.canvas.as_mut().unwrap();
        assert_eq!(
            canvas.sets[0].range.as_ref().unwrap().endpoints(),
            ("3", "5")
        );
        assert!(canvas.navigate(false));
        assert_eq!(canvas.sets[0].rows.len(), 38);
        assert!(canvas.navigate(true));
        restore(&mut s, Change::Undo);
        assert_eq!(s.title(), original);
        assert!(Arc::ptr_eq(&s.canvas.as_ref().unwrap().board.data, &data));
    }

    #[test]
    fn dashboard_identity_survives_edits_but_is_scoped_to_process_and_snapshot() {
        let mut s = studio();
        let id = s.dashboard_id();
        assert!(id.starts_with(&format!("dashboard-{:032x}-", *LAUNCH)));
        s.invalidate_review();
        assert_eq!(id, s.dashboard_id());
        s.edits = Edits::default();
        assert_ne!(id, s.dashboard_id());
    }

    #[test]
    fn edit_reflow_anchors_the_visible_card_and_preserves_its_scroll_offset() {
        let pane = Viewport::default();
        let wide = [0..2, 2..4, 4..6, 6..8];
        let thin: Vec<_> = (0..8).map(|i| i..i + 1).collect();
        pane.list(&wide, false).scroll_to(gpui::ListOffset {
            item_ix: 2,
            offset_in_item: px(37.),
        });
        let top = pane.list(&thin, true).logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (4, px(37.)));
        let top = pane.list(&thin, true).logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (4, px(37.)));
        let top = pane.list(&wide, true).logical_scroll_top();
        assert_eq!((top.item_ix, top.offset_in_item), (2, px(37.)));
    }

    #[test]
    fn stale_filters_pages_and_revoked_grants_never_replace_the_displayed_board() {
        let mut s = studio();
        assert!(s.live_inputs(vec![]).is_err());
        let mut other = studio();
        other.edits.scope = Some("database".into());
        assert_ne!(s.dashboard_id(), other.dashboard_id());
        s.edits.scope = Some("database".into());
        let (revision, board, inputs) = s.live_inputs(vec![]).unwrap();
        let result = || evaluate_edit(SOURCE, &inputs).unwrap();
        assert!(
            other
                .commit_at_revision(revision, board.clone(), result())
                .is_err()
        );
        s.canvas.as_mut().unwrap().select(Some(Selection {
            dataset: 0,
            column: 0,
            row: 0,
        }));
        assert!(
            s.commit_at_revision(revision, board.clone(), result())
                .is_err()
        );
        let filtered = s.live_revision().unwrap();
        s.page = Page::Edit;
        s.invalidate_review();
        assert!(s.live_revision().is_none());
        s.page = Page::View;
        assert!(
            s.commit_at_revision(filtered, board.clone(), result())
                .is_err()
        );
        let prior = s.live_revision().unwrap();
        s.revoke_live_editing();
        assert!(s.live_inputs(vec![]).is_err());
        s.edits.scope = Some("database".into());
        assert!(s.commit_at_revision(prior, board, result()).is_err());
        assert_eq!(s.title(), "Readings");
        assert!(s.edits.undo.is_empty());
    }

    #[test]
    fn live_appends_link_before_evaluation_and_undo_preserves_independent_filter_history() {
        let mut s = studio();
        let identity = s.dashboard_id();
        s.edits.scope = Some("database".into());
        let canvas = s.canvas.as_mut().unwrap();
        canvas.sets[0].range.as_mut().unwrap().last = 10;
        canvas.remember_filters();
        canvas.recompute();
        canvas.select(Some(Selection {
            dataset: 0,
            column: 0,
            row: 0,
        }));
        canvas.sets[0].page = 1;
        canvas.sets[0].column_page = 1;
        let extra = Dataset {
            data: Arc::new(db::result(
                &["day", "region"],
                &[
                    &[Some("9"), Some("South")],
                    &[Some("4"), Some("North")],
                    &[Some("18"), Some("North")],
                ],
            )),
            refresh: None,
        };
        let source = r#"return dashboard{title="Rows " .. #rows(0) .. " and " .. #rows(1),
            filter="region", range="day", cards={
                data_table{title="Monthly"}, kpi{title="Summary",dataset=1,aggregate="count"}
            }}"#;
        let revision = s.live_revision().unwrap();
        edit(&mut s, source, vec![extra.clone()]).unwrap();
        assert_ne!(s.live_revision(), Some(revision));
        assert_eq!(s.title(), "Rows 11 and 1");
        assert_eq!(s.canvas.as_ref().unwrap().sets[1].rows.as_ref(), [1]);
        restore(&mut s, Change::Undo);
        assert_eq!(s.title(), "Readings");
        assert_eq!(s.canvas.as_ref().unwrap().sets.len(), 1);
        restore(&mut s, Change::Redo);
        assert_eq!(s.title(), "Rows 11 and 1");
        assert_eq!(s.dashboard_id(), identity);
        let canvas = s.canvas.as_mut().unwrap();
        assert!(Arc::ptr_eq(&extra.data, &canvas.sets[1].data));
        assert_eq!((canvas.sets[0].page, canvas.sets[0].column_page), (1, 1));
        assert_eq!(
            canvas.sets[0].range.as_ref().unwrap().endpoints(),
            ("1", "11")
        );
        let navigate = |canvas: &mut Canvas, forward| {
            assert!(canvas.navigate(forward));
            assert!(canvas.program.dirty);
            let result = visual::evaluate(source, &canvas.inputs()).unwrap();
            canvas.program.dirty = false;
            canvas.accept(result).unwrap();
        };
        navigate(canvas, false);
        assert_eq!(canvas.sets[0].rows.len(), 22);
        assert_eq!(canvas.sets[1].rows.as_ref(), [0, 1]);
        navigate(canvas, false);
        assert_eq!(canvas.sets[1].rows.as_ref(), [0, 1, 2]);
        navigate(canvas, true);
        assert_eq!(canvas.sets[1].rows.as_ref(), [0, 1]);
    }

    #[test]
    fn undoing_an_append_keeps_linked_filters_and_skips_unlinked_history_steps() {
        let data = db::result(
            &["region", "day"],
            &[
                &[Some("NULL"), Some("1")],
                &[None, Some("2")],
                &[Some("North"), Some("3")],
            ],
        );
        let mut s = Studio::from_bounded(Arc::new(data), SOURCE.into(), None, vec![]).unwrap();
        s.edits.scope = Some("database".into());
        let extra = Dataset {
            data: Arc::new(db::result(
                &["day", "region", "day"],
                &[
                    &[Some("1"), Some("North"), Some("2")],
                    &[Some("1"), None, Some("3")],
                ],
            )),
            refresh: None,
        };
        edit(&mut s, SOURCE, vec![extra]).unwrap();
        let c = s.canvas.as_mut().unwrap();
        let key = |column, row| {
            Some(Selection {
                dataset: 1,
                column,
                row,
            })
        };
        c.select(key(1, 0));
        // Only the appended dataset is filtered by an ambiguous name.
        c.select(key(0, 0));
        c.select(key(1, 1));
        assert_eq!(c.sets[0].rows.as_ref(), [1]);
        assert!(c.navigate(false));
        assert_eq!(c.sets[0].rows.as_ref(), [2]);

        restore(&mut s, Change::Undo);
        let c = s.canvas.as_mut().unwrap();
        assert_eq!(c.sets[0].rows.as_ref(), [2]);
        assert!(c.navigate(false));
        assert_eq!(c.sets[0].rows.as_ref(), [0, 1, 2]);
        assert!(!c.can_navigate(false));
        assert!(c.navigate(true));
        assert_eq!(c.sets[0].rows.as_ref(), [2]);
        restore(&mut s, Change::Redo);
        let c = s.canvas.as_mut().unwrap();
        assert_eq!(c.sets[1].rows.as_ref(), [0]);
        assert!(c.navigate(true));
        assert_eq!(c.sets[0].rows.as_ref(), [1]);
        assert_eq!(c.sets[1].rows.as_ref(), [1]);
        assert!(!c.can_navigate(true));
    }

    #[test]
    fn undo_recovers_refresh_links_unless_the_user_removed_sql() {
        let mut s = studio();
        s.edits.scope = Some("database".into());
        let board = &mut s.canvas.as_mut().unwrap().board;
        let columns: Vec<_> = board.data.columns.iter().map(|c| &c.name).collect();
        let source: Source = serde_json::from_value(serde_json::json!({
            "target":"database", "sql":"SELECT 1", "columns": columns
        }))
        .unwrap();
        board.refresh = Some(source.clone());
        let mut extra = Dataset {
            data: board.data.clone(),
            refresh: Some(source),
        };
        edit(&mut s, SOURCE, vec![extra.clone()]).unwrap();
        extra.refresh = None;
        edit(&mut s, SOURCE, vec![extra]).unwrap();
        assert!(s.canvas.as_ref().unwrap().board.sources().is_none());
        restore(&mut s, Change::Undo);
        assert_eq!(s.canvas.as_ref().unwrap().board.sources().unwrap().len(), 2);
        restore(&mut s, Change::Redo);
        assert!(s.canvas.as_ref().unwrap().board.sources().is_none());
        s.edits.forget_sql();
        restore(&mut s, Change::Undo);
        restore(&mut s, Change::Undo);
        restore(&mut s, Change::Redo);
        let board = &s.canvas.as_ref().unwrap().board;
        assert!(board.refresh.is_none() && board.extra[0].refresh.is_none());
    }

    #[test]
    fn failed_layouts_leave_both_edit_stacks_intact_and_a_new_branch_discards_redo() {
        let mut s = studio();
        s.edits.scope = Some("database".into());
        for i in 1..=STEPS + 2 {
            edit(
                &mut s,
                &SOURCE.replace("Readings", &format!("Revision {i}")),
                vec![],
            )
            .unwrap();
        }
        assert_eq!(s.edits.undo.len(), STEPS);
        assert_eq!(s.edits.undo.front().unwrap().name, "Revision 2");
        restore(&mut s, Change::Undo);
        let revision = s.live_revision();
        let bad =
            r#"return dashboard{title="Bad",cards={kpi{title="Bad",aggregate="sum",y="missing"}}}"#;
        assert!(edit(&mut s, bad, vec![]).unwrap_err().contains("Card 1"));
        assert!(edit(&mut s, "return dashboard{", vec![]).is_err());
        assert_eq!(s.live_revision(), revision);
        assert_eq!(s.edits.redo.len(), 1);
        assert_eq!(s.edits.undo.len(), STEPS - 1);
        edit(&mut s, SOURCE, vec![]).unwrap();
        assert!(s.edits.redo.is_empty());
        assert_eq!(s.title(), "Readings");
    }

    #[test]
    fn editing_cannot_silently_expand_a_restricted_range() {
        let mut s = studio();
        s.edits.scope = Some("database".into());
        let c = s.canvas.as_mut().unwrap();
        c.sets[0].range.as_mut().unwrap().first = 5;
        c.remember_filters();
        c.recompute();
        let without = SOURCE.replace(r#""range":"day","#, "");
        assert!(edit(&mut s, &without, vec![]).is_err());
        assert!(s.edits.undo.is_empty());
        assert_eq!(s.visible_rows(), 30);
        assert!(
            s.live_inputs(vec![
                Dataset {
                    data: Arc::new(db::result(&["n"], &[])),
                    refresh: None
                };
                visual::MAX_DATASETS
            ])
            .is_err()
        );
    }
}
