//! Custom commands are editable only before a conversation starts. Opening
//! this form, switching back to an agent and restoring a draft never run it.
use super::*;
use gpui_component::input::Escape;

pub(super) struct Editor {
    pub(super) focus: FocusHandle,
    name: Entity<InputState>,
    path: Entity<InputState>,
    args: Entity<TextareaState>,
    environment: Entity<TextareaState>,
    testing: Option<gpui::Task<()>>,
    result: Option<Result<(), &'static str>>,
}

impl Chat {
    pub(super) fn active_custom(&self) -> Option<&acp::Custom> {
        self.custom
            .as_ref()
            .filter(|_| self.adapter == Adapter::CUSTOM)
    }

    pub(super) fn provider_label(&self) -> String {
        self.active_custom().map_or_else(
            || self.adapter.label().to_owned(),
            |agent| crate::i18n::tf("chat.custom.custom_acp", &[("agent_name", &agent.name)]),
        )
    }

    pub(super) fn change_provider(&mut self, adapter: Adapter, cx: &mut Context<Workspace>) {
        // Two different commands have the same adapter tag. Rotate the
        // conversation even when editing the currently selected provider.
        self.probe = None;
        self.reset_access();
        self.model = setup::Model::Default;
        self.models.clear();
        self.adapter = adapter;
        self.login = None;
        self.availability = Availability::Unknown;
        self.probe_agent(Probe::Selected, cx);
    }
}

