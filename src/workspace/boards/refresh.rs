//! Only a confirmed SQL review can start a schedule. The tab owns the
//! one-shot timer, never the serializable board or a script.
use super::*;
use crate::result_grid::ResultScope;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Interval(u64, &'static str);

const INTERVALS: [Interval; 5] = [
    Interval(10, "intervals.10_seconds"),
    Interval(30, "intervals.30_seconds"),
    Interval(60, "intervals.1_minute"),
    Interval(300, "intervals.5_minutes"),
    Interval(900, "intervals.15_minutes"),
];

pub(super) struct Schedule {
    interval: Interval,
    row_limit: Option<usize>,
    scope: ResultScope,
    sources: Vec<Source>,
    token: u64,
    task: Option<gpui::Task<()>>,
}

impl Schedule {
    fn arm(&mut self, cx: &mut Context<Workspace>) {
        let token = edits::next_id();
        self.token = token;
        let delay = Duration::from_secs(self.interval.0);
        self.task = Some(cx.spawn(async move |workspace, cx| {
            cx.background_executor().timer(delay).await;
            _ = workspace.update(cx, |w, cx| w.board_tick(token, cx));
        }));
    }
}

pub(super) struct Pending {
    pub(super) revision: u64,
    pub(super) cancel: CancelToken,
    pub(super) staged: Option<Canvas>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Closing the tab must interrupt even a query that has yielded no rows.
        self.cancel.ask();
    }
}

impl Studio {
    pub(crate) fn row_limit_target(&self) -> Option<(LimitTarget, Option<usize>)> {
        let canvas = self.canvas.as_ref()?;
        (canvas.board.refresh.is_some()
            && matches!(self.page, Page::View | Page::Refresh(_))
            && self.pending.is_none()
            && !self.edits.pending()
            && !canvas.program.running())
        .then_some((LimitTarget::Board(canvas.revision), canvas.board.row_limit))
    }

    pub(super) fn limit_control(
        &self,
        editing: Option<&(LimitTarget, Entity<InputState>)>,
        t: Theme,
    ) -> Option<AnyElement> {
        // Keep the toolbar the same width during a filter run. The disabled
        // trigger has no menu and the action target stays unavailable.
        if let Some(canvas) = &self.canvas
            && canvas.program.running()
            && canvas.board.refresh.is_some()
            && self.page == Page::View
        {
            return Some(
                div()
                    .child(
                        crate::views::row_limit_button(
                            "board-limit-pending".into(),
                            canvas.board.row_limit,
                            t,
                        )
                        .disabled(true),
                    )
                    .into_any_element(),
            );
        }
        let (target, rows) = self.row_limit_target()?;
        let input = editing
            .filter(|(owner, _)| *owner == target)
            .map(|(_, input)| input);
        Some(
            div()
                .debug_selector(|| "board-row-limit".into())
                .child(crate::views::row_limit_menu(target, rows, input, t))
                .into_any_element(),
        )
    }

    pub(super) fn after_refresh(&mut self, cx: &mut Context<Workspace>) {
        let Some(schedule) = &mut self.schedule else {
            return;
        };
        if let Some(Err(error)) = &mut self.feedback {
            *error = crate::i18n::tf("boards.refresh.auto_refresh_stopped", &[("error", &error)]);
            self.schedule = None;
        } else {
            schedule.arm(cx);
        }
    }

