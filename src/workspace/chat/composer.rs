//! The settings that travel with a conversation live beside the draft.
//! Opening a picker never starts an agent or changes profile visibility.

use super::*;
use gpui::Anchor;
use gpui_base::{Presence, Transition, transition};
use std::time::Duration;

fn picker_menu(menu: PopupMenu, scrollable: bool) -> PopupMenu {
    let width = px(layout::AGENT_PANEL_WIDTH - 2. * layout::SPACE_LG);
    menu.min_w(width)
        .max_w(width)
        .max_h(px(10. * Control::Standard.height()))
        .scrollable(scrollable)
}

// GPUI measures tooltips independently of the panel. Give long connection
// names and model IDs a line width even in a narrow window.
fn picker_tip(text: String) -> impl Fn(&mut Window, &mut gpui::App) -> gpui::AnyView {
    let text = gpui::SharedString::from(text);
    move |window, cx| {
        let text = text.clone();
        let width = px(layout::AGENT_PANEL_WIDTH)
            .min(window.viewport_size().width - px(4. * layout::SPACE_LG))
            .max(px(1.));
        gpui_component::tooltip::Tooltip::element(move |_, _| {
            div().max_w(width).whitespace_normal().child(text.clone())
        })
        .build(window, cx)
    }
}

fn choice(selector: String, title: String, detail: String, checked: bool) -> PopupMenuItem {
    let label = if detail.is_empty() {
        title.clone()
    } else {
        format!("{title}, {detail}")
    };
    PopupMenuItem::element(move |_, cx| {
        let t = popup_theme(cx);
        let selector = selector.clone();
        div()
            .id(gpui::SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex_1()
            .min_w_0()
            // The menu also reserves room for the checkmark and padding.
            // Bound both lines so a long title cannot widen its own row.
            .max_w(px(layout::AGENT_PANEL_WIDTH - 5. * layout::SPACE_LG))
            .tooltip(picker_tip(title.clone()))
            .flex()
            .flex_col()
            .py(px(layout::SPACE_XS))
            .child(
                div()
                    .truncate()
                    .text_ellipsis_middle()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title.clone()),
            )
            .when(!detail.is_empty(), |row| {
                row.child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .child(detail.clone()),
                )
            })
    })
    .element_label(label)
    .checked(checked)
}

impl Chat {
    fn locked(&self) -> bool {
        !self.configurable() || self.busy || self.error.is_some()
    }