impl Editor {
    pub(super) fn new(
        saved: Option<&acp::Custom>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::t("chat.custom.my_agent"))
                .default_value(saved.map(|a| a.name.clone()).unwrap_or_default())
        });
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if cfg!(windows) {
                    r"C:\Tools\agent.exe"
                } else {
                    "/usr/local/bin/agent"
                })
                .default_value(saved.map(|a| a.path.clone()).unwrap_or_default())
        });
        let args = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .placeholder("--acp")
                .default_value(saved.map(|a| a.args.clone()).unwrap_or_default())
        });
        let environment = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .placeholder("MODEL=local")
                .default_value(saved.map(|a| a.environment.clone()).unwrap_or_default())
        });
        for input in [&name, &path] {
            cx.subscribe(input, |w, _, event: &InputEvent, cx| {
                w.custom_input_changed(event, cx)
            })
            .detach();
        }
        for input in [&args, &environment] {
            cx.subscribe(input, |w, _, event: &InputEvent, cx| {
                w.custom_input_changed(event, cx)
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            name,
            path,
            args,
            environment,
            testing: None,
            result: None,
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.name.focus_handle(cx).focus(window, cx);
    }

    fn config(&self, cx: &App) -> acp::Custom {
        acp::Custom {
            name: self.name.read(cx).value().trim().to_owned(),
            path: self.path.read(cx).value().to_string(),
            args: self.args.read(cx).value().to_string(),
            environment: self.environment.read(cx).value().to_string(),
        }
    }

    pub(super) fn render(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let field = |id: &'static str, label: &'static str, input: AnyElement| {
            div()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_XS))
                .child(div().font_weight(FontWeight::MEDIUM).child(label))
                .child(
                    div()
                        .debug_selector(move || id.into())
                        .min_w_0()
                        .child(input),
                )
        };
        let testing = self.testing.is_some();
        let info = |text: &'static str| {
            div()
                .whitespace_normal()
                .text_color(t.text_muted)
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .child(text)
        };
        div()
            .track_focus(&self.focus)
            .debug_selector(|| "custom-acp-editor".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .capture_action(
                cx.listener(|w, _: &ShowEditor, window, cx| w.cancel_custom(window, cx)),
            )
            .capture_action(cx.listener(|w, _: &Escape, window, cx| w.cancel_custom(window, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .px(px(layout::SPACE_MD))
                    .py(px(layout::SPACE_SM))
                    .border_b_1()
                    .border_color(t.border)
                    .child(Chat::provider_mark(t, layout::ICON_SIZE))
                    .child(
                        div()
                            .flex_1()
                            .font_weight(FontWeight::MEDIUM)
                            .child(crate::i18n::t("chat.custom.custom_acp_provider")),
                    )
                    .child(
                        icon_button(
                            "custom-acp-close",
                            icon::CLOSE,
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .accessibility_label(crate::i18n::t("chat.custom.cancel_configuration"))
                        .tooltip(crate::i18n::t("chat.custom.cancel_configuration"))
                        .on_click(cx.listener(|w, _, window, cx| w.cancel_custom(window, cx))),
                    ),
            )
            .child(
                div()
                    .id("custom-acp-fields")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(layout::SPACE_MD))
                            .p(px(layout::SPACE_MD))
                            .child(info(crate::i18n::t(
                                "chat.custom.choose_a_trusted_local_agent_that_speaks",
                            )))
                            .child(field(
                                "custom-acp-name",
                                crate::i18n::t("chat.custom.provider_name"),
                                Input::new(&self.name)
                                    .aria_label(crate::i18n::t("chat.custom.provider_name"))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "custom-acp-path",
                                crate::i18n::t("chat.custom.executable_path"),
                                Input::new(&self.path)
                                    .aria_label(crate::i18n::t("chat.custom.executable_path"))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "custom-acp-args",
                                crate::i18n::t("chat.custom.arguments_one_per_line"),
                                Textarea::new(&self.args)
                                    .aria_label(crate::i18n::t(
                                        "chat.custom.arguments_one_per_line_2",
                                    ))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "custom-acp-env",
                                crate::i18n::t("chat.custom.environment_one_name_value_per_line"),
                                Textarea::new(&self.environment)
                                    .aria_label(crate::i18n::t(
                                        "chat.custom.environment_variables_one_per_line",
                                    ))
                                    .into_any_element(),
                            ))
                            .child(info(crate::i18n::t(
                                "chat.custom.arguments_and_environment_variables_are_optional_and",
                            )))
                            .child(info(crate::i18n::t(
                                "chat.custom.test_opens_an_empty_session_without_a",
                            ))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_SM))
                    .border_t_1()
                    .border_color(t.border)
                    .p(px(layout::SPACE_MD))
                    .when_some(self.result, |pane, result| {
                        pane.child(
                            div()
                                .debug_selector(move || {
                                    if result.is_ok() {
                                        "custom-acp-ok"
                                    } else {
                                        "custom-acp-error"
                                    }
                                    .into()
                                })
                                .text_color(if result.is_ok() { t.text } else { t.danger })
                                .whitespace_normal()
                                .child(
                                    result
                                        .err()
                                        .map(|error| Adapter::CUSTOM.display_error(error))
                                        .unwrap_or(crate::i18n::t(
                                            "chat.custom.connected_to_the_acp_agent",
                                        )),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(layout::SPACE_SM))
                            .child(
                                button(
                                    "custom-acp-test",
                                    if testing {
                                        crate::i18n::t("chat.custom.testing")
                                    } else {
                                        crate::i18n::t("chat.custom.test_connection")
                                    },
                                    Tone::Quiet,
                                    Control::Standard,
                                    t,
                                )
                                .debug_selector(|| "custom-acp-test".into())
                                .disabled(testing)
                                .on_click(
                                    cx.listener(|w, _, window, cx| {
                                        w.apply_custom(true, window, cx)
                                    }),
                                ),
                            )
                            .child(div().flex_1())
                            .child(
                                button(
                                    "custom-acp-save",
                                    crate::i18n::t("chat.custom.use_agent"),
                                    Tone::Primary,
                                    Control::Standard,
                                    t,
                                )
                                .debug_selector(|| "custom-acp-save".into())
                                .disabled(testing)
                                .on_click(
                                    cx.listener(|w, _, window, cx| {
                                        w.apply_custom(false, window, cx)
                                    }),
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Workspace {
    fn custom_input_changed(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        if matches!(event, InputEvent::Change)
            && let Some(editor) = self
                .chat
                .as_mut()
                .and_then(|chat| chat.custom_editor.as_mut())
        {
            // Dropping the task cancels the worker and any pending response.
            editor.testing = None;
            editor.result = None;
            cx.notify();
        }
    }

    fn cancel_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = &mut self.chat {
            chat.custom_editor = None;
            chat.input.focus_handle(cx).focus(window, cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn apply_custom(&mut self, test: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat_open || self.settings_open || !self.chat_enabled(cx) {
            return;
        }
        let Some(chat) = self
            .chat
            .as_mut()
            .filter(|c| c.configurable() && !c.busy && !c.pending_files)
        else {
            return;
        };
        let Some(editor) = chat.custom_editor.as_mut().filter(|e| e.testing.is_none()) else {
            return;
        };
        let agent = editor.config(cx);
        if let Err(error) = agent.validate() {
            editor.result = Some(Err(error));
        } else if test {
            editor.result = None;
            match agent.test() {
                Err(error) => editor.result = Some(Err(error)),
                Ok(check) => {
                    editor.testing = Some(cx.spawn(async move |workspace, cx| {
                        let result = check.await.unwrap_or(Err(crate::i18n::t(
                            "chat.custom.the_connection_test_stopped",
                        )));
                        _ = workspace.update(cx, |w, cx| {
                            if let Some(editor) =
                                w.chat.as_mut().and_then(|c| c.custom_editor.as_mut())
                            {
                                editor.result = Some(result);
                                editor.testing = None;
                                cx.notify();
                            }
                        });
                    }));
                }
            }
        } else {
            chat.custom = Some(agent);
            chat.change_provider(Adapter::CUSTOM, cx);
            chat.input.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }
}