    pub(super) fn repeat_menu(
        &self,
        interval: Option<Interval>,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> AnyElement {
        let label = |i: Option<Interval>| {
            i.map_or_else(
                || crate::i18n::t("boards.refresh.run_once").to_string(),
                |i| crate::i18n::tf("boards.refresh.every", &[("i_1", &crate::i18n::t(i.1))]),
            )
        };
        let workspace = cx.weak_entity();
        let page = self.page_id.clone();
        button(
            "board-interval",
            label(interval),
            Tone::Quiet,
            Control::Standard,
            t,
        )
        .debug_selector(|| "board-interval".into())
        .child(icon(icon::CHEVRON_DOWN).size(px(14.)))
        .dropdown_menu(move |mut menu, _, _| {
            for choice in std::iter::once(None).chain(INTERVALS.map(Some)) {
                let workspace = workspace.clone();
                let page = page.clone();
                menu = menu.item(
                    PopupMenuItem::new(label(choice))
                        .checked(interval == choice)
                        .on_click(move |_, _, cx| {
                            _ = workspace.update(cx, |w, cx| {
                                if let Some(studio) = w.board_mut()
                                    && Rc::ptr_eq(&studio.page_id, &page)
                                    && studio.page == Page::Refresh(interval)
                                {
                                    studio.page = Page::Refresh(choice);
                                    studio.invalidate_review();
                                    cx.notify();
                                }
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element()
    }

    pub(super) fn stop_button(&self, t: Theme, cx: &Context<Workspace>) -> Option<AnyElement> {
        let schedule = self.schedule.as_ref()?;
        Some(
            self.action(
                "board-stop-refresh",
                crate::i18n::tf(
                    "boards.refresh.stop_every",
                    &[("schedule_interval_1", &crate::i18n::t(schedule.interval.1))],
                ),
                Tone::Quiet,
                |w, _, cx| {
                    if let Some(studio) = w.board_mut() {
                        studio.schedule = None;
                        cx.notify();
                    }
                },
                t,
                cx,
            )
            .tooltip(crate::i18n::t(
                "boards.refresh.stop_auto_refresh_all_queries_in_the",
            ))
            .into_any_element(),
        )
    }
}

impl Workspace {
    pub(in crate::workspace) fn set_board_limit(
        &mut self,
        action: &crate::actions::SetBoardLimit,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.choose_board_limit(action.revision, action.rows, cx);
    }

    pub(in crate::workspace) fn choose_board_limit(
        &mut self,
        revision: u64,
        rows: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(studio) = self.board_mut() else {
            return;
        };
        let Some((LimitTarget::Board(id), current)) = studio.row_limit_target() else {
            return;
        };
        if revision != id
            || rows == current
            || rows.is_some_and(|n| !(1..=explorer::MAX_ROW_LIMIT).contains(&n))
        {
            return;
        }
        studio.schedule = None;
        studio.canvas.as_mut().unwrap().board.row_limit = rows;
        studio.invalidate_review();
        studio.feedback = (studio.page == Page::View).then(|| {
            Ok(crate::i18n::t("boards.refresh.row_limit_changed_refresh_to_apply_it").into())
        });
        cx.notify();
    }

    pub(super) fn start_board_refresh(&mut self, cx: &mut Context<Self>) {
        let scope = self.profile().and_then(board_data::grid_scope);
        let Some(studio) = self.board_mut().filter(|s| s.pending.is_none()) else {
            return;
        };
        let Page::Refresh(interval) = studio.page else {
            return;
        };
        let Some(sources) = studio.canvas.as_ref().and_then(|c| c.board.sources()) else {
            return;
        };
        let row_limit = studio.canvas.as_ref().unwrap().board.row_limit;
        if let Some(interval) = interval {
            let Some(scope) = scope else {
                studio.feedback = Some(Err(crate::i18n::t(
                    "boards.refresh.wait_for_the_connection_to_confirm_the",
                )
                .into()));
                cx.notify();
                return;
            };
            studio.schedule = Some(Schedule {
                interval,
                row_limit,
                scope,
                sources: sources.clone(),
                token: 0,
                task: None,
            });
        }
        studio.editor = None;
        studio.queries.clear();
        studio.page = Page::View;
        self.refocus_front();
        self.run_board_reads(sources, cx);
    }

    fn run_board_reads(&mut self, sources: Vec<Source>, cx: &mut Context<Self>) {
        let Some(studio) = self.board_mut() else {
            return;
        };
        let revision = edits::next_id();
        studio.invalidate_review();
        let Some(canvas) = &studio.canvas else { return };
        let limit = canvas.board.row_limit;
        let cancel = CancelToken::alongside();
        studio.pending = Some(Pending {
            revision,
            cancel: cancel.clone(),
            staged: None,
        });
        studio.feedback = None;
        cx.notify();
        self.refresh_board(sources, revision, limit, cancel, cx);
    }

    fn board_tick(&mut self, token: u64, cx: &mut Context<Self>) {
        let active = self
            .board()
            .is_some_and(|s| s.schedule.as_ref().is_some_and(|r| r.token == token));
        // Never bring a tab to the front or run SQL while it is hidden.
        // Missing a round doesn't accumulate work for the next one.
        let editing_limit = self.custom_limit.as_ref().is_some_and(|(target, _)| {
            matches!(target, LimitTarget::Board(_))
                && self
                    .board()
                    .and_then(Studio::row_limit_target)
                    .is_some_and(|(current, _)| current == *target)
        });
        if !active
            || editing_limit
            || self.board_leave.is_some()
            || self.profile().is_some_and(|p| p.has_pending_prompt())
        {
            for tab in self
                .profiles
                .iter_mut()
                .flat_map(|p| &mut p.session.objects)
            {
                if let ObjectBody::Board(studio) = &mut tab.body
                    && let Some(schedule) = &mut studio.schedule
                    && schedule.token == token
                {
                    schedule.arm(cx);
                    break;
                }
            }
            return;
        }
        let scope = self.profile().and_then(board_data::grid_scope);
        let Some(studio) = self.board_mut() else {
            return;
        };
        let Some(schedule) = &mut studio.schedule else {
            return;
        };
        let Some(canvas) = &studio.canvas else { return };
        if studio.page != Page::View
            || studio.edits.pending()
            || studio.pending.is_some()
            || canvas.program.running()
            || canvas.program.dragging
            || canvas
                .sets
                .iter()
                .any(|set| set.range.as_ref().is_some_and(|r| r.dragging))
        {
            schedule.arm(cx);
            return;
        }
        if scope.as_ref() != Some(&schedule.scope)
            || canvas.board.row_limit != schedule.row_limit
            || canvas.board.sources().as_ref() != Some(&schedule.sources)
            || !canvas.program.ready()
        {
            studio.schedule = None;
            studio.feedback = Some(Err(crate::i18n::t(
                "boards.refresh.auto_refresh_stopped_review_the_connection_and",
            )
            .into()));
            cx.notify();
            return;
        }
        let sources = schedule.sources.clone();
        self.run_board_reads(sources, cx);
    }
}