    pub(super) fn access_hint(&self) -> &'static str {
        if self.locked() {
            crate::i18n::t("chat.composer.database_access_changed_start_a_new_chat")
        } else {
            crate::i18n::t("chat.composer.database_access_changed_choose_a_connection_or")
        }
    }

    fn database_picker(
        &self,
        workspace: &Workspace,
        profiles: &[(&Profile, Option<&'static str>)],
        t: Theme,
        cx: &Context<Workspace>,
    ) -> impl IntoElement {
        let selected = &self.connections;
        let locked = self.locked();
        let installed = self.installed();
        let enabled = !selected.is_empty();
        let name = |p: &Profile| one_line(&ui::visible(&p.name).display);
        let chosen = profiles
            .iter()
            .filter(|(p, reason)| reason.is_none() && selected.contains(&p.id))
            .map(|(p, _)| name(p))
            .collect::<Vec<_>>();
        let label = if !enabled {
            crate::i18n::t("chat.composer.no_database").to_owned()
        } else if chosen.len() != selected.len() {
            crate::i18n::t("chat.composer.access_changed").into()
        } else if chosen.len() == 1 {
            chosen[0].clone()
        } else {
            crate::i18n::tf(
                "chat.composer.connections",
                &[("chosen_len", &(chosen.len()))],
            )
        };
        let policy = workspace.settings.agent_policy.summary();
        let tip = if chosen.len() != selected.len() {
            self.access_hint().into()
        } else if enabled {
            format!("{} · {policy}", chosen.join(", "))
        } else if locked {
            crate::i18n::t("chat.composer.start_a_new_chat_to_connect_a").into()
        } else {
            crate::i18n::t("chat.composer.choose_which_databases_this_chat_can_access").into()
        };
        let server = workspace.chat_tools_available();
        let selected = selected.clone();
        let owner = cx.weak_entity();
        let adapter = self.adapter;
        let conversation = self.conversation.clone();
        let login = self.login.clone();
        ui::control("chat-mcp", Tone::Quiet, Control::Compact)
            .debug_selector(|| "chat-mcp".into())
            .accessibility_label(crate::i18n::tf(
                "chat.composer.database_access_for_this_chat",
                &[("label", &label)],
            ))
            .min_w_0()
            .max_w_full()
            .px(px(layout::SPACE_XS))
            .child(
                div()
                    .id("chat-database-label")
                    .tooltip(picker_tip(tip))
                    .flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .debug_selector(move || {
                        if enabled {
                            "chat-tools-on"
                        } else {
                            "chat-tools-off"
                        }
                        .into()
                    })
                    .child(
                        icon(icon::DATABASE)
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .flex_shrink_0()
                            .text_color(if enabled { t.accent } else { t.text_muted }),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_ellipsis_middle()
                            .min_w_0()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(if enabled { t.text } else { t.text_muted })
                            .child(label),
                    )
                    .child(ui::row_icon(t, icon::CHEVRON_DOWN)),
            )
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                let Some(entity) = owner.upgrade() else {
                    return menu;
                };
                let workspace = entity.read(cx);
                let active = workspace.profile().map(|p| &p.id);
                let rows = workspace
                    .chat_profiles()
                    .into_iter()
                    .filter(|(p, _)| !locked || selected.contains(&p.id))
                    .collect::<Vec<_>>();
                let option =
                    |selector: String, title: String, detail: String, ids: HashSet<String>| {
                        let owner = owner.clone();
                        let login = login.clone();
                        let conversation = conversation.clone();
                        let checked = ids == selected || (locked && !ids.is_empty());
                        choice(selector, title, detail, checked)
                            .disabled(locked || !installed)
                            .on_click(move |_, window, cx| {
                                _ = owner.update(cx, |w, cx| {
                                    if !w.chat_open || !w.chat_enabled(cx) {
                                        return;
                                    }
                                    let valid = w.chat_selection_valid(&ids);
                                    if valid
                                        && let Some(chat) = &mut w.chat
                                        && !chat.locked()
                                        && Rc::ptr_eq(&chat.conversation, &conversation)
                                        && chat.adapter == adapter
                                        && chat.login == login
                                        && chat.installed()
                                    {
                                        if ids.len() == 1
                                            && let Some(i) = w.profiles.iter().position(|p| {
                                                ids.contains(&p.id)
                                                    && p.config.lives_with_its_connection()
                                            })
                                        {
                                            w.use_chat_files(i, None, window, cx);
                                            return;
                                        }
                                        chat.objects.retain(|item| ids.contains(&item.id));
                                        chat.connections.clone_from(&ids);
                                        chat.capture_file_scope(&w.profiles);
                                        chat.mcp_session = None;
                                        chat.input.focus_handle(cx).focus(window, cx);
                                        cx.notify();
                                    }
                                });
                            })
                    };
                let mut menu = picker_menu(menu, rows.len() > 2).label(if locked {
                    crate::i18n::t("chat.composer.start_a_new_chat_to_change_access")
                } else {
                    crate::i18n::t("chat.composer.database_access_for_this_chat_2")
                });
                if !locked || !enabled {
                    menu = menu.item(option(
                        "chat-no-database".into(),
                        crate::i18n::t("chat.composer.no_database").into(),
                        crate::i18n::t("chat.composer.chat_without_database_tools").into(),
                        HashSet::new(),
                    ));
                }
                if !rows.is_empty() {
                    if !locked {
                        menu = menu.separator();
                    }
                    let mut available = HashSet::new();
                    for (index, (profile, reason)) in rows.iter().enumerate() {
                        let selector = format!("chat-connection-{index}");
                        let title = name(profile);
                        if let Some(reason) = reason.or_else(|| profile.checked_agent_refusal()) {
                            menu = menu
                                .item(choice(selector, title, reason.into(), false).disabled(true));
                            continue;
                        }
                        let current = if Some(&profile.id) == active {
                            crate::i18n::t("chat.composer.current_tab")
                        } else {
                            ""
                        };
                        let detail = format!(
                            "{} · {}{current}",
                            profile.config.engine().label(),
                            workspace.agent_access_mode(profile).label()
                        );
                        available.insert(profile.id.clone());
                        menu = menu.item(option(
                            selector,
                            title,
                            detail,
                            HashSet::from([profile.id.clone()]),
                        ));
                    }
                    if !locked && available.len() > 1 {
                        menu = menu.separator().item(option(
                            "chat-connections-all".into(),
                            if available.len() == 2 {
                                crate::i18n::t("chat.composer.both_connections").into()
                            } else {
                                crate::i18n::tf(
                                    "chat.composer.all_connections",
                                    &[("available_len", &(available.len()))],
                                )
                            },
                            crate::i18n::t("chat.composer.new_connections_won_t_be_added_to")
                                .into(),
                            available,
                        ));
                    }
                }
                let owner = owner.clone();
                let hint = if !server {
                    crate::i18n::t("chat.composer.turn_on_the_mcp_server_in_ai")
                } else if !locked && rows.is_empty() {
                    crate::i18n::t("chat.composer.share_a_connection_in_ai_features_first")
                } else if locked && rows.is_empty() {
                    crate::i18n::t(
                        "chat.composer.review_connections_and_permissions_in_ai_features",
                    )
                } else {
                    &policy
                };
                menu.separator().item(
                    choice(
                        "chat-manage-access".into(),
                        crate::i18n::t("chat.composer.manage_database_access").into(),
                        hint.into(),
                        false,
                    )
                    .on_click(move |_, window, cx| {
                        _ = owner.update(cx, |w, cx| w.open_ai_settings(window, cx));
                    }),
                )
            })
    }

    fn model_picker(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let locked = self.locked();
        let custom = matches!(self.model, setup::Model::Custom(_));
        let current = self.model.id(cx).unwrap_or_default();
        let adapter = self.adapter;
        let conversation = self.conversation.clone();
        let default = crate::i18n::t("chat.composer.cli_default");
        let id = self.resolved_model.as_ref().or(current.as_ref());
        let label = if custom && !locked {
            crate::i18n::t("chat.composer.custom_model").to_owned()
        } else if let Some(id) = id {
            self.models
                .iter()
                .find(|m| &m.id == id)
                .map(|m| model_name(&m.name))
                .unwrap_or_else(|| model_name(id))
        } else {
            crate::i18n::t("chat.composer.default").to_owned()
        };
        let title = match id {
            Some(id) if id != &label => format!("{label} · {id}"),
            None if !custom => format!("{} · {default}", adapter.label()),
            _ => label.clone(),
        };
        let trigger = ui::control("chat-model", Tone::Quiet, Control::Compact)
            .min_w_0()
            .max_w_full()
            .rounded_full()
            .border_1()
            .border_color(t.border)
            .bg(t.text.alpha(0.045))
            .px(px(layout::SPACE_SM))
            .child(
                div()
                    .id("chat-model-label")
                    .tooltip(picker_tip(if locked {
                        crate::i18n::tf(
                            "chat.composer.start_a_new_chat_to_change_models",
                            &[("title", &title)],
                        )
                    } else {
                        crate::i18n::tf("chat.composer.choose_model", &[("title", &title)])
                    }))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .child(
                        icon(icon::MODEL)
                            .flex_shrink_0()
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .text_color(t.accent),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis_middle()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text)
                            .child(label),
                    )
                    .when(!locked, |row| {
                        row.child(ui::row_icon(t, icon::CHEVRON_DOWN))
                    }),
            );
        if locked {
            return trigger
                .debug_selector(|| "chat-model-current".into())
                .disabled(true)
                .accessibility_label(crate::i18n::tf(
                    "chat.composer.model_start_a_new_chat_to_change",
                    &[("title", &title)],
                ))
                .into_any_element();
        }
        let models = self.models.clone();
        let owner = cx.weak_entity();
        let login = self.login.clone();
        trigger
            .debug_selector(|| "chat-model".into())
            .accessibility_label(crate::i18n::tf(
                "chat.composer.choose_model_currently",
                &[("title", &title)],
            ))
            .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, _| {
                let mut menu = picker_menu(menu, models.len() > 3);
                for index in 0..=models.len() + 1 {
                    let model = index.checked_sub(1).and_then(|i| models.get(i));
                    let is_custom = index == models.len() + 1;
                    let id = model.map(|m| m.id.clone());
                    let (title, detail) = if let Some(model) = model {
                        let name = model_name(&model.name);
                        let detail = if model.is_default {
                            crate::i18n::tf(
                                "chat.composer.default_in",
                                &[
                                    ("model_id", &model.id),
                                    ("adapter_label", &(adapter.label())),
                                ],
                            )
                        } else if adapter == setup::CLAUDE && login.is_some() {
                            crate::i18n::tf("chat.composer.alias", &[("model_id", &model.id)])
                        } else if name == model.id {
                            String::new()
                        } else {
                            model.id.clone()
                        };
                        (name, detail)
                    } else if is_custom {
                        (
                            crate::i18n::t("chat.composer.custom_model_id").into(),
                            crate::i18n::t("chat.composer.enter_an_exact_model_or_version").into(),
                        )
                    } else {
                        (
                            default.to_owned(),
                            crate::i18n::tf(
                                "chat.composer.follow_your_settings",
                                &[("adapter_label", &(adapter.label()))],
                            ),
                        )
                    };
                    if is_custom || index == 1 {
                        menu = menu.separator();
                    }
                    let checked = if custom {
                        is_custom
                    } else {
                        !is_custom && current == id
                    };
                    let owner = owner.clone();
                    let login = login.clone();
                    let conversation = conversation.clone();
                    menu = menu.item(
                        choice(format!("chat-model-option-{index}"), title, detail, checked)
                            .on_click(move |_, window, cx| {
                                _ = owner.update(cx, |w, cx| {
                                    if w.chat_open
                                        && w.chat_enabled(cx)
                                        && let Some(chat) = &mut w.chat
                                        && Rc::ptr_eq(&chat.conversation, &conversation)
                                        && chat.adapter == adapter
                                        && chat.login == login
                                        && chat.installed()
                                        && !chat.locked()
                                    {
                                        chat.choose_model(id.clone(), is_custom, window, cx);
                                    }
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn approval_picker(&self, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let auto = self.auto_dbdelve;
        let label = if auto {
            crate::i18n::t("chat.composer.auto_approve")
        } else {
            crate::i18n::t("chat.composer.ask_each_time")
        };
        let trigger = ui::control("chat-approval", Tone::Quiet, Control::Compact)
            .debug_selector(move || if auto { "chat-auto" } else { "chat-ask" }.into())
            .accessibility_label(crate::i18n::tf(
                "chat.composer.tool_approvals",
                &[("label", &label)],
            ))
            .tooltip(crate::i18n::t(
                "chat.composer.dbdelve_still_enforces_connection_modes_and_ai",
            ))
            .px(px(layout::SPACE_XS))
            .child(ui::button_label(label, Tone::Quiet, Control::Compact, t));
        if self.busy || self.error.is_some() {
            return trigger.disabled(true).into_any_element();
        }
        let owner = cx.weak_entity();
        trigger
            .child(ui::row_icon(t, icon::CHEVRON_DOWN))
            .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                let mut menu = picker_menu(menu, false)
                    .label(crate::i18n::t("chat.composer.dbdelve_tool_calls"));
                for (value, selector, title, detail) in [
                    (
                        false,
                        "chat-review-each",
                        crate::i18n::t("chat.composer.ask_each_time"),
                        crate::i18n::t("chat.composer.review_every_tool_call_in_this_chat"),
                    ),
                    (
                        true,
                        "chat-use-policy",
                        crate::i18n::t("chat.composer.auto_approve"),
                        crate::i18n::t(
                            "chat.composer.use_ai_features_permissions_ask_still_prompts",
                        ),
                    ),
                ] {
                    let owner = owner.clone();
                    menu = menu.item(
                        choice(selector.into(), title.into(), detail.into(), auto == value)
                            .on_click(move |_, window, cx| {
                                _ = owner.update(cx, |w, cx| {
                                    if w.chat_open
                                        && w.chat_enabled(cx)
                                        && let Some(chat) = &mut w.chat
                                        && !chat.busy
                                        && chat.native_tools()
                                        && chat.auto_dbdelve == auto
                                    {
                                        chat.auto_dbdelve = value;
                                        chat.input.focus_handle(cx).focus(window, cx);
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

    fn file_context(&self, w: &Workspace, t: Theme, cx: &Context<Workspace>) -> Option<gpui::Div> {
        let row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(layout::SPACE_XS));
        if self.pending_files {
            return Some(
                row.text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t("chat.composer.checking_files")),
            );
        }
        let index = w.attachment_profile()?;
        let p = &w.profiles[index];
        let active =
            self.connections.contains(&p.id) && self.permits_files(p) && w.active == Some(index);
        let count = p.attached_files.len();
        if count == 0 {
            return None;
        }
        let caption = if count == 1 {
            ui::display_path(std::path::Path::new(&crate::sql_file::file_name(
                p.attached_files[0].path(),
            )))
        } else {
            crate::i18n::tf("chat.composer.files", &[("count", &count)])
        };
        let id = p.id.clone();
        let label = if !w.chat_tools_available() {
            crate::i18n::t("chat.composer.enable_file_access").into()
        } else if active {
            caption
        } else {
            crate::i18n::tf("chat.composer.use", &[("caption", &caption)])
        };
        let mut tip = p
            .attached_files
            .iter()
            .take(3)
            .map(|f| ui::display_path(f.path()))
            .collect::<Vec<_>>()
            .join("\n");
        if count > 3 {
            tip.push_str(&crate::i18n::tf(
                "chat.composer.and_more_view_all_in_ai_features",
                &[("count_3", &(count - 3))],
            ));
        }
        let chip = ui::control("chat-use-files", Tone::Quiet, Control::Compact)
            .debug_selector(|| "chat-use-files".into())
            .accessibility_label(label.clone())
            .tooltip(tip)
            .max_w_full()
            .min_w_0()
            .rounded_full()
            .bg(t.accent.alpha(0.12))
            .child(ui::row_icon(t, icon::FOLDER))
            .child(div().min_w_0().truncate().text_color(t.accent).child(label))
            .disabled(self.busy)
            .on_click(cx.listener(move |w, _, window, cx| {
                if w.profiles.get(index).is_none_or(|p| p.id != id) {
                    return;
                }
                if active || !w.chat_tools_available() {
                    w.open_ai_settings(window, cx);
                } else {
                    w.use_chat_files(index, None, window, cx);
                }
            }));
        Some(
            row.child(chip)
                .when(active && self.history.temporary, |row| {
                    row.child(
                        button(
                            "chat-keep-history",
                            crate::i18n::t("chat.composer.keep_chats"),
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "chat-keep-history".into())
                        .disabled(self.busy)
                        .tooltip(crate::i18n::t(
                            "chat.composer.choose_how_long_to_keep_chat_history",
                        ))
                        .on_click(cx.listener(|w, _, window, cx| {
                            w.history_action(history::Action::Show, window, cx)
                        })),
                    )
                }),
        )
    }

    pub(super) fn composer(
        &self,
        grid: Option<&ResultGrid>,
        workspace: &Workspace,
        profiles: &[(&Profile, Option<&'static str>)],
        access: bool,
        window: &Window,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let t = *theme(cx);
        let focused = self.input.focus_handle(cx).contains_focused(window, cx);
        let attached = self.attachment.is_some();
        let stale = attached && self.attachment != grid.map(ResultGrid::fetched_revision);
        let model = self.model.id(cx);
        let ready = !self.pending_files
            && self.installed()
            && !self.busy
            && model.is_ok()
            && self.error.is_none()
            && access
            && !stale
            && has_message(self.input.read(cx));
        let side = px(Control::Standard.height());
        let send = ui::control("send-chat", Tone::Quiet, Control::Standard)
            .w(side)
            .rounded(side / 2.)
            .p_0()
            .flex_shrink_0()
            .debug_selector(|| "send-chat".into())
            .accessibility_label(crate::i18n::t("chat.composer.send_message"))
            .tooltip(if self.installed() {
                crate::i18n::t("chat.composer.enter_to_send_shift_enter_for_a")
            } else {
                crate::i18n::t("chat.composer.finish_agent_setup_to_send_your_draft")
            })
            .disabled(!ready)
            .when(ready, |button| {
                button
                    .custom(
                        ButtonCustomVariant::new(cx)
                            .color(t.text.into())
                            .foreground(t.overlay.into())
                            .hover(t.text.alpha(layout::ACCENT_HOVER).into())
                            .active(t.text.alpha(layout::ACCENT_PRESSED).into()),
                    )
                    .bg(t.text)
            })
            .when(!ready, |button| button.bg(t.element_hover))
            .child(
                icon(icon::SEND)
                    .size(px(layout::chrome(18.)))
                    .text_color(if ready { t.overlay } else { t.text_muted }),
            )
            .on_click(cx.listener(|w, _, window, cx| w.send_chat(window, cx)));
        let approval = self.native_tools() && access;
        let row = || {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(px(layout::SPACE_XS))
        };
        // The popup wrapper has no intrinsic limit. Truncate each picker
        // within a line and wrap whole controls before they crowd Send.
        let slot = || div().min_w_0().max_w_full().flex_shrink_0();
        let database = || slot().child(self.database_picker(workspace, profiles, t, cx));
        let context = attached.then(|| {
            let label = match grid {
                Some(grid) if !stale => match grid.columns().len() {
                    1 => crate::i18n::t("diagram_view.1_column").into(),
                    n => crate::i18n::tf("chat.composer.columns", &[("n", &n)]),
                },
                _ => crate::i18n::t("chat.composer.detach_columns").to_owned(),
            };
            let tip = crate::i18n::t("chat.composer.remove_column_names_and_types_from_this");
            let ink = if stale { t.danger } else { t.accent };
            let chip = ui::control("chat-columns", Tone::Quiet, Control::Compact)
                .debug_selector(|| "chat-columns".into())
                .accessibility_label(format!("{label}. {tip}"))
                .tooltip(tip)
                .rounded_full()
                .bg(ink.alpha(0.12))
                .px(px(layout::SPACE_SM))
                .when(!stale, |b| b.child(ui::row_icon(t, icon::TABLE)))
                .child(ui::button_label(label, Tone::Quiet, Control::Compact, t))
                .child(ui::row_icon(t, icon::CLOSE))
                .on_click(cx.listener(|w, _, window, cx| {
                    w.toggle_chat_columns(window, cx);
                }));
            row()
                .flex_wrap()
                .justify_between()
                .child(chip)
                .when(!approval, |r| r.child(database()))
        });
        let pickers = row()
            .flex_1()
            .min_h(side)
            .flex_wrap()
            .when(self.installed(), |r| {
                r.child(slot().child(self.model_picker(t, cx)))
            })
            .when(!attached && !approval, |r| r.child(database()))
            .child(
                icon_button(
                    "chat-attach-files",
                    icon::ATTACH,
                    Tone::Quiet,
                    Control::Standard,
                    t,
                )
                .debug_selector(|| "chat-attach-files".into())
                .rounded_full()
                .accessibility_label(crate::i18n::t("chat.composer.attach_data_files"))
                .tooltip(crate::i18n::t(
                    "chat.composer.attach_csv_tsv_json_parquet_or_spreadsheet",
                ))
                .disabled(self.busy || self.pending_files)
                .on_click(cx.listener(|w, _, window, cx| w.pick_chat_files(window, cx))),
            )
            .when(!attached && grid.is_some(), |r| {
                r.child(
                    ui::control("chat-columns", Tone::Quiet, Control::Compact)
                        .debug_selector(|| "chat-columns".into())
                        .accessibility_label(crate::i18n::t(
                            "chat.composer.attach_column_names_and_types_to_this",
                        ))
                        .tooltip(crate::i18n::t(
                            "chat.composer.attach_columns_share_names_and_types_only",
                        ))
                        .ml_auto()
                        .rounded_full()
                        .p_0()
                        .w(px(Control::Standard.height()))
                        .flex_shrink_0()
                        .child(
                            icon(icon::TABLE)
                                .size(px(layout::chrome(17.)))
                                .text_color(t.text_muted),
                        )
                        .on_click(cx.listener(|w, _, window, cx| {
                            w.toggle_chat_columns(window, cx);
                        })),
                )
            });
        let controls = row().items_end().child(pickers).when_else(
            self.busy,
            |row| {
                row.child(
                    icon_button("stop-chat", icon::STOP, Tone::Quiet, Control::Standard, t)
                        .debug_selector(|| "stop-chat".into())
                        .rounded(side / 2.)
                        .bg(t.element_active)
                        .accessibility_label(crate::i18n::t("chat.composer.stop_agent"))
                        .tooltip(crate::i18n::t("chat.composer.stop_agent"))
                        .on_click(cx.listener(|w, _, window, cx| {
                            if let Some(chat) = &mut w.chat
                                && chat.busy
                            {
                                chat.session = None;
                                chat.mcp_session = None;
                                chat.pending_script = None;
                                if let Some(turn) = chat.turns.last_mut() {
                                    turn.results.clear();
                                }
                                chat.permission = None;
                                chat.busy = false;
                                chat.error = Some(crate::i18n::t(
                                    "chat.composer.stopped_start_a_new_chat_to_continue",
                                ));
                                chat.input.focus_handle(cx).focus(window, cx);
                                w.end_chat_turn(cx);
                                cx.notify();
                            }
                        })),
                )
            },
            |row| row.child(send),
        );
        let warning = if !access {
            Some(self.access_hint())
        } else if stale {
            Some(crate::i18n::t(
                "chat.composer.return_to_the_attached_result_or_detach",
            ))
        } else {
            model.err()
        };
        let mut pane = div()
            .debug_selector(|| "chat-composer".into())
            .min_w_0()
            .px(px(10.))
            .pt(px(layout::SPACE_MD))
            .pb(px(10.))
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_SM))
            .border_1()
            .rounded(px(20.))
            .child(
                div()
                    .debug_selector(|| "agent-chat-input".into())
                    .min_w_0()
                    .child(
                        Textarea::new(&self.input)
                            .appearance(false)
                            .px(px(6.))
                            .py(px(layout::SPACE_XS))
                            .aria_label(crate::i18n::t("chat.composer.message_to_agent")),
                    )
                    .when(focused && access && !self.pending_files, |field| {
                        self.object_input(field, workspace, profiles, cx)
                    }),
            )
            .children(self.object_chips(t, cx))
            .children(self.file_context(workspace, t, cx))
            .children(context)
            .when(approval, |card| {
                card.child(
                    row()
                        .flex_wrap()
                        .justify_between()
                        .child(database())
                        .child(self.approval_picker(t, cx)),
                )
            });
        if let setup::Model::Custom(input) = &self.model
            && !self.locked()
            && self.installed()
        {
            pane = pane.child(div().debug_selector(|| "chat-model-id".into()).child(
                gpui_component::Sizable::small(
                    Input::new(input).aria_label(crate::i18n::t("chat.composer.custom_model_id_2")),
                ),
            ));
        }
        div()
            .px(px(layout::SPACE_MD))
            .pt(px(layout::SPACE_SM))
            .pb(px(layout::SPACE_LG))
            .min_w_0()
            .flex_shrink_0()
            .child(Surface {
                focused,
                warning: stale || !access,
                theme: t,
                pane: pane
                    .when_some(warning, |pane, hint| {
                        pane.child(
                            div()
                                .px(px(layout::SPACE_XS))
                                .whitespace_normal()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(if stale || !access {
                                    t.danger
                                } else {
                                    t.text_muted
                                })
                                .child(hint),
                        )
                    })
                    .child(controls),
            })
    }
}

// Sample on the workspace so moving the composer into the resizable split
// at the end of the panel slide does not replay its entrance.
pub(super) fn enter(pane: gpui::Div, window: &mut Window, cx: &mut App) -> gpui::Div {
    let enter = Presence::new("composer-enter", true)
        .transition(Transition::new(Duration::from_millis(200)))
        .sample(window, cx)
        .progress;
    pane.when(enter < 1., |pane| {
        pane.relative()
            .top(px(8. * (1. - enter)))
            .opacity(0.55 + 0.45 * enter)
    })
}

#[derive(gpui::IntoElement)]
struct Surface {
    pane: gpui::Div,
    theme: Theme,
    focused: bool,
    warning: bool,
}

impl gpui::RenderOnce for Surface {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = self.theme;
        let focus = transition(
            "composer-focus",
            if self.focused { 1_f32 } else { 0. },
            Transition::new(Duration::from_millis(140)),
            window,
            cx,
        );
        self.pane
            .border_color(if self.warning {
                t.danger.alpha(0.7)
            } else {
                let edge = t.border_strong;
                t.accent
                    .over(theme::color::Srgb::new(edge.r, edge.g, edge.b), focus)
                    .alpha(edge.a + (0.42 - edge.a) * focus)
            })
            .when_else(
                t.is_glass,
                |card| card.bg(t.data_glass()),
                |card| {
                    let top = t.accent.over(t.overlay, 0.018 + 0.037 * focus);
                    let bottom = t.bg.over(t.overlay, 0.38);
                    card.shadow_lg().bg(gpui::linear_gradient(
                        155.,
                        gpui::linear_color_stop(top, 0.),
                        gpui::linear_color_stop(bottom, 1.),
                    ))
                },
            )
    }
}

// Preserve unfamiliar IDs verbatim. Common CLI slugs double as the only
// version information available when the provider omits a display name.
fn model_name(name: &str) -> String {
    if !acp::valid_model(name) {
        return one_line(&ui::visible(name).display);
    }
    if let Some(tail) = name.strip_prefix("gpt-") {
        let mut parts = tail.split('-');
        let mut label = format!("GPT-{}", parts.next().unwrap_or_default());
        for part in parts {
            label.push(' ');
            label.push_str(if part == "codex" { "Codex" } else { part });
        }
        return label;
    }
    if let Some(tail) = name.strip_prefix("claude-") {
        let mut parts = tail.split('-');
        let family = match parts.next() {
            Some("sonnet") => "Sonnet",
            Some("haiku") => "Haiku",
            Some("opus") => "Opus",
            _ => return name.to_owned(),
        };
        let mut label = crate::i18n::tf("chat.composer.claude", &[("family", &family)]);
        if let Some(major) = parts.next() {
            label.push_str(&format!(" {major}"));
            for part in parts {
                let sep = if part.len() <= 2 && part.parse::<u8>().is_ok() {
                    '.'
                } else {
                    ' '
                };
                label.push(sep);
                label.push_str(part);
            }
        }
        return label;
    }
    name.to_owned()
}

impl Workspace {
    pub(in crate::workspace) fn toggle_chat_columns(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let revision = self.shared_grid(cx).map(ResultGrid::fetched_revision);
        if let Some(chat) = &mut self.chat {
            chat.attachment = if chat.attachment.is_some() {
                None
            } else {
                revision
            };
            chat.input.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_keep_the_version_without_inventing_one_for_aliases() {
        assert_eq!(model_name("gpt-5.4-mini"), "GPT-5.4 mini");
        assert_eq!(model_name("gpt-5.3-codex"), "GPT-5.3 Codex");
        assert_eq!(
            model_name("claude-opus-4-5-20251101"),
            "Claude Opus 4.5 20251101"
        );
        assert_eq!(model_name("Claude Haiku"), "Claude Haiku");
        assert_eq!(model_name("vendor/my-model:1.3"), "vendor/my-model:1.3");
    }
}
