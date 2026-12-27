//! A presence check only. Installation and sign-in stay in the user's terminal.

use super::*;
use gpui_component::clipboard::Clipboard;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    Unknown,
    Ready,
    Missing,
    StillMissing,
}

impl Availability {
    pub(super) fn missing(self) -> bool {
        matches!(self, Self::Missing | Self::StillMissing)
    }
}

impl Chat {
    pub(super) fn installed(&self) -> bool {
        self.availability == Availability::Ready && self.probe.is_none()
    }

    pub(super) fn check_installation(&mut self, cx: &mut Context<Workspace>) {
        if self.session.is_some() {
            return;
        }
        let adapter = self.adapter;
        let retry = self.availability.missing();
        if !retry {
            self.availability = Availability::Unknown;
        }
        // The test platform supplies local ACP channels and never needs the
        // developer's installed agents, even when switching providers.
        #[cfg(test)]
        let fixture = cx.try_global::<e2e::InstalledAgent>().map(|f| f.0);
        let check = spawn_blocking(cx.background_executor(), move || {
            #[cfg(test)]
            if let Some(installed) = fixture {
                return installed;
            }
            adapter.available()
        });
        // Replacing this task or dropping the chat cancels delivery, even
        // when the user switches away and back to the same provider.
        self.probe = Some(cx.spawn(async move |workspace, cx| {
            let installed = check.await;
            _ = workspace.update(cx, |w, cx| {
                let Some(chat) = &mut w.chat else { return };
                chat.probe = None;
                chat.availability = if installed {
                    if chat.error.is_some_and(|error| adapter.is_missing(error)) {
                        chat.error = Some("Agent found. Restore your question to try again.");
                    }
                    Availability::Ready
                } else if retry {
                    Availability::StillMissing
                } else {
                    Availability::Missing
                };
                cx.notify();
            });
        }));
    }

    pub(super) fn installation(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let agent = self.adapter;
        let guide = agent.guide;
        let checking = self.probe.is_some();
        let command = |id: &'static str, tip: &'static str, text: String| {
            let text = gpui::SharedString::from(text);
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.data_glass())
                .pl(px(layout::SPACE_SM))
                .pr(px(layout::SPACE_XS))
                .py(px(layout::SPACE_XS))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(fonts(cx).editor.clone())
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .whitespace_normal()
                        .child(text.clone()),
                )
                .child(
                    div()
                        .debug_selector(move || id.into())
                        .flex_shrink_0()
                        .child(
                            Clipboard::new(text.clone())
                                .value(text)
                                .accessibility_label(tip)
                                .tooltip(tip),
                        ),
                )
        };
        let step = |title: &'static str| {
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(layout::SPACE_XS))
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
        };
        let mut setup = div()
            .debug_selector(|| "agent-installation".into())
            .flex()
            .flex_col()
            .min_w_0()
            .pt(px(2. * layout::SPACE_LG))
            .gap(px(layout::SPACE_LG))
            .whitespace_normal()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_MD))
                    .child(Self::provider_mark(agent, t, layout::CONTROL_HEIGHT))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_size(px(layout::chrome(layout::TEXT_LG)))
                            .child(format!("Set up {}", agent.label())),
                    ),
            );
        if let Some(connector) = agent.connector {
            setup = setup
                .child(div().text_color(t.text_muted).child(format!(
                    "DBDelve needs a connector even if you already use {}. Run these commands in a terminal.",
                    agent.label()
                )))
                .child(step("Install the connector")
                    .child(command("copy-connector", "Copy connector install command", format!("npm install -g {connector}")))
                    .child(button("get-node", "Need npm? Get Node.js LTS ↗", Tone::Quiet, Control::Compact, t)
                        .on_click(|_, _, cx| cx.open_url("https://nodejs.org/en/download"))));
        } else {
            setup = setup
                .child(div().text_color(t.text_muted).child(format!(
                    "DBDelve couldn’t find the {} command-line app. Install it using the guide, then run the sign-in command in a terminal.",
                    agent.label()
                )))
                .child(button("agent-guide", "Installation guide ↗", Tone::Primary, Control::Standard, t)
                    .on_click(move |_, _, cx| cx.open_url(guide)));
        }
        setup
            .child(step(if agent.icon == icon::HARNESS_CODEX {
                "Sign in with ChatGPT"
            } else {
                "Sign in to your account"
            }).child(command("copy-sign-in", "Copy sign-in command", agent.sign_in_command.to_owned()))
                .child(div().text_color(t.text_muted)
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .child("Already signed in? Skip this step.")))
            .child(div().flex().flex_wrap().items_center().gap(px(layout::SPACE_SM))
                .child(button("check-agent", if checking { "Checking…" } else { "Check again" }, Tone::Primary, Control::Standard, t)
                    .debug_selector(|| "check-agent".into())
                    .tooltip("Look for the installed command without starting it")
                    .disabled(checking)
                    .on_click(cx.listener(|w, _, _, cx| {
                        if let Some(chat) = &mut w.chat && chat.availability.missing() && chat.probe.is_none() {
                            chat.check_installation(cx);
                            cx.notify();
                        }
                    })))
                .when(agent.connector.is_some(), |d| d.child(
                    button("agent-guide", "Setup guide ↗", Tone::Quiet, Control::Compact, t)
                        .on_click(move |_, _, cx| cx.open_url(guide)),
                )))
            .when(self.availability == Availability::StillMissing, |d| d.child(
                div().debug_selector(|| "agent-still-missing".into())
                    .text_color(t.text_muted)
                    .child(format!("Still can’t find “{}”. If you’ve installed it, quit DBDelve and reopen it from the same terminal.", agent.command_label())),
            ))
    }
}
