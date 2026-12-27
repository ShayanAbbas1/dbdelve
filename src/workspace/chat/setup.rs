//! Checking for adapters never starts a process. Only Install runs npm,
//! and only Send starts a chat. Sign-in stays in the user's terminal.

use super::*;
use gpui_component::clipboard::Clipboard;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    Unknown,
    Ready(acp::Source),
    Installing,
    Failed(&'static str),
    Missing,
    StillMissing,
}

impl Availability {
    pub(super) fn missing(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::StillMissing | Self::Installing | Self::Failed(_)
        )
    }
}

impl Chat {
    pub(super) fn installed(&self) -> bool {
        matches!(self.availability, Availability::Ready(_)) && self.probe.is_none()
    }

    pub(super) fn check_installation(&mut self, cx: &mut Context<Workspace>) {
        self.probe_agent(false, cx);
    }

    fn probe_agent(&mut self, install: bool, cx: &mut Context<Workspace>) {
        if self.session.is_some() || self.availability == Availability::Installing {
            return;
        }
        let adapter = self.adapter;
        let retry = self.availability.missing();
        if install {
            self.availability = Availability::Installing;
        } else if !retry {
            self.availability = Availability::Unknown;
        }
        // The test platform supplies local ACP channels and never needs the
        // developer's installed agents, even when switching providers.
        #[cfg(test)]
        let fixture = cx.try_global::<e2e::InstalledAgent>().map(|f| f.0);
        let check = spawn_blocking(cx.background_executor(), move || {
            #[cfg(test)]
            if let Some(installed) = fixture {
                return Ok(if install {
                    Some(acp::Source::Managed)
                } else {
                    installed.then_some(acp::Source::External)
                });
            }
            if install {
                adapter.install().map(Some)
            } else {
                Ok(adapter.available())
            }
        });
        // Replacing this task or dropping the chat cancels delivery, even
        // when the user switches away and back to the same provider.
        self.probe = Some(cx.spawn(async move |workspace, cx| {
            let installed = check.await;
            _ = workspace.update(cx, |w, cx| {
                let Some(chat) = &mut w.chat else { return };
                chat.probe = None;
                chat.availability = match installed {
                    Ok(Some(source)) => {
                        if chat.error.is_some_and(|error| adapter.is_missing(error)) {
                            chat.error = Some("Agent found. Restore your question to try again.");
                        }
                        if install {
                            chat.setup = true;
                        }
                        Availability::Ready(source)
                    }
                    Ok(None) if retry => Availability::StillMissing,
                    Ok(None) => Availability::Missing,
                    Err(message) => Availability::Failed(message),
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
        if let Some(package) = agent.package() {
            setup = setup
                .child(div().text_color(t.text_muted).child(
                    "Download this connector and its dependencies with npm for DBDelve only. Requires Node.js 22 or newer. No global install or PATH changes."
                ))
                .child(div().text_size(px(layout::chrome(layout::TEXT_SM))).child(package))
                .child(div().flex().flex_wrap().items_center().gap(px(layout::SPACE_SM))
                    .child(button("install-connector", if self.availability == Availability::Installing {
                        "Installing…"
                    } else {
                        "Install for DBDelve"
                    }, Tone::Primary, Control::Standard, t)
                    .debug_selector(|| "install-connector".into())
                    .disabled(checking)
                    .on_click(cx.listener(move |w, _, _, cx| {
                        if w.chat_open && w.settings.ai_features
                            && let Some(chat) = &mut w.chat && chat.adapter == agent
                            && chat.availability.missing() && chat.probe.is_none()
                        {
                            chat.probe_agent(true, cx);
                            cx.notify();
                        }
                    })))
                    .child(button("get-node", "Get Node.js LTS ↗", Tone::Quiet, Control::Compact, t)
                        .on_click(|_, _, cx| cx.open_url("https://nodejs.org/en/download"))));
            if let Availability::Failed(message) = self.availability {
                setup = setup.child(div().text_color(t.danger).child(message));
            }
        } else {
            setup = setup
                .child(div().text_color(t.text_muted).child(format!(
                    "DBDelve couldn’t find the {} command-line app. Install it using the guide, then run the sign-in command in a terminal.",
                    agent.label()
                )))
                .child(button("agent-guide", "Installation guide ↗", Tone::Primary, Control::Standard, t)
                    .on_click(move |_, _, cx| cx.open_url(guide)))
            .child(step("Sign in to your account").child(command("copy-sign-in", "Copy sign-in command", agent.sign_in_command.to_owned()))
                .child(div().text_color(t.text_muted)
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .child("Already signed in? Skip this step.")));
        }
        setup
            .child(div().flex().flex_wrap().items_center().gap(px(layout::SPACE_SM))
                .child(button("check-agent", if checking && self.availability != Availability::Installing { "Checking…" } else { "Check again" }, Tone::Quiet, Control::Standard, t)
                    .debug_selector(|| "check-agent".into())
                    .tooltip("Look for the installed command without starting it")
                    .disabled(checking)
                    .on_click(cx.listener(|w, _, _, cx| {
                        if let Some(chat) = &mut w.chat && chat.availability.missing() && chat.probe.is_none() {
                            chat.check_installation(cx);
                            cx.notify();
                        }
                    })))
                .when(agent.package().is_some(), |d| d.child(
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
