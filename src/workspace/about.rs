//! Help > About: which build this is, a way to ask whether it is the newest,
//! and its release notes.

use super::*;
use crate::actions::{About, CheckForUpdates};
use crate::channel::{self, Channel};
use crate::ui::{Status, icon_label_button};

#[derive(Default)]
pub(crate) struct AboutDialog {
    /// What a Check for Updates found while the dialog was up.
    pub(crate) answer: Option<(Status, String)>,
    /// The version has gone to the clipboard from here.
    copied: bool,
}

/// This build's release page; a nightly's, the list it is on.
fn release_notes() -> String {
    match Channel::current() {
        Channel::Stable => format!(
            "https://github.com/{}/releases/tag/v{}",
            update::REPOSITORY,
            channel::VERSION
        ),
        Channel::Nightly => format!("https://github.com/{}/releases", update::REPOSITORY),
    }
}

impl Workspace {
    pub(crate) fn show_about(&mut self, _: &About, _: &mut Window, cx: &mut Context<Self>) {
        self.about = Some(AboutDialog::default());
        cx.notify();
    }

    pub(crate) fn close_about(&mut self, cx: &mut Context<Self>) -> bool {
        if self.about.take().is_none() {
            return false;
        }
        self.refocus_front();
        cx.notify();
        true
    }

    /// The dialog's button `choice`, counted from the right; the copy beside
    /// the version, above them, is the last.
    pub(crate) fn answer_about(
        &mut self,
        choice: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match choice {
            0 => _ = self.close_about(cx),
            1 => self.check_now(&CheckForUpdates, window, cx),
            2 => cx.open_url(&release_notes()),
            _ => self.copy_version(cx),
        }
    }

    /// The name with the version, as a bug report wants them.
    fn copy_version(&mut self, cx: &mut Context<Self>) {
        let name = Channel::current().display_name();
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "{name} {}",
            channel::VERSION
        )));
        if let Some(about) = &mut self.about {
            about.copied = true;
        }
        cx.notify();
    }

    pub(crate) fn render_about(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let about = self.about.as_ref()?;
        let t = popup_theme(cx);
        let name = Channel::current().display_name();
        let checking = self.manual_check.is_some();
        let small = px(layout::chrome(layout::TEXT_SM));
        let said = |status: Status, message: String| {
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .child(ui::status_dot(t, status))
                .child(
                    div()
                        .text_color(match status {
                            Status::Failed => t.danger,
                            _ => t.text_muted,
                        })
                        .child(message),
                )
                .into_any_element()
        };
        let answer = match (&about.answer, &self.update) {
            _ if checking => Some(said(
                Status::Connecting,
                crate::i18n::t("about.checking_for_updates").into(),
            )),
            (Some((status, message)), _) => Some(said(*status, message.clone())),
            (None, Some(update)) => Some(said(Status::Idle, update_label(update))),
            (None, None) => None,
        };
        let answered = |choice: usize| {
            cx.listener(move |workspace: &mut Self, _: &ClickEvent, window, cx| {
                workspace.answer_about(choice, window, cx);
            })
        };
        let notes = self.choice(
            "about",
            2,
            icon_label_button(
                "about-release-notes",
                icon::LINK,
                crate::i18n::t("about.release_notes"),
                Tone::Quiet,
                Control::Standard,
                t,
            )
            .on_click(answered(2)),
            t,
        );
        let check = self.choice(
            "about",
            1,
            button(
                "about-check-for-updates",
                crate::i18n::t("settings.row.check_for_updates.title"),
                Tone::Quiet,
                Control::Standard,
                t,
            )
            .disabled(checking)
            .on_click(answered(1)),
            t,
        );
        let close = self.choice(
            "about",
            0,
            button(
                "about-close",
                crate::i18n::t("palette.close"),
                Tone::Primary,
                Control::Standard,
                t,
            )
            .on_click(answered(0)),
            t,
        );
        let card = dialog(t)
            .child(
                div()
                    .pt(px(layout::SPACE_SM))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .text_size(small)
                    .child(
                        gpui::img(crate::icons::BRAND)
                            .size(px(layout::WELCOME_MARK_SIZE))
                            .mb(px(layout::SPACE_SM)),
                    )
                    .child(
                        div()
                            .text_size(px(layout::chrome(layout::WELCOME_TITLE_SIZE)))
                            .line_height(px(layout::chrome(layout::WELCOME_TITLE_LINE)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text)
                            .child(name),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(layout::SPACE_XS))
                            .child(div().text_color(t.text_muted).child(crate::i18n::tf(
                                "about.version",
                                &[("channel_version", &(channel::VERSION))],
                            )))
                            .child(
                                self.choice(
                                    "about",
                                    3,
                                    icon_button(
                                        "about-copy-version",
                                        if about.copied {
                                            icon::CHECK
                                        } else {
                                            icon::COPY
                                        },
                                        Tone::Quiet,
                                        Control::Inline,
                                        t,
                                    )
                                    .tooltip(if about.copied {
                                        crate::i18n::t("about.copied")
                                    } else {
                                        crate::i18n::t("about.copy_version")
                                    })
                                    .on_click(answered(3)),
                                    t,
                                ),
                            ),
                    )
                    .child(
                        // Held open while empty, so an answer arriving does
                        // not push the buttons down under the pointer.
                        div()
                            .h(px(layout::chrome(layout::CONTROL_HEIGHT_INLINE)))
                            .flex()
                            .items_center()
                            .children(answer),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(layout::SPACE_SM))
                    .child(div().flex_1().flex().child(notes))
                    .child(check)
                    .child(close),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }
}
