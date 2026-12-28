//! Only a confirmed SQL review can start a schedule. The tab owns the
//! one-shot timer, never the serializable board or a script.
use super::*;
use crate::result_grid::ResultScope;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Interval(u64, &'static str);

const INTERVALS: [Interval; 5] = [
    Interval(10, "10 seconds"),
    Interval(30, "30 seconds"),
    Interval(60, "1 minute"),
    Interval(300, "5 minutes"),
    Interval(900, "15 minutes"),
];

pub(super) struct Schedule {
    interval: Interval,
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

impl Studio {
    pub(super) fn after_refresh(&mut self, cx: &mut Context<Workspace>) {
        let Some(schedule) = &mut self.schedule else {
            return;
        };
        if let Some(Err(error)) = &mut self.feedback {
            *error = format!("Auto-refresh stopped · {error}");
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
            i.map_or_else(|| "Run once".to_string(), |i| format!("Every {}", i.1))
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
                format!("Stop · Every {}", schedule.interval.1),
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
            .tooltip("Stop auto-refresh. All queries in the current refresh can finish.")
            .into_any_element(),
        )
    }
}

impl Workspace {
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
        if let Some(interval) = interval {
            let Some(scope) = scope else {
                studio.feedback = Some(Err(
                    "Wait for the connection to confirm the database and schema.".into(),
                ));
                cx.notify();
                return;
            };
            studio.schedule = Some(Schedule {
                interval,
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
        studio.pending = Some(revision);
        studio.feedback = None;
        cx.notify();
        self.refresh_board(sources, revision, cx);
    }

    fn board_tick(&mut self, token: u64, cx: &mut Context<Self>) {
        let active = self
            .board()
            .is_some_and(|s| s.schedule.as_ref().is_some_and(|r| r.token == token));
        // Never bring a tab to the front or run SQL while it is hidden.
        // Missing a round doesn't accumulate work for the next one.
        if !active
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
            || canvas.board.sources().as_ref() != Some(&schedule.sources)
            || !canvas.program.ready()
        {
            studio.schedule = None;
            studio.feedback = Some(Err(
                "Auto-refresh stopped. Review the connection and queries again.".into(),
            ));
            cx.notify();
            return;
        }
        let sources = schedule.sources.clone();
        self.run_board_reads(sources, cx);
    }
}
