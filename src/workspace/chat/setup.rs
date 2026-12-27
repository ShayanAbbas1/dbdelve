//! Detect installed agents and ask the native CLIs for their sign-in status.
//! Discovery never submits a prompt, signs in or starts a conversation.

use super::*;

const CODEX: Adapter = Adapter::ALL[0];
const CLAUDE: Adapter = Adapter::ALL[1];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Probe {
    FirstOpen,
    Selected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    Unknown,
    Ready(acp::Source),
    SignIn,
    Missing,
    StillMissing,
}

impl Availability {
    pub(super) fn missing(self) -> bool {
        matches!(self, Self::Missing | Self::StillMissing)
    }
}

// Only the selected account stays in the chat. The picker retains short
// installation states, never another agent's account details.
struct Detection {
    adapter: Adapter,
    login: Option<Login>,
    acp: Option<acp::Source>,
}

impl Detection {
    fn priority(&self) -> u8 {
        match self.login {
            Some(Login::SignedIn { .. }) => 0,
            None if self.acp.is_some() && !matches!(self.adapter, CODEX | CLAUDE) => 1,
            None if self.acp.is_some() => 2,
            Some(Login::SignedOut | Login::Unknown) => 3,
            Some(Login::Other | Login::ApiKey) => 4,
            None => 5,
        }
    }

    fn status(&self) -> &'static str {
        match self.login {
            Some(Login::SignedIn { .. }) => "Signed in",
            Some(Login::SignedOut) => "Sign in required",
            Some(Login::ApiKey) => "API key · Confirmation required",
            Some(Login::Other | Login::Unknown) => "Check account",
            None if self.acp.is_some() => {
                if matches!(self.adapter, CODEX | CLAUDE) {
                    "Connector installed"
                } else {
                    "CLI installed"
                }
            }
            None => "Not installed",
        }
    }
}

impl Chat {
    pub(super) fn installed(&self) -> bool {
        matches!(self.availability, Availability::Ready(_)) && self.probe.is_none()
    }

    pub(super) fn probe_agent(&mut self, probe: Probe, cx: &mut Context<Workspace>) {
        if self.session.is_some() {
            return;
        }
        let retry = self.availability.missing();
        if !retry {
            self.availability = Availability::Unknown;
        }
        // Start the first-open checks in parallel. Later checks only touch
        // the selected agent, including when a panel or draft is reopened.
        let mut checks = Vec::new();
        for (index, adapter) in Adapter::ALL.into_iter().enumerate() {
            if probe != Probe::FirstOpen && adapter != self.adapter {
                continue;
            }
            #[cfg(test)]
            let fixture = cx.try_global::<e2e::InstalledAgents>().cloned();
            let check = spawn_blocking(cx.background_executor(), move || {
                #[cfg(test)]
                if let Some(fixture) = fixture {
                    let login = match adapter {
                        CODEX => fixture.codex,
                        CLAUDE => fixture.claude,
                        _ => None,
                    };
                    return Detection {
                        adapter,
                        login,
                        acp: fixture.acp[index].then_some(acp::Source::External),
                    };
                }
                let login = match adapter {
                    CODEX => acp::codex::codex(),
                    CLAUDE => acp::discovery::claude_code(),
                    _ => None,
                };
                let acp = if login.is_none() {
                    adapter.available()
                } else {
                    None
                };
                Detection {
                    adapter,
                    login,
                    acp,
                }
            });
            checks.push((index, check));
        }
        // Replacing a task cancels its delivery, even when the user switches
        // away and back to the same provider before a slow check completes.
        self.probe = Some(cx.spawn(async move |workspace, cx| {
            let mut detected = Vec::new();
            for (index, check) in checks {
                detected.push((index, check.await));
            }
            _ = workspace.update(cx, |w, cx| {
                let Some(chat) = &mut w.chat else { return };
                chat.probe = None;
                for (index, found) in &mut detected {
                    // Don't silently reroute a draft through a connector if
                    // the previously selected native CLI disappears.
                    if chat.adapter == found.adapter
                        && chat.login.is_some()
                        && found.login.is_none()
                    {
                        found.login = Some(Login::Unknown);
                    }
                    chat.provider_status[*index] = found.status();
                }
                // Resolve ties in catalog order. An API key stays blocked
                // until the user explicitly enables API billing for this chat.
                let Some((_, found)) = detected
                    .into_iter()
                    .min_by_key(|(_, agent)| agent.priority())
                else {
                    return;
                };
                if chat.adapter != found.adapter || chat.login != found.login {
                    chat.mcp = false;
                    chat.attachment = None;
                }
                chat.adapter = found.adapter;
                chat.login = found.login;
                chat.availability = match (chat.adapter, &chat.login, found.acp) {
                    (CODEX, Some(Login::SignedIn { .. }), _) => {
                        Availability::Ready(acp::Source::Codex)
                    }
                    (CLAUDE, Some(Login::SignedIn { .. }), _) => {
                        Availability::Ready(acp::Source::Claude)
                    }
                    (_, Some(_), _) => Availability::SignIn,
                    (_, None, Some(source)) => Availability::Ready(source),
                    _ if retry => Availability::StillMissing,
                    _ => Availability::Missing,
                };
                if chat.installed() && chat.error.is_some_and(|e| chat.adapter.is_missing(e)) {
                    chat.error = Some("Agent found. Restore your question to try again.");
                }
                cx.notify();
            });
        }));
    }

