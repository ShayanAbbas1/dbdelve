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
        if held || self.form.is_none() {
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
                            format!("Pending AWS cleanup ({pending})"),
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
            || "Profile: AWS CLI configuration".to_string(),
            |profile| format!("Configured profile: {profile}"),
        );
        let profile_selector = format!("cleanup-profile: {profile}");
        let region = result.region.as_deref().unwrap_or("AWS CLI configuration");
        let status = match result.outcome {
            Outcome::Confirmed => "AWS session termination confirmed.",
            Outcome::AuthenticationRequired => {
                "AWS sign-in required. Renew your CLI credentials, then retry cleanup."
            }
            Outcome::PermissionDenied => {
                "Permission denied. Check ssm:TerminateSession access, then retry cleanup."
            }
            Outcome::Transient => {
                "AWS session termination could not be confirmed due to a network or temporary service failure."
            }
            Outcome::MissingId => {
                "Session ID unavailable. Check your sessions in AWS; automatic cleanup is not possible."
            }
            // Unconfirmed, and any outcome a newer ssm-tunnel adds.
            _ => {
                "AWS session termination could not be confirmed. Check your CLI configuration or the session in AWS."
            }
        };
        let progress = match record.phase {
            Phase::Scheduled => "Retry scheduled. Local tunnel is closed.",
            Phase::Running => "Retrying cleanup… Local tunnel is closed.",
            Phase::Paused => "Automatic retries paused.",
            Phase::Exhausted => "Automatic retry limit reached. You can retry when ready.",
            Phase::Stopped => "Retries stopped. The AWS session may still be active.",
            Phase::Confirmed => "The remote session is closed.",
        };
        let busy = record.busy();
        let remaining = records
            .iter()
            .filter(|r| !r.dismissed)
            .count()
            .saturating_sub(1);
        Some(div().flex_shrink_0().w_full().px(px(layout::SPACE_MD)).py(px(layout::SPACE_SM))
            .border_b_1().border_color(t.border).flex().flex_col().gap(px(layout::SPACE_XS))
            .text_size(px(layout::chrome(layout::TEXT_SM))).text_color(t.text_muted)
            .child(div().debug_selector(|| "cleanup-status".into()).child(status))
            .child(div().debug_selector(|| "cleanup-progress".into()).child(progress))
            .child(div().debug_selector(move || profile_selector.clone()).child(format!("{profile} · Region: {region} (account and effective region unverified)")))
            .child(result.session.as_ref().map_or_else(|| "Session ID unavailable".to_string(), |id| format!("Session ID: {id}")))
            .child(div().flex().flex_wrap().items_center().gap(px(layout::SPACE_SM))
                .children(result.session.clone().map(|session| cleanup_button(("cleanup-copy", id), "Copy session ID", true, t)
                    .debug_selector(|| "cleanup-copy-0".into())
                    .on_click(cx.listener(move |_, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(session.clone()))))))
                .child(cleanup_button(("cleanup-retry", id), "Retry", record.can_retry, t)
                    .debug_selector(|| "cleanup-retry".into())
                    .on_click(cx.listener(move |workspace, _, _, cx| { workspace.cleanup.retry(id); cx.notify(); })))
                .child(cleanup_button(("cleanup-stop", id), "Stop retrying", busy, t)
                    .debug_selector(|| "cleanup-stop".into())
                    .on_click(cx.listener(move |workspace, _, _, cx| { workspace.cleanup.stop(id); cx.notify(); })))
                .child(cleanup_button(("cleanup-dismiss", id), "Dismiss", true, t)
                    .debug_selector(|| "cleanup-dismiss-0".into())
                    .on_click(cx.listener(move |workspace, _, window, cx| workspace.dismiss_cleanup_notice(id, window, cx))))
                .when(remaining > 0, |row| row.child(format!("{remaining} more"))))
            .child("Dismiss hides this notice; pending cleanup stays available while DBDelve is open."))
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
