//! Detect installed agents and ask the native CLIs for their sign-in status.
//! Discovery never submits a prompt, signs in or starts a conversation.

use super::*;

const CODEX: Adapter = Adapter::ALL[0];
const CLAUDE: Adapter = Adapter::ALL[1];

pub(super) enum Model {
    Default,
    Named(String),
    Custom(Entity<InputState>),
}

impl Model {
    pub(super) fn id(&self, cx: &App) -> Result<Option<String>, &'static str> {
        match self {
            Self::Default => Ok(None),
            Self::Named(id) => Ok(Some(id.clone())),
            Self::Custom(input) => {
                let id = input.read(cx).value();
                if acp::valid_model(&id) {
                    Ok(Some(id.to_string()))
                } else {
                    Err(
                        "Start the model ID with a letter or number. Use up to 128 characters without spaces.",
                    )
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Probe {
    FirstOpen,
    Selected,
    AfterLogin(bool),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Availability {
    Unknown,
    Ready(acp::Source),
    SignIn,
    SigningIn,
    LoginFailed(&'static str),
    Missing,
    StillMissing,
}

impl Availability {
    pub(super) fn needs_setup(self) -> bool {
        !matches!(self, Self::Unknown | Self::Ready(_))
    }

    fn missing(self) -> bool {
        matches!(self, Self::Missing | Self::StillMissing)
    }
}

// Only the selected account stays in the chat. The picker retains short
// installation states, never another agent's account details.
struct Detection {
    adapter: Adapter,
    login: Option<Login>,
    models: Vec<String>,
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
                        models: vec![],
                        acp: fixture.acp[index].then_some(acp::Source::External),
                    };
                }
                let (login, models) = match adapter {
                    CODEX => acp::codex::codex()
                        .map(|(login, models)| (Some(login), models))
                        .unwrap_or_default(),
                    CLAUDE => (acp::discovery::claude_code(), vec![]),
                    _ => (None, vec![]),
                };
                let acp = if login.is_none() {
                    adapter.available()
                } else {
                    None
                };
                Detection {
                    adapter,
                    login,
                    models,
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
                    chat.model = Model::Default;
                }
                chat.adapter = found.adapter;
                chat.login = found.login;
                chat.models = if chat.adapter == CLAUDE && chat.login.is_some() {
                    // The CLI resolves these stable aliases for the signed-in account.
                    ["sonnet", "opus", "haiku"].map(String::from).to_vec()
                } else {
                    found.models
                };
                chat.availability = match (chat.adapter, &chat.login, found.acp) {
                    (CODEX, Some(Login::SignedIn { .. }), _) => {
                        Availability::Ready(acp::Source::Codex)
                    }
                    (CLAUDE, Some(Login::SignedIn { .. }), _) => {
                        Availability::Ready(acp::Source::Claude)
                    }
                    (_, Some(Login::SignedOut), _) => match probe {
                        Probe::AfterLogin(true) => Availability::LoginFailed(
                            "The CLI still reports you’re signed out. Try the terminal command below.",
                        ),
                        Probe::AfterLogin(false) => Availability::LoginFailed(
                            "Sign-in stopped or timed out. Retry or use the terminal command below.",
                        ),
                        _ => Availability::SignIn,
                    },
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

    pub(super) fn native_tools(&self) -> bool {
        self.mcp
            && matches!(self.availability, Availability::Ready(source) if source != acp::Source::External)
    }

    fn choose_model(
        &mut self,
        id: Option<String>,
        custom: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if custom {
            let input = match &self.model {
                Model::Custom(input) => input.clone(),
                _ => {
                    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Model ID"));
                    cx.subscribe_in(
                        &input,
                        window,
                        |w, input, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::Change) {
                                cx.notify();
                            } else if matches!(event, InputEvent::PressEnter { .. })
                                && let Some(chat) = &w.chat
                                && matches!(&chat.model, Model::Custom(field) if field == input)
                                && chat.model.id(cx).is_ok()
                            {
                                chat.input.focus_handle(cx).focus(window, cx);
                            }
                        },
                    )
                    .detach();
                    input
                }
            };
            input.focus_handle(cx).focus(window, cx);
            self.model = Model::Custom(input);
        } else {
            self.model = id.map_or(Model::Default, Model::Named);
            self.input.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn model_controls(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let model = self.model.id(cx);
        let locked = !self.turns.is_empty() || self.busy;
        let custom = matches!(self.model, Model::Custom(_));
        let current = model.clone().unwrap_or_default();
        let label = if custom && !locked {
            "Custom model".to_owned()
        } else {
            current.clone().unwrap_or_else(|| "Default model".into())
        };
        let mut row = div()
            .flex()
            .items_center()
            .min_w_0()
            .gap(px(layout::SPACE_XS))
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_muted);
        if locked {
            row = row.child(
                div()
                    .min_w_0()
                    .truncate()
                    .px(px(layout::SPACE_SM))
                    .child(label),
            );
        } else {
            let adapter = self.adapter;
            let models = self.models.clone();
            let workspace = cx.weak_entity();
            row = row.child(
                ui::control("chat-model", Tone::Quiet, Control::Compact)
                    .debug_selector(|| "chat-model".into())
                    .accessibility_label(format!("Choose model, currently {label}"))
                    .tooltip("Choose a model for this conversation")
                    .min_w_0()
                    .px(px(layout::SPACE_SM))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text)
                            .child(label),
                    )
                    .child(ui::row_icon(t, icon::CHEVRON_DOWN))
                    .dropdown_menu(move |mut menu, _, _| {
                        menu = menu.max_h(px(320.)).max_w(px(360.)).scrollable(true);
                        let options = std::iter::once("Default model")
                            .chain(models.iter().map(String::as_str))
                            .chain(["Custom ID…"]);
                        for (index, name) in options.enumerate() {
                            let workspace = workspace.clone();
                            let is_custom = index == models.len() + 1;
                            let id = index.checked_sub(1).and_then(|i| models.get(i)).cloned();
                            let checked = if custom {
                                is_custom
                            } else {
                                !is_custom && id == current
                            };
                            let label = name.to_owned();
                            menu = menu.item(
                                PopupMenuItem::element(move |_, _| {
                                    div()
                                        .truncate()
                                        .debug_selector(move || {
                                            format!("chat-model-option-{index}")
                                        })
                                        .child(label.clone())
                                })
                                .element_label(name.to_owned())
                                .checked(checked)
                                .on_click(move |_, window, cx| {
                                    _ = workspace.update(cx, |w, cx| {
                                        if w.chat_open
                                            && w.chat_enabled(cx)
                                            && let Some(chat) = &mut w.chat
                                            && chat.adapter == adapter
                                            && chat.installed()
                                            && chat.turns.is_empty()
                                            && !chat.busy
                                        {
                                            chat.choose_model(id.clone(), is_custom, window, cx);
                                        }
                                    });
                                }),
                            );
                        }
                        menu
                    }),
            );
        }
        if self.native_tools() {
            let auto = self.auto_dbdelve;
            let (label, tip) = if auto {
                (
                    "Auto-approve",
                    "Use your AI Features policy for DBDelve calls. Click to review each call first.",
                )
            } else {
                (
                    "Ask each time",
                    "Review every DBDelve call first. Click to use your AI Features policy alone.",
                )
            };
            row = row.child(div().flex_1()).child(
                button("chat-approval", label, Tone::Quiet, Control::Compact, t)
                    .debug_selector(move || if auto { "chat-auto" } else { "chat-ask" }.into())
                    .tooltip(tip)
                    .selected(auto)
                    .toggled(auto)
                    .flex_shrink_0()
                    .disabled(self.busy)
                    .on_click(cx.listener(move |w, _, _, cx| {
                        if let Some(chat) = &mut w.chat
                            && !chat.busy
                            && chat.native_tools()
                            && chat.auto_dbdelve == auto
                        {
                            chat.auto_dbdelve = !auto;
                            cx.notify();
                        }
                    })),
            );
        }
        let mut controls = div().min_w_0().child(row);
        if let Model::Custom(input) = &self.model
            && !locked
        {
            controls = controls.child(
                div()
                    .px(px(layout::SPACE_SM))
                    .debug_selector(|| "chat-model-id".into())
                    .child(gpui_component::Sizable::small(
                        Input::new(input).aria_label("Custom model ID"),
                    )),
            );
            if let Err(reason) = model {
                controls = controls.child(
                    div()
                        .px(px(layout::SPACE_SM))
                        .whitespace_normal()
                        .text_color(t.text_muted)
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(reason),
                );
            }
        }
        controls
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
        if w.chat_open
            && w.chat_enabled(cx)
            && let Some(chat) = w.chat.as_mut()
            && (chat.turns.is_empty() || chat.availability.missing())
            && chat.probe.is_none()
        {
            chat.probe_agent(Probe::Selected, cx);
            cx.notify();
        }
    }

    fn sign_in_clicked(
        w: &mut Workspace,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if !w.chat_open || !w.chat_enabled(cx) {
            return;
        }
        let Some(chat) = &mut w.chat else { return };
        if !chat.turns.is_empty()
            || chat.login != Some(Login::SignedOut)
            || !matches!(chat.adapter, CODEX | CLAUDE)
        {
            return;
        }
        if chat.availability == Availability::SigningIn {
            // The receiver owns the CLI process. Cancel, switching agents and
            // closing the workspace all end it by dropping the same task.
            chat.probe = None;
            chat.availability = Availability::SignIn;
        } else if chat.probe.is_none()
            && matches!(
                chat.availability,
                Availability::SignIn | Availability::LoginFailed(_)
            )
        {
            let adapter = chat.adapter;
            #[cfg(not(test))]
            let pending = acp::discovery::sign_in(adapter);
            #[cfg(test)]
            let pending = if cx.try_global::<e2e::InstalledAgents>().is_some() {
                let (send, ended) = tokio::sync::oneshot::channel();
                cx.set_global(e2e::BrowserLogin(Some(send)));
                Ok(ended)
            } else {
                acp::discovery::sign_in(adapter)
            };
            match pending {
                Ok(ended) => {
                    chat.availability = Availability::SigningIn;
                    chat.probe = Some(cx.spawn(async move |workspace, cx| {
                        let success = ended.await.unwrap_or(false);
                        _ = workspace.update(cx, |w, cx| {
                            if w.chat_enabled(cx)
                                && let Some(chat) = &mut w.chat
                                && chat.adapter == adapter
                                && chat.availability == Availability::SigningIn
                            {
                                // Never accept the exit status as proof of account or billing.
                                chat.probe_agent(Probe::AfterLogin(success), cx);
                                cx.notify();
                            }
                        });
                    }));
                }
                Err(message) => chat.availability = Availability::LoginFailed(message),
            }
        }
        cx.notify();
    }

    pub(super) fn sign_in(&self, t: Theme, cx: &Context<Workspace>) -> gpui::Div {
        let agent = self.adapter.label();
        let guide = self.adapter.guide;
        let missing = self.availability.missing();
        let signing_in = self.availability == Availability::SigningIn;
        let failed = match self.availability {
            Availability::LoginFailed(message) => Some(message),
            _ => None,
        };
        let (headline, help) = match self.login {
            None => (
                format!("Set up {agent}"),
                "Install the command-line app using its guide. If you need to sign in, run this command in a terminal.",
            ),
            Some(Login::ApiKey) => (
                format!("{agent} uses an API key"),
                "Messages will be billed to your API account. To use a different account, switch in the CLI and check again.",
            ),
            Some(Login::SignedOut) if signing_in => (
                format!("Waiting for {agent} sign-in…"),
                "Finish in your browser within five minutes. If it doesn’t open or asks for a code, cancel and sign in from a terminal.",
            ),
            Some(Login::SignedOut) => (
                format!("Sign in to {agent}"),
                "Your installed CLI opens the browser. You can also run the command in a terminal, then check again.",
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
            .when_some(failed, |panel, message| {
                panel.child(
                    div()
                        .debug_selector(|| "chat-login-failed".into())
                        .text_color(t.danger)
                        .child(message),
                )
            })
            .when(missing, |panel| panel.child(
                button("agent-guide", "Installation guide ↗", Tone::Primary, Control::Standard, t)
                    .debug_selector(|| "agent-guide".into())
                    .on_click(move |_, _, cx| cx.open_url(guide)),
            ))
            .when(!signing_in, |panel| panel.child(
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
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(layout::SPACE_SM))
                    .when(self.login == Some(Login::SignedOut), |actions| {
                        let (id, label, tone) = if signing_in {
                            ("cancel-sign-in", "Cancel", Tone::Quiet)
                        } else {
                            ("sign-in", "Sign in", Tone::Primary)
                        };
                        actions.child(
                            button(id, label, tone, Control::Standard, t)
                                .debug_selector(move || id.into())
                                .on_click(cx.listener(Self::sign_in_clicked)),
                        )
                    })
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
                    .when(!signing_in, |actions| actions.child(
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
                    )),
            )
            .when(self.availability == Availability::StillMissing, |panel| panel.child(
                div().debug_selector(|| "agent-still-missing".into())
                    .text_color(t.text_muted)
                    .child(format!("Still can’t find {agent}. If you’ve installed it, quit DBDelve and reopen it from the same terminal.")),
            ))
    }
}