    pub(in crate::workspace) fn account_label(&self) -> Option<String> {
        if !self.installed() {
            return None;
        }
        match self.login.as_ref()? {
            Login::SignedIn {
                email: Some(email), ..
            } => Some(ui::visible(email).display),
            Login::SignedIn { .. } => Some(format!("Signed in to {}", self.adapter.label())),
            Login::ApiKey => Some("API key billing".into()),
            _ => None,
        }
    }

    pub(super) fn account_row(&self, t: Theme, cx: &Context<Workspace>) -> Option<gpui::Div> {
        let connector = self.availability == Availability::Ready(acp::Source::External)
            && matches!(self.adapter, CODEX | CLAUDE);
        let account = if connector {
            "ACP connector · Billing unverified".to_string()
        } else {
            self.account_label()?
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .px(px(layout::SPACE_SM))
                .child(
                    div()
                        .debug_selector(move || {
                            if connector {
                                "chat-connector"
                            } else {
                                "chat-account"
                            }
                            .into()
                        })
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(account),
                )
                .when(!connector && self.turns.is_empty(), |row| {
                    row.child(
                        icon_button(
                            "check-account",
                            icon::REFRESH,
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "check-account".into())
                        .tooltip("Check account again")
                        .accessibility_label("Check account again")
                        .on_click(cx.listener(Self::recheck_account)),
                    )
                }),
        )
    }

    fn recheck_account(
        w: &mut Workspace,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if let Some(chat) = w.chat.as_mut()
            && (chat.turns.is_empty() || chat.availability.missing())
            && chat.probe.is_none()
        {
            chat.probe_agent(Probe::Selected, cx);
            cx.notify();
        }
    }

    pub(super) fn sign_in(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let agent = self.adapter.label();
        let guide = self.adapter.guide;
        let missing = self.availability.missing();
        let (headline, help) = match self.login {
            None => (
                format!("Set up {agent}"),
                "Install the command-line app using its guide. If you need to sign in, run this command in a terminal.",
            ),
            Some(Login::ApiKey) => (
                format!("{agent} uses an API key"),
                "Messages will be billed to your API account. To use a different account, switch in the CLI and check again.",
            ),
            Some(Login::SignedOut) => (
                format!("Sign in to {agent}"),
                "Run the command in a terminal, then check again. Your draft stays here.",
            ),
            Some(Login::Other) => (
                format!("Check your {agent} account"),
                "This sign-in method is unsupported. Check your account in the CLI and try again.",
            ),
            _ => (
                format!("Couldn’t verify your {agent} account"),
                "Check your sign-in with the command below, then try again. A recent version of the CLI is required.",
            ),
        };
        let command = match (self.adapter, &self.login) {
            (CODEX, None | Some(Login::SignedOut)) => "codex login",
            (CODEX, _) => "codex login status",
            (CLAUDE, None | Some(Login::SignedOut)) => "claude auth login",
            (CLAUDE, _) => "claude auth status",
            _ => self.adapter.sign_in_command,
        };
        div()
            .debug_selector(move || if missing { "agent-installation" } else { "chat-sign-in" }.into())
            .flex()
            .flex_col()
            .pt(px(2. * layout::SPACE_LG))
            .gap(px(layout::SPACE_MD))
            .whitespace_normal()
            .child(div().font_weight(FontWeight::MEDIUM).child(headline))
            .child(div().text_color(t.text_muted).child(help))
            .when(missing, |panel| panel.child(
                button("agent-guide", "Installation guide ↗", Tone::Primary, Control::Standard, t)
                    .debug_selector(|| "agent-guide".into())
                    .on_click(move |_, _, cx| cx.open_url(guide)),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .child(div().min_w_0().flex_1().font_family(fonts(cx).editor.clone()).child(command))
                    .child(
                        icon_button("copy-sign-in", icon::COPY, Tone::Quiet, Control::Compact, t)
                            .debug_selector(|| "copy-sign-in".into())
                            .accessibility_label("Copy command")
                            .tooltip("Copy command")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(command.to_owned()))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(layout::SPACE_SM))
                    .when(self.login == Some(Login::ApiKey), |actions| {
                        actions.child(
                            button(
                                "use-api-key",
                                "Use API key billing",
                                Tone::Primary,
                                Control::Standard,
                                t,
                            )
                            .debug_selector(|| "use-api-key".into())
                            .on_click(cx.listener(|w, _, _, cx| {
                                if let Some(chat) = w.chat.as_mut()
                                    && chat.login == Some(Login::ApiKey)
                                    && chat.availability == Availability::SignIn
                                    && chat.turns.is_empty()
                                {
                                    chat.availability = Availability::Ready(match chat.adapter {
                                        CODEX => acp::Source::CodexApiKey,
                                        CLAUDE => acp::Source::ClaudeApiKey,
                                        _ => return,
                                    });
                                    cx.notify();
                                }
                            })),
                        )
                    })
                    .child(
                        button(
                            "check-agent",
                            if self.probe.is_some() { "Checking…" } else { "Check again" },
                            Tone::Quiet,
                            Control::Standard,
                            t,
                        )
                        .debug_selector(|| "check-agent".into())
                        .disabled(self.probe.is_some())
                        .on_click(cx.listener(Self::recheck_account)),
                    ),
            )
            .when(self.availability == Availability::StillMissing, |panel| panel.child(
                div().debug_selector(|| "agent-still-missing".into())
                    .text_color(t.text_muted)
                    .child(format!("Still can’t find {agent}. If you’ve installed it, quit DBDelve and reopen it from the same terminal.")),
            ))
    }
}
