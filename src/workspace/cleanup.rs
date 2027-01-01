//! Remote cleanup notices are views of app-lifetime state, not the work's owner.
use super::*;
use crate::db::ssm::cleanup::{Manager, Outcome, Phase};
use gpui_component::Disableable;

#[derive(Default)]
pub(super) struct SharedCleanup(pub Manager);
impl gpui::Global for SharedCleanup {}

impl Workspace {
    #[cfg(test)]
    pub(super) fn cleanup_notices(&self) -> Vec<crate::db::ssm::CleanupResult> {
        self.cleanup
            .records()
            .into_iter()
            .filter(|r| !r.dismissed)
            .map(|r| r.result)
            .collect()
    }
    pub(crate) fn pending_cleanup_count(&self) -> usize {
        self.cleanup.pending_count()
    }
    pub(super) fn show_pending_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_keyboard(window, cx, |cleanup| cleanup.reopen());
    }
    pub(super) fn dismiss_cleanup_notice(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep_keyboard(window, cx, |cleanup| cleanup.dismiss(id));
    }
    /// A button never takes focus on mouse down, so a click leaves it in the
    /// form field being typed in; one Tab reached holds it, and unmounts with
    /// the button the change replaces.
    fn keep_keyboard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&Manager),
    ) {
        let held = self.cleanup_focus.contains_focused(window, cx);
        change(&self.cleanup);
        if held {
            self.hand_back_keyboard(window, cx);
        }
        cx.notify();
    }
    /// Redraws after the shared cleanup changed, which another window may
    /// have done: a record dismissed there unmounts the button this window's
    /// keyboard was on, and with nothing focused every binding is dead.
    pub(super) fn redraw_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cleanup_focus.contains_focused(window, cx) {
            // A frame runs its callbacks before it draws, so the button is
            // still there in this one; the next one sees what it drew.
            cx.on_next_frame(window, |_, window, cx| {
                cx.on_next_frame(window, |workspace, window, cx| {
                    if !workspace.focus.contains_focused(window, cx) {
                        workspace.hand_back_keyboard(window, cx);
                    }
                });
            });
        }
        cx.notify();
    }
    /// The form takes the keyboard back as it does from the palette, and
    /// without one the view in front does.
    fn hand_back_keyboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.form.as_mut() {
            Some(form) => form.needs_focus = Some(form.lead_field()),
            None => {
                self.focus.focus(window, cx);
                self.refocus_front();
            }
        }
        cx.notify();
    }
    pub(super) fn render_cleanup_notice(
        &self,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let notice = self.cleanup_notice(t, cx)?;
        Some(
            notice
                .track_focus(&self.cleanup_focus)
                // A click here keeps the keyboard where it was: its buttons
                // never take it on mouse down, and nor does the notice.
                .on_mouse_down(gpui::MouseButton::Left, |_, window, _| {
                    window.prevent_default()
                })
                // Under a dialog Tab steps through the dialog and these
                // buttons alike, and from here goes back into the dialog
                // rather than to the editor it covers.
                .when(self.dialog_in_front.get().is_some(), |notice| {
                    Self::dialog_steps(notice.key_context("Dialog"), cx)
                }),
        )
    }
    fn cleanup_notice(&self, t: Theme, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let records = self.cleanup.records();
        let pending = self.cleanup.pending_count();
        let Some(record) = records
            .iter()
            .filter(|r| !r.dismissed)
            .min_by_key(|r| r.phase == Phase::Confirmed)
        else {
            return (pending > 0).then(|| {
                div()
                    .flex()
                    .items_start()
                    .flex_shrink_0()
                    .px(px(layout::SPACE_MD))
                    .py(px(layout::SPACE_XS))
                    .child(
                        cleanup_button(
                            "cleanup-pending",
                            crate::i18n::tf(
                                "cleanup.pending_aws_cleanup",
                                &[("pending", &pending)],
                            ),
                            true,
                            t,
                        )
                        .debug_selector(|| "cleanup-pending".into())
                        .on_click(cx.listener(
                            |workspace, _, window, cx| workspace.show_pending_cleanup(window, cx),
                        )),
                    )
            });
        };
        let id = record.id;
        let result = &record.result;
        let profile = result.profile.as_deref().map_or_else(
            || crate::i18n::t("cleanup.profile_aws_cli_configuration").to_string(),
            |profile| crate::i18n::tf("cleanup.configured_profile", &[("profile", &profile)]),
        );
        let profile_selector = format!("cleanup-profile: {profile}");
        let region = result
            .region
            .as_deref()
            .unwrap_or(crate::i18n::t("cleanup.aws_cli_configuration"));
        let status = match result.outcome {
            Outcome::Confirmed => crate::i18n::t("cleanup.aws_session_termination_confirmed"),
            Outcome::AuthenticationRequired => {
                crate::i18n::t("cleanup.aws_sign_in_required_renew_your_cli")
            }
            Outcome::PermissionDenied => {
                crate::i18n::t("cleanup.permission_denied_check_ssm_terminatesession_access_then")
            }
            Outcome::Transient => {
                crate::i18n::t("cleanup.aws_session_termination_could_not_be_confirmed")
            }
            Outcome::MissingId => {
                crate::i18n::t("cleanup.session_id_unavailable_check_your_sessions_in")
            }
            // Unconfirmed, and any outcome a newer ssm-tunnel adds.
            _ => crate::i18n::t("cleanup.aws_session_termination_could_not_be_confirmed_2"),
        };
        let progress = match record.phase {
            Phase::Scheduled => crate::i18n::t("cleanup.retry_scheduled_local_tunnel_is_closed"),
            Phase::Running => crate::i18n::t("cleanup.retrying_cleanup_local_tunnel_is_closed"),
            Phase::Paused => crate::i18n::t("cleanup.automatic_retries_paused"),
            Phase::Exhausted => {
                crate::i18n::t("cleanup.automatic_retry_limit_reached_you_can_retry")
            }
            Phase::Stopped => crate::i18n::t("cleanup.retries_stopped_the_aws_session_may_still"),
            Phase::Confirmed => crate::i18n::t("cleanup.the_remote_session_is_closed"),
        };
        let busy = record.busy();
        let remaining = records
            .iter()
            .filter(|r| !r.dismissed)
            .count()
            .saturating_sub(1);
        Some(
            div()
                .flex_shrink_0()
                .w_full()
                .px(px(layout::SPACE_MD))
                .py(px(layout::SPACE_SM))
                .border_b_1()
                .border_color(t.border)
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(
                    div()
                        .debug_selector(|| "cleanup-status".into())
                        .child(status),
                )
                .child(
                    div()
                        .debug_selector(|| "cleanup-progress".into())
                        .child(progress),
                )
                .child(
                    div()
                        .debug_selector(move || profile_selector.clone())
                        .child(crate::i18n::tf(
                            "cleanup.region_account_and_effective_region_unverified",
                            &[("profile", &profile), ("region", &region)],
                        )),
                )
                .child(result.session.as_ref().map_or_else(
                    || crate::i18n::t("cleanup.session_id_unavailable").to_string(),
                    |id| crate::i18n::tf("cleanup.session_id", &[("id", &id)]),
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .children(result.session.clone().map(|session| {
                            cleanup_button(
                                ("cleanup-copy", id),
                                crate::i18n::t("cleanup.copy_session_id"),
                                true,
                                t,
                            )
                            .debug_selector(|| "cleanup-copy-0".into())
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    views::copy_to_clipboard(
                                        ClipboardItem::new_string(session.clone()),
                                        cx,
                                    )
                                },
                            ))
                        }))
                        .child(
                            cleanup_button(
                                ("cleanup-retry", id),
                                crate::i18n::t("cleanup.retry"),
                                record.can_retry,
                                t,
                            )
                            .debug_selector(|| "cleanup-retry".into())
                            .on_click(cx.listener(
                                move |workspace, _, _, cx| {
                                    workspace.cleanup.retry(id);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            cleanup_button(
                                ("cleanup-stop", id),
                                crate::i18n::t("cleanup.stop_retrying"),
                                busy,
                                t,
                            )
                            .debug_selector(|| "cleanup-stop".into())
                            .on_click(cx.listener(
                                move |workspace, _, _, cx| {
                                    workspace.cleanup.stop(id);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            cleanup_button(
                                ("cleanup-dismiss", id),
                                crate::i18n::t("cleanup.dismiss"),
                                true,
                                t,
                            )
                            .debug_selector(|| "cleanup-dismiss-0".into())
                            .on_click(cx.listener(
                                move |workspace, _, window, cx| {
                                    workspace.dismiss_cleanup_notice(id, window, cx)
                                },
                            )),
                        )
                        .when(remaining > 0, |row| {
                            row.child(crate::i18n::tf(
                                "cleanup.more",
                                &[("remaining", &remaining)],
                            ))
                        }),
                )
                .child(crate::i18n::t(
                    "cleanup.dismiss_hides_this_notice_pending_cleanup_stays",
                )),
        )
    }
}
/// `id` names the record too where the button acts on one: a press held while
/// the notice moves on to the next record is not that record's click.
fn cleanup_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    enabled: bool,
    t: Theme,
) -> gpui_component::button::Button {
    ui::button(
        id,
        label,
        if enabled { Tone::Primary } else { Tone::Quiet },
        Control::Compact,
        t,
    )
    .disabled(!enabled)
    .when(!enabled, |button| button.opacity(0.5))
    .border_1()
    .border_color(t.border)
    .bg(t.element_active)
    .rounded(px(layout::RADIUS_CONTROL))
}
