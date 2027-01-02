//! The modal surfaces: the connection form, the palette, the confirmations.
//!
//! These were methods on `Workspace` in main.rs. Rust lets one inherent
//! impl live in as many modules as it has concerns; they moved out whole.

use std::path::Path;
use std::time::Duration;

use gpui::{Animation, AnimationExt, Div, PathPromptOptions, StyledText, ease_out_quint};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Textarea;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::spinner::Spinner;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, Sizable};

use super::agent::{approval_facts, visibility_facts};
use super::folders::{DragLabel, DragShortcut};
use super::welcome::{self, Part, Pose};
use super::*;
use crate::actions::{ConfirmDialog, NextDialogButton, PreviousDialogButton, TickDialogBox};
use crate::agent::result::Total;
use crate::connection_form::{
    ConnectionTest, K8sCache, K8sDiscovery, Reported, SecretField, Transport, dialects,
    suggested_dialect,
};
use crate::db::proxy::ProxyKind;
use crate::db::{CloudSqlIp, K8sResourceKind, PasswordPreset, SslMode};
use crate::explorer::{
    ExplorerLeaf, FILES_GROUP, FilesOrder, Landing, Member, PINNED_GROUP, Pin, Shortcut,
    ShortcutDatabase, Shortcuts, is_schema_row, landing, relation_copies, saved_query,
};
use crate::icons::{queries_group_icon, saved_query_icon};
use crate::palette::{Crumb, K8sPicker};
use crate::scroller::{SmoothScrollable, smooth_scoped};
use crate::session::{Depth, PendingDelete};
use crate::sidebar::{NodeAction, NodeKind, SelectedNode, SelectionAction, node_actions};
use crate::sql::{Destructive, Stop};
use crate::ui::{
    Status, button_inked, code_lines, code_lines_visible, dot, raised_card, row_icon_tinted,
    size_fact,
};

struct K8sLoad<K, T> {
    key_now: fn(&crate::connection_form::ConnectionForm, &App) -> Option<K>,
    cache: fn(&mut crate::connection_form::ConnectionForm) -> &mut Option<K8sCache<K, T>>,
    fetch: fn(&K) -> Result<T, String>,
    on_loaded: fn(&mut Workspace, &mut Window, &mut Context<Workspace>),
}

impl Workspace {
    pub(crate) fn render_connection_form(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = popup_theme(cx);
        let form = self
            .form
            .as_ref()
            .expect("form is rendered only while open");
        // Scoped to the profile being edited, or "new", so switching from
        // editing one profile to another (or to a fresh connection) doesn't
        // open on the last profile's scroll offset.
        let scope = form.editing.as_deref().unwrap_or("new");
        let viewport = window.viewport_size();
        let width = layout::FORM_WIDTH
            .min(viewport.width.as_f32() - 2. * layout::SPACE_LG)
            .max(0.);
        // On short windows reclaim the outer margins before a long error
        // can crowd out the fields or push the action row below the card.
        let available = viewport.height.as_f32() - layout::TITLEBAR_HEIGHT;
        let compact =
            available - 2. * layout::FORM_TOP < layout::chrome(6. * layout::FORM_ROW_HEIGHT);
        let top = if compact {
            layout::SPACE_SM
        } else {
            layout::FORM_TOP
        };
        let tallest = (available - 2. * top).max(0.);
        let elapsed = if cx.reduce_motion() {
            f32::INFINITY
        } else {
            form.opened.elapsed().as_secs_f32() * 1000.
        };
        if elapsed < welcome::form_entrance_ms(form.backdrop_shown) {
            window.request_animation_frame();
        }
        let backdrop = if form.backdrop_shown {
            Pose {
                opacity: 1.,
                offset: 0.,
            }
        } else {
            welcome::pose(Part::Backdrop, false, elapsed)
        };

        div()
            .relative()
            .size_full()
            .children(welcome::backdrop(*theme(cx), viewport, backdrop))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(top))
                    .child(
                        welcome::posed(div().relative(), welcome::pose(Part::Form, false, elapsed))
                            .flex_shrink_0()
                            .debug_selector(|| "connection-card".into())
                            .w(px(width))
                            .max_h(px(tallest))
                            .flex()
                            .flex_col()
                            .text_size(px(layout::chrome(layout::TEXT_MD)))
                            .text_color(t.text)
                            .border_1()
                            .border_color(t.border_strong)
                            .rounded(px(layout::RADIUS_CARD))
                            .map(|card| ui::raised_card(card, t))
                            .overflow_hidden()
                            .child(self.render_form_header(t, cx))
                            // The header and the footer stay put; only the
                            // sections scroll, once the window is too short for
                            // them.
                            .child(
                                div()
                                    .id("connection-form-scroll")
                                    .flex_shrink(1.)
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .smooth_scroll(&smooth_scoped(
                                        "connection-form-scroll",
                                        scope,
                                        cx,
                                    ))
                                    .children(self.driver_prompt(form.target(), None, t, cx))
                                    .child(self.render_form_sections(t, window, cx)),
                            )
                            .child(self.render_form_footer(compact, t, cx)),
                    ),
            )
    }

    /// The engine's logo, what the connection is called, where it points, and
    /// the way to another engine or out.
    fn render_form_header(&self, t: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        let target = form.target();
        let brand = theme::engine_brand(target.engine, t, &t.logo_planes());
        let title = match form.name.read(cx).value().trim() {
            "" if form.editing.is_some() => crate::i18n::t("forms.edit_connection").to_string(),
            "" => crate::i18n::t("welcome.new_connection_label").to_string(),
            name => name.to_string(),
        };
        let mono = fonts(cx).family(FontSlot::Editor).clone();
        let close = match ui::chord_hint("show_editor", &self.settings.custom_keybindings) {
            hint if hint.is_empty() => crate::i18n::t("palette.close").to_string(),
            hint => crate::i18n::tf("settings_panel.close", &[("hint", &hint)]),
        };
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_MD))
            .pl(px(layout::FORM_PADDING))
            .pr(px(layout::SPACE_LG))
            .py(px(layout::SPACE_LG))
            .child(
                div()
                    .flex_shrink_0()
                    .size(px(layout::chrome(layout::FORM_LOGO_TILE)))
                    .rounded(px(layout::RADIUS_PANEL))
                    .bg(brand.alpha(layout::ACCENT_WASH))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon(target.logo())
                            .size(px(layout::chrome(layout::FORM_LOGO_SIZE)))
                            .text_color(brand),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SETTINGS_DESCRIPTION_GAP))
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(layout::chrome(layout::FORM_TITLE_SIZE)))
                            .line_height(px(layout::chrome(layout::FORM_TITLE_LINE)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .children(form.summary(cx).map(|summary| {
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_family(mono)
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text_faint)
                            .child(summary)
                    })),
            )
            // The engine decides which fields the form even has. There are
            // too many to scan in a menu, so it opens the searchable palette.
            .child(
                ui::control("form-engine", Tone::Quiet, Control::Standard)
                    .px(px(layout::SPACE_SM))
                    .border_1()
                    .border_color(t.border)
                    .tooltip(crate::i18n::t("form.change_engine"))
                    .accessibility_label(crate::i18n::tf(
                        "forms.change_engine",
                        &[("target_label", &(target.label()))],
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(layout::SPACE_SM))
                            .text_size(px(layout::chrome(layout::TEXT_MD)))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(t.text)
                            .child(
                                icon(target.logo())
                                    .size(px(layout::chrome(layout::ICON_SIZE)))
                                    .text_color(brand),
                            )
                            .child(target.label())
                            .child(
                                icon(icon::CHOOSE)
                                    .size(px(layout::chrome(layout::ICON_SIZE)))
                                    .text_color(t.text_faint),
                            ),
                    )
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.open_palette(PaletteMode::Engine, window, cx);
                    })),
            )
            .child(
                icon_button("close-form", icon::CLOSE, Tone::Quiet, Control::Standard, t)
                    .debug_selector(|| "close-connection".into())
                    .accessibility_label(crate::i18n::t("forms.close_connection_form"))
                    .tooltip(close)
                    .on_click(cx.listener(|workspace, _, _, cx| workspace.close_form(cx))),
            )
    }

    /// Where the connection goes, how it gets there safely, and what it may
    /// do once there: each a well of rows.
    fn render_form_sections(
        &self,
        t: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        let mono = fonts(cx).family(FontSlot::Editor).clone();
        let mono_field = |input: &Entity<InputState>| bare(input).font_family(mono.clone());
        let fields = form.target().fields();

        let mut connection = Vec::new();
        // Snowflake has no connection URL, and a file is its own field:
        // `Target::fields()` is where that is decided, not a match on the
        // engine here.
        if fields == Fields::Server {
            connection.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .min_h(px(layout::chrome(layout::FORM_ROW_HEIGHT)))
                    .px(px(layout::SPACE_LG))
                    .child(
                        icon(icon::LINK)
                            .size(px(layout::chrome(layout::ICON_SIZE)))
                            .text_color(t.text_faint),
                    )
                    .child(div().flex_1().min_w_0().child(mono_field(&form.url)))
                    .into_any_element(),
            );
        }
        connection.push(
            field_row(
                "name",
                crate::i18n::t("form.name"),
                &form.name,
                bare(&form.name),
                t,
            )
            .into_any_element(),
        );
        match fields {
            Fields::File => {
                let locations = form.file_locations();
                if locations.len() > 1 {
                    let choices =
                        locations
                            .into_iter()
                            .enumerate()
                            .map(|(index, (label, target))| {
                                ui::segmented_choice(
                                    ("file-location", index),
                                    label,
                                    target == form.target(),
                                    true,
                                    t,
                                )
                                .debug_selector(move || format!("file-location-{index}"))
                                .on_click(cx.listener(
                                    move |workspace, _, _, cx| {
                                        if let Some(form) = &mut workspace.form {
                                            form.set_target(target);
                                            cx.notify();
                                        }
                                    },
                                ))
                            });
                    connection.push(
                        ui::option_row(
                            crate::i18n::t("forms.location"),
                            form.file_hint(),
                            ui::segmented(t).children(choices),
                            t,
                        )
                        .into_any_element(),
                    );
                }
                if form.ssh_file() {
                    for (id, label, input) in [
                        (
                            "file-host",
                            crate::i18n::t("forms.ssh_host"),
                            &form.file_host,
                        ),
                        (
                            "remote-path",
                            crate::i18n::t("forms.remote_file"),
                            &form.remote_path,
                        ),
                    ] {
                        connection.push(
                            field_row(id, label, input, mono_field(input), t).into_any_element(),
                        );
                    }
                } else {
                    connection.push(
                        field_row(
                            "path",
                            crate::i18n::t("form.database_file"),
                            &form.path,
                            mono_field(&form.path).disabled(form.creating_database.is_some()),
                            t,
                        )
                        .child(
                            browse_button("browse-path", &form.path, t, cx)
                                .disabled(form.creating_database.is_some()),
                        )
                        .into_any_element(),
                    );
                    if form.target().can_create_database_file() {
                        let (title, detail) = if form.temporary_database(cx) {
                            (
                                crate::i18n::t("forms.temporary_database"),
                                crate::i18n::t(
                                    "forms.tables_created_here_disappear_when_you_disconnect",
                                ),
                            )
                        } else {
                            (
                                crate::i18n::t("forms.database_on_disk"),
                                crate::i18n::t("forms.committed_changes_are_saved_in_this_file"),
                            )
                        };
                        let busy = form.creating_database.is_some();
                        connection.push(
                            ui::option_row(
                                title,
                                Some(detail.into()),
                                button_inked(
                                    "create-database-file",
                                    crate::i18n::t("forms.create_new_database"),
                                    Tone::Quiet,
                                    Control::Standard,
                                    if busy { t.text_faint } else { t.accent },
                                )
                                .debug_selector(|| "create-database-file".into())
                                .accessibility_label(crate::i18n::t("forms.create_new_database_2"))
                                .tooltip(crate::i18n::t(
                                    "forms.create_an_empty_database_file_and_select",
                                ))
                                .disabled(busy)
                                .on_click(cx.listener(Self::create_database_file)),
                                t,
                            )
                            .into_any_element(),
                        );
                    }
                }
            }
            // No encryption row: the transport is HTTPS and always verified,
            // so there is no choice to show. No password either; the key
            // file is the credential.
            Fields::Account => {
                for (id, label, input, monospace) in [
                    (
                        "account",
                        crate::i18n::t("form.account"),
                        &form.account,
                        false,
                    ),
                    ("user", crate::i18n::t("form.user"), &form.user, false),
                    (
                        "private-key",
                        crate::i18n::t("form.private_key_file"),
                        &form.private_key,
                        true,
                    ),
                    (
                        "database",
                        crate::i18n::t("form.database"),
                        &form.database,
                        false,
                    ),
                    (
                        "warehouse",
                        crate::i18n::t("form.warehouse"),
                        &form.warehouse,
                        false,
                    ),
                    ("role", crate::i18n::t("form.role"), &form.role, false),
                    // Last, because it is nearly always blank: the account
                    // names its own host.
                    ("host", crate::i18n::t("form.host"), &form.host, false),
                ] {
                    let control = if monospace {
                        mono_field(input)
                    } else {
                        bare(input)
                    };
                    connection.push(
                        field_row(id, label, input, control, t)
                            .when(id == "private-key", |row| {
                                row.child(browse_button("browse-private-key", input, t, cx))
                            })
                            .into_any_element(),
                    );
                    if id == "database" {
                        connection.extend(self.only_database_row(form, t, cx));
                    }
                }
            }
            Fields::Warehouse => {
                connection.extend(
                    [
                        field_row(
                            "host",
                            crate::i18n::t("forms.workspace_host"),
                            &form.host,
                            bare(&form.host),
                            t,
                        ),
                        field_row(
                            "warehouse",
                            crate::i18n::t("forms.warehouse_id"),
                            &form.warehouse,
                            bare(&form.warehouse),
                            t,
                        ),
                        field_row(
                            "database",
                            crate::i18n::t("forms.catalog"),
                            &form.database,
                            bare(&form.database),
                            t,
                        ),
                    ]
                    .map(IntoElement::into_any_element),
                );
                connection.extend(self.only_database_row(form, t, cx));
                connection.push(
                    field_row(
                        "password",
                        crate::i18n::t("forms.access_token"),
                        &form.password,
                        secret_field(form, SecretField::Password, t, cx),
                        t,
                    )
                    .into_any_element(),
                );
            }
            Fields::Server => {
                // An SRV name takes no port: its records name each server's
                // own.
                let srv = form.srv && form.engine.resolves_srv();
                connection.push(
                    field_row(
                        "host",
                        crate::i18n::t("form.host"),
                        &form.host,
                        bare(&form.host),
                        t,
                    )
                    .when(!srv, |row| row.child(port_field(&form.port, t)))
                    .into_any_element(),
                );
                if form.engine.resolves_srv() {
                    connection.push(
                        ui::option_row(
                            crate::i18n::t("form.srv_host"),
                            Some(crate::i18n::t("forms.the_host_is_a_dns_name_whose").into()),
                            ui::switch("srv-host", form.srv, t).on_click(cx.listener(
                                |workspace, _, window, cx| {
                                    if let Some(form) = &mut workspace.form {
                                        form.srv = !form.srv;
                                        // The port going takes the focus with it.
                                        if form.srv && form.port.focus_handle(cx).is_focused(window)
                                        {
                                            form.needs_focus = Some(form.host.clone());
                                        }
                                        form.error = None;
                                        form.test = None;
                                        cx.notify();
                                    }
                                },
                            )),
                            t,
                        )
                        .into_any_element(),
                    );
                }
                let from_command = form.typed_password_command(cx).is_some();
                let password_input = if from_command {
                    bare(&form.password).disabled(true)
                } else {
                    secret_field(form, SecretField::Password, t, cx)
                };
                connection.push(
                    field_row(
                        "database",
                        crate::i18n::t("form.database"),
                        &form.database,
                        bare(&form.database),
                        t,
                    )
                    .into_any_element(),
                );
                connection.extend(self.only_database_row(form, t, cx));
                let aws_iam = form.uses_aws_iam(cx);
                if form.target().takes_aws_iam() {
                    connection.push(
                        ui::option_row(
                            crate::i18n::t("forms.authentication"),
                            Some(
                                match aws_iam {
                                    true => crate::i18n::t(
                                        "forms.signed_with_aws_credentials_which_the_aws",
                                    ),
                                    false => crate::i18n::t(
                                        "forms.a_user_and_password_or_whatever_mechanism",
                                    ),
                                }
                                .into(),
                            ),
                            self.authentication_dropdown(aws_iam, cx),
                            t,
                        )
                        .into_any_element(),
                    );
                }
                if aws_iam {
                    if form.aws_profiles.is_none() && !form.aws_profiles_loading {
                        let workspace = cx.entity().downgrade();
                        cx.defer(move |cx| {
                            let _ = workspace
                                .update(cx, |workspace, cx| workspace.load_aws_profiles(cx));
                        });
                    }
                    connection.extend([
                        field_row(
                            "aws-profile",
                            crate::i18n::t("form.aws_profile"),
                            &form.aws_profile,
                            bare(&form.aws_profile),
                            t,
                        )
                        .child(self.aws_profile_picker(t, cx))
                        .into_any_element(),
                        field_row(
                            "aws-region",
                            crate::i18n::t("form.aws_region"),
                            &form.aws_region,
                            bare(&form.aws_region),
                            t,
                        )
                        .into_any_element(),
                    ]);
                } else {
                    connection.extend(
                        [
                            field_row(
                                "user",
                                crate::i18n::t("form.user"),
                                &form.user,
                                bare(&form.user),
                                t,
                            ),
                            field_row(
                                "password",
                                crate::i18n::t("form.password"),
                                &form.password,
                                password_input,
                                t,
                            ),
                        ]
                        .map(IntoElement::into_any_element),
                    );
                }
                if form.engine.takes_service() {
                    connection.push(
                        field_row(
                            "service",
                            crate::i18n::t("form.service"),
                            &form.service,
                            bare(&form.service),
                            t,
                        )
                        .into_any_element(),
                    );
                }
                if form.engine.takes_options() {
                    connection.push(
                        field_row(
                            "options",
                            crate::i18n::t("form.options"),
                            &form.options,
                            mono_field(&form.options),
                            t,
                        )
                        .into_any_element(),
                    );
                }
            }
            // The address is the driver's, inside the string, so there is no
            // host or database of DBDelve's to draw, and no URL to fill them.
            Fields::ConnectionString => {
                connection.push(
                    field_row(
                        "connection",
                        crate::i18n::t("form.section.connection"),
                        &form.connection,
                        mono_field(&form.connection),
                        t,
                    )
                    .into_any_element(),
                );
                // Under the string it reads, since an edit there is what
                // changes it; the switch is further down.
                if let Some(line) = form.tunnel_line(cx) {
                    let (text, color) = match line {
                        Ok(text) => (text, t.text_muted),
                        Err(text) => (text, t.danger),
                    };
                    connection.push(
                        div()
                            .px(px(layout::SPACE_LG))
                            .py(px(layout::SPACE_SM))
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(color)
                            .child(text)
                            .into_any_element(),
                    );
                }
                connection.extend(
                    [
                        field_row(
                            "user",
                            crate::i18n::t("form.user"),
                            &form.user,
                            bare(&form.user),
                            t,
                        ),
                        field_row(
                            "password",
                            crate::i18n::t("form.password"),
                            &form.password,
                            if form.typed_password_command(cx).is_some() {
                                bare(&form.password).disabled(true)
                            } else {
                                secret_field(form, SecretField::Password, t, cx)
                            },
                            t,
                        ),
                    ]
                    .map(IntoElement::into_any_element),
                );
                connection.push(
                    ui::option_row(
                        crate::i18n::t("form.sql_dialect"),
                        Some(
                            crate::i18n::t("forms.how_dbdelve_writes_sql_for_this_connection")
                                .into(),
                        ),
                        self.dialect_dropdown(cx),
                        t,
                    )
                    .into_any_element(),
                );
                connection.extend(self.dialect_suggestion(t, cx));
            }
        }

        // Shown for every engine that takes one rather than only once
        // typed, so no row leaves the screen with the focus in it.
        if form.target().takes_password_command() {
            connection.push(
                field_row(
                    "password-command",
                    crate::i18n::t("form.password_command"),
                    &form.password_command,
                    mono_field(&form.password_command),
                    t,
                )
                .children(self.password_presets_menu(t, cx))
                .into_any_element(),
            );
            let notes = form.password_preset_notes(cx);
            if !notes.is_empty() {
                connection.push(
                    div()
                        .debug_selector(|| "password-preset-notes".into())
                        .flex()
                        .flex_col()
                        .gap(px(layout::SPACE_XS))
                        .px(px(layout::SPACE_LG))
                        .py(px(layout::SPACE_SM))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text_muted)
                        .children(notes)
                        .into_any_element(),
                );
            }
            connection.push(
                ui::option_row(
                    crate::i18n::t("form.expires_after"),
                    Some(crate::i18n::t("forms.how_long_the_command_s_password_is").into()),
                    seconds_field(&form.password_expires, t),
                    t,
                )
                .into_any_element(),
            );
        }

        let mut security = Vec::new();
        if fields == Fields::Server {
            security.push(
                ui::option_row(
                    crate::i18n::t("form.encryption"),
                    // Five words do not say which ones check who answered,
                    // and that is the whole difference between them.
                    Some(form.encryption_explanation(cx).into()),
                    self.sslmode_dropdown(cx),
                    t,
                )
                .into_any_element(),
            );
            // Only where it is consulted: with no service, a certificate file
            // on `require` changes nothing, and a field that changes nothing
            // reads as though it does. Beside a service it makes `require`
            // check, and the service may be what sets a verifying mode.
            if form.shows_root_certificate(cx) {
                let browse =
                    browse_button("browse-root-certificate", &form.root_certificate, t, cx);
                security.push(
                    field_row(
                        "root-certificate",
                        if form.uses_oracle_wallet() {
                            crate::i18n::t("forms.wallet_directory")
                        } else {
                            crate::i18n::t("form.root_certificate")
                        },
                        &form.root_certificate,
                        mono_field(&form.root_certificate),
                        t,
                    )
                    .child(if form.uses_oracle_wallet() {
                        browse.tooltip(crate::i18n::t("forms.choose_a_directory"))
                    } else {
                        browse
                    })
                    .into_any_element(),
                );
            }
            if form.shows_client_certificate() {
                for (id, browse, label, input) in [
                    (
                        "client-certificate",
                        "browse-client-certificate",
                        crate::i18n::t("forms.client_certificate"),
                        &form.client_certificate,
                    ),
                    (
                        "client-key",
                        "browse-client-key",
                        crate::i18n::t("forms.client_key"),
                        &form.client_key,
                    ),
                ] {
                    security.push(
                        field_row(id, label, input, mono_field(input), t)
                            .child(browse_button(browse, input, t, cx))
                            .into_any_element(),
                    );
                }
            }
        }
        // A connection string's TLS is the driver's, in its own keys, so it
        // has the tunnel and no Encryption row.
        if matches!(fields, Fields::Server | Fields::ConnectionString) {
            // Host and Port are the far end of the forward, which is easy to
            // read as this machine's view of the network.
            let socket = form.target().reaches_socket_over_ssh();
            let hint = match form.active_transport() {
                Transport::Ssm => {
                    crate::i18n::t("forms.connect_through_an_aws_managed_instance_database")
                }
                Transport::Ssh => crate::i18n::t("forms.connect_through_an_ssh_host_database_host"),
                Transport::Proxy => crate::i18n::t("forms.connect_through_a_socks5_or_http_proxy"),
                Transport::Kubernetes => {
                    crate::i18n::t("forms.forward_a_local_ephemeral_port_to_a")
                }
                Transport::CloudSql => {
                    crate::i18n::t("forms.connect_through_google_s_cloud_sql_auth")
                }
                Transport::Direct => crate::i18n::t("forms.connect_directly_to_the_database"),
            };
            let help = |text: &'static str| {
                div()
                    .px(px(layout::SPACE_LG))
                    .pb(px(layout::SPACE_MD))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(text)
            };
            let choices = Transport::ALL
                .into_iter()
                .enumerate()
                .filter(|(_, transport)| transport.offered(form.target()))
                .map(|(index, transport)| {
                    let label = transport.label();
                    let selected = form.active_transport() == transport;
                    ui::segmented_choice(("tunnel-kind", index), label, selected, true, t)
                        .debug_selector(move || {
                            if transport == Transport::Ssh {
                                "ssh-tunnel".into()
                            } else {
                                format!("tunnel-kind-{index}")
                            }
                        })
                        .on_click(cx.listener(move |workspace, _, _, cx| {
                            if let Some(form) = &mut workspace.form {
                                let prev = form.active_transport();
                                form.transport = transport;
                                form.error = None;
                                form.test = None;
                                form.needs_focus = Some(match transport {
                                    Transport::Ssh => form.ssh_host.clone(),
                                    Transport::Ssm => form.ssm_target.clone(),
                                    Transport::Proxy => form.proxy_host.clone(),
                                    Transport::Kubernetes => form.k8s_context.clone(),
                                    Transport::CloudSql => form.cloud_sql_instance.clone(),
                                    Transport::Direct => {
                                        if form.target().fields() == Fields::Server {
                                            if matches!(
                                                prev,
                                                Transport::Kubernetes | Transport::CloudSql
                                            ) {
                                                form.host.clone()
                                            } else {
                                                form.password.clone()
                                            }
                                        } else {
                                            form.connection.clone()
                                        }
                                    }
                                });
                                cx.notify();
                            }
                        }))
                });
            security.push(
                div()
                    .flex()
                    .flex_col()
                    .child(ui::option_row(
                        crate::i18n::t("form.tunnel"),
                        None,
                        ui::segmented(t).children(choices),
                        t,
                    ))
                    .child(help(hint))
                    .into_any_element(),
            );
            if form.active_transport() == Transport::Ssm {
                if form.ssm_dependencies.is_none() && !form.ssm_checking {
                    let workspace = cx.entity().downgrade();
                    cx.defer(move |cx| {
                        let _ = workspace
                            .update(cx, |workspace, cx| workspace.check_ssm_dependencies(cx));
                    });
                }
                security.push(self.render_ssm_setup(t, cx).into_any_element());
                for (index, (id, label, input)) in [
                    (
                        "ssm-target",
                        crate::i18n::t("form.target_instance"),
                        &form.ssm_target,
                    ),
                    (
                        "ssm-profile",
                        crate::i18n::t("form.aws_profile"),
                        &form.ssm_profile,
                    ),
                    (
                        "ssm-region",
                        crate::i18n::t("form.aws_region"),
                        &form.ssm_region,
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    let row = nested_field_row(0.0, id, label, input, bare(input), t);
                    security.push(revealed(row, "ssm-reveal", index, !cx.reduce_motion()));
                }
                security.push(
                    div()
                        .flex()
                        .px(px(layout::SPACE_LG))
                        .py(px(layout::SPACE_SM))
                        .child(
                            button(
                                "ssm-advanced",
                                if form.ssm_advanced {
                                    crate::i18n::t("forms.advanced")
                                } else {
                                    crate::i18n::t("forms.advanced_2")
                                },
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .px(px(layout::SPACE_XS))
                            .debug_selector(|| "ssm-advanced".into())
                            .on_click(cx.listener(
                                |workspace, _, _, cx| {
                                    if let Some(form) = &mut workspace.form {
                                        form.ssm_advanced = !form.ssm_advanced;
                                        if !form.ssm_advanced {
                                            form.needs_focus = Some(form.ssm_target.clone());
                                        }
                                        cx.notify();
                                    }
                                },
                            )),
                        )
                        .into_any_element(),
                );
                if form.ssm_advanced {
                    for (index, (id, label, input)) in [
                        (
                            "ssm-aws-cli",
                            crate::i18n::t("forms.aws_cli_path"),
                            &form.ssm_aws_cli,
                        ),
                        (
                            "ssm-plugin",
                            crate::i18n::t("forms.plugin_path"),
                            &form.ssm_plugin,
                        ),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let found = form
                            .ssm_dependencies
                            .as_ref()
                            .map(|results| &results[index]);
                        let row = div()
                            .debug_selector(move || format!("ssm-executable-{index}"))
                            .child(
                                nested_field_row(0.0, id, label, input, bare(input), t)
                                    .min_h(px(layout::chrome(layout::CONTROL_HEIGHT)))
                                    .child(browse_button(
                                        if index == 0 {
                                            "browse-aws-cli"
                                        } else {
                                            "browse-ssm-plugin"
                                        },
                                        input,
                                        t,
                                        cx,
                                    )),
                            );
                        use crate::db::ssm::dependencies::Status;
                        let detail = match found {
                            _ if form.ssm_checking => crate::i18n::t("forms.detecting").to_owned(),
                            None => crate::i18n::t("forms.detecting").to_owned(),
                            Some(Status::Found(path)) => {
                                crate::i18n::tf("forms.detected", &[("path", &(path.display()))])
                            }
                            Some(Status::Missing) => {
                                crate::i18n::t("forms.not_detected").to_owned()
                            }
                            Some(Status::WrongExecutable(_)) => {
                                crate::i18n::t("forms.wrong_executable").to_owned()
                            }
                            // Unavailable, and any status a newer ssm-tunnel adds.
                            Some(_) => crate::i18n::t("forms.couldn_t_run_executable").to_owned(),
                        };
                        let row = row.child(
                            div()
                                .debug_selector({
                                    let detail = detail.clone();
                                    move || format!("ssm-path-{index}: {detail}")
                                })
                                .px(px(layout::SPACE_LG))
                                .pb(px(layout::SPACE_SM))
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(detail),
                        );
                        security.push(row.into_any_element());
                    }
                    security.push(
                        help(crate::i18n::t(
                            "forms.paths_are_optional_leave_blank_to_use",
                        ))
                        .pt(px(layout::SPACE_MD))
                        .into_any_element(),
                    );
                }
            }
            if form.active_transport() == Transport::Ssh {
                let reveal = !cx.reduce_motion();
                let nested = |id: &'static str,
                              label: &'static str,
                              input: &Entity<InputState>,
                              control: Input| {
                    nested_field_row(layout::SPACE_MD, id, label, input, control, t)
                };
                let mut rows = vec![
                    nested(
                        "ssh-host",
                        crate::i18n::t("forms.ssh_host"),
                        &form.ssh_host,
                        bare(&form.ssh_host),
                    )
                    .child(port_field(&form.ssh_port, t)),
                    nested(
                        "ssh-user",
                        crate::i18n::t("connection_form.ssh_user"),
                        &form.ssh_user,
                        bare(&form.ssh_user),
                    ),
                    nested(
                        "ssh-password",
                        crate::i18n::t("forms.ssh_password"),
                        &form.ssh_password,
                        secret_field(form, SecretField::SshPassword, t, cx),
                    ),
                    nested(
                        "identity-file",
                        crate::i18n::t("forms.identity_file"),
                        &form.ssh_identity_file,
                        mono_field(&form.ssh_identity_file),
                    )
                    .child(browse_button(
                        "browse-identity-file",
                        &form.ssh_identity_file,
                        t,
                        cx,
                    )),
                    nested(
                        "ssh-passphrase",
                        crate::i18n::t("forms.key_passphrase"),
                        &form.ssh_passphrase,
                        secret_field(form, SecretField::SshPassphrase, t, cx),
                    ),
                ];
                if socket {
                    rows.push(
                        div()
                            .child(nested(
                                "ssh-run-as",
                                crate::i18n::t("forms.run_as"),
                                &form.ssh_run_as,
                                bare(&form.ssh_run_as),
                            ))
                            .child(help(crate::i18n::t("forms.for_a_unix_socket_host_such_as"))),
                    );
                }
                security.extend(
                    rows.into_iter()
                        .enumerate()
                        .map(|(index, row)| revealed(row, "ssh-reveal", index, reveal)),
                );
            }
            if form.active_transport() == Transport::Proxy {
                let kinds = [
                    (ProxyKind::Socks5, "SOCKS5"),
                    (ProxyKind::HttpConnect, "HTTP"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (kind, label))| {
                    ui::segmented_choice(
                        ("proxy-kind", index),
                        label,
                        form.proxy_kind == kind,
                        true,
                        t,
                    )
                    .debug_selector(move || format!("proxy-kind-{index}"))
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.proxy_kind = kind;
                            form.error = None;
                            form.test = None;
                            cx.notify();
                        }
                    }))
                });
                let nested = |id: &'static str,
                              label: &'static str,
                              input: &Entity<InputState>,
                              control: Input| {
                    nested_field_row(layout::SPACE_MD, id, label, input, control, t)
                };
                // Laid out as the field rows under it, since it has no input
                // for `nested_field_row` to focus.
                let kind_row = div()
                    .flex()
                    .items_center()
                    .min_h(px(layout::chrome(layout::FORM_ROW_HEIGHT)))
                    .px(px(layout::SPACE_LG))
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(layout::FORM_LABEL_WIDTH))
                            .pl(px(layout::SPACE_MD))
                            .text_color(t.text_muted)
                            .child(crate::i18n::t("forms.proxy_type")),
                    )
                    .child(ui::segmented(t).children(kinds));
                let rows = [
                    kind_row,
                    nested(
                        "proxy-host",
                        crate::i18n::t("forms.proxy_host"),
                        &form.proxy_host,
                        bare(&form.proxy_host),
                    )
                    .child(port_field(&form.proxy_port, t)),
                    nested(
                        "proxy-user",
                        crate::i18n::t("forms.proxy_user"),
                        &form.proxy_user,
                        bare(&form.proxy_user),
                    ),
                    nested(
                        "proxy-password",
                        crate::i18n::t("forms.proxy_password"),
                        &form.proxy_password,
                        secret_field(form, SecretField::ProxyPassword, t, cx),
                    ),
                ];
                let reveal = !cx.reduce_motion();
                security.extend(
                    rows.into_iter()
                        .enumerate()
                        .map(|(index, row)| revealed(row, "proxy-reveal", index, reveal)),
                );
            }
            if form.active_transport() == Transport::Kubernetes {
                let need_contexts = form.k8s_contexts_state(cx).is_none();
                let need_namespaces =
                    form.k8s_namespace_key(cx).is_some() && form.k8s_namespaces_state(cx).is_none();
                let need_resources =
                    form.k8s_resource_key(cx).is_some() && form.k8s_resources_state(cx).is_none();
                if need_contexts || need_namespaces || need_resources {
                    cx.defer_in(window, |workspace, window, cx| {
                        workspace.sync_k8s_discovery(true, None, window, cx);
                    });
                }

                let reveal = !cx.reduce_motion();
                let nested = |id: &'static str,
                              label: &'static str,
                              input: &Entity<InputState>,
                              control: Input| {
                    nested_field_row(layout::SPACE_MD, id, label, input, control, t)
                };

                let context_row = nested(
                    "k8s-context",
                    crate::i18n::t("forms.cluster"),
                    &form.k8s_context,
                    bare(&form.k8s_context),
                )
                .child(
                    icon_button(
                        "k8s-pick-context",
                        icon::CHEVRON_DOWN,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .ml(px(layout::SPACE_SM))
                    .tooltip(crate::i18n::t("forms.choose_kube_context"))
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.sync_k8s_discovery(false, Some(K8sPicker::Context), window, cx);
                        workspace.open_palette(PaletteMode::K8s(K8sPicker::Context), window, cx);
                    })),
                );

                let namespace_row = nested(
                    "k8s-namespace",
                    crate::i18n::t("forms.namespace"),
                    &form.k8s_namespace,
                    bare(&form.k8s_namespace),
                )
                .child(
                    icon_button(
                        "k8s-pick-namespace",
                        icon::CHEVRON_DOWN,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .ml(px(layout::SPACE_SM))
                    .tooltip(crate::i18n::t("forms.choose_namespace"))
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.sync_k8s_discovery(false, Some(K8sPicker::Namespace), window, cx);
                        workspace.open_palette(PaletteMode::K8s(K8sPicker::Namespace), window, cx);
                    })),
                );

                let kinds = K8sResourceKind::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(index, kind)| {
                        ui::segmented_choice(
                            ("k8s-kind", index),
                            kind.label(),
                            form.k8s_resource_kind == kind,
                            true,
                            t,
                        )
                        .debug_selector(move || format!("k8s-kind-{index}"))
                        .on_click(cx.listener(
                            move |workspace, _, window, cx| {
                                let changed = if let Some(form) = &mut workspace.form
                                    && form.k8s_resource_kind != kind
                                {
                                    form.k8s_resource_kind = kind;
                                    form.error = None;
                                    form.test = None;
                                    true
                                } else {
                                    false
                                };
                                if changed {
                                    workspace.sync_k8s_discovery(false, None, window, cx);
                                }
                                cx.notify();
                            },
                        ))
                    });
                let kind_row = div()
                    .flex()
                    .items_center()
                    .min_h(px(layout::chrome(layout::FORM_ROW_HEIGHT)))
                    .px(px(layout::SPACE_LG))
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(layout::FORM_LABEL_WIDTH))
                            .pl(px(layout::SPACE_MD))
                            .text_color(t.text_muted)
                            .child(crate::i18n::t("forms.resource_type")),
                    )
                    .child(ui::segmented(t).children(kinds));

                let resource_row = nested(
                    "k8s-resource",
                    form.k8s_resource_kind.label(),
                    &form.k8s_resource,
                    bare(&form.k8s_resource),
                )
                .child(
                    div()
                        .ml(px(layout::SPACE_SM))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .border_1()
                        .border_color(t.border)
                        .child(
                            button(
                                "k8s-explore-resources",
                                crate::i18n::t("forms.explore"),
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(|| "k8s-explore-resources".into())
                            .on_click(cx.listener(
                                |workspace, _, window, cx| {
                                    workspace.sync_k8s_discovery(
                                        false,
                                        Some(K8sPicker::Resource),
                                        window,
                                        cx,
                                    );
                                    workspace.open_palette(
                                        PaletteMode::K8s(K8sPicker::Resource),
                                        window,
                                        cx,
                                    );
                                },
                            )),
                        ),
                );

                let exposed_ports = form.k8s_exposed_ports(cx);
                let typed_port = form.k8s_port.read(cx).value();
                let typed_port = typed_port.trim();
                let mut port_row = div().flex().flex_col().child(nested(
                    "k8s-port",
                    crate::i18n::t("connection_form.container_port"),
                    &form.k8s_port,
                    bare(&form.k8s_port),
                ));
                if !exposed_ports.is_empty() {
                    let exact_match = !typed_port.is_empty()
                        && exposed_ports
                            .iter()
                            .any(|port| port.port.to_string() == typed_port);
                    let typed_lower = typed_port.to_ascii_lowercase();
                    let matching_ports: Vec<_> = exposed_ports
                        .iter()
                        .filter(|port| {
                            typed_port.is_empty()
                                || exact_match
                                || port.port.to_string().contains(typed_port)
                                || port.name.as_deref().is_some_and(|name| {
                                    name.to_ascii_lowercase().contains(&typed_lower)
                                })
                        })
                        .collect();
                    if !matching_ports.is_empty() {
                        let chips = matching_ports.into_iter().enumerate().map(|(index, port)| {
                            let port_num = port.port;
                            let selected = typed_port == port_num.to_string();
                            let label = match &port.name {
                                Some(name) => format!("{port_num} ({name})"),
                                None => port_num.to_string(),
                            };
                            div()
                                .rounded(px(layout::RADIUS_CONTROL))
                                .border_1()
                                .border_color(if selected {
                                    t.accent.opaque()
                                } else {
                                    t.border
                                })
                                .when(selected, |chip| chip.bg(t.element_active))
                                .child(
                                    button(
                                        ("k8s-port-chip", index),
                                        label,
                                        Tone::Quiet,
                                        Control::Compact,
                                        t,
                                    )
                                    .debug_selector(move || format!("k8s-port-chip-{index}"))
                                    .on_click(cx.listener(
                                        move |workspace, _, window, cx| {
                                            if let Some(form) = &mut workspace.form {
                                                form.k8s_port.update(cx, |input, cx| {
                                                    input.set_value(
                                                        port_num.to_string(),
                                                        window,
                                                        cx,
                                                    )
                                                });
                                                form.needs_focus = Some(form.k8s_port.clone());
                                                form.error = None;
                                                form.test = None;
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                        });
                        port_row = port_row.child(
                            div()
                                .px(px(layout::SPACE_LG))
                                .pl(px(layout::SPACE_LG + layout::FORM_LABEL_WIDTH))
                                .pb(px(layout::SPACE_SM))
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(layout::SPACE_XS))
                                .children(chips),
                        );
                    }
                }

                let mut rows = vec![context_row, namespace_row, kind_row, resource_row, port_row];
                rows.push(
                    div()
                        .flex()
                        .px(px(layout::SPACE_LG))
                        .py(px(layout::SPACE_SM))
                        .child(
                            button(
                                "k8s-advanced",
                                if form.k8s_advanced {
                                    crate::i18n::t("forms.advanced")
                                } else {
                                    crate::i18n::t("forms.advanced_2")
                                },
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .px(px(layout::SPACE_XS))
                            .debug_selector(|| "k8s-advanced".into())
                            .on_click(cx.listener(
                                |workspace, _, _, cx| {
                                    if let Some(form) = &mut workspace.form {
                                        form.k8s_advanced = !form.k8s_advanced;
                                        if !form.k8s_advanced {
                                            form.needs_focus = Some(form.k8s_context.clone());
                                        }
                                        cx.notify();
                                    }
                                },
                            )),
                        ),
                );
                if form.k8s_advanced {
                    rows.push(
                        nested(
                            "k8s-kubeconfig",
                            crate::i18n::t("forms.kubeconfig"),
                            &form.k8s_kubeconfig,
                            mono_field(&form.k8s_kubeconfig),
                        )
                        .child(browse_button(
                            "browse-k8s-kubeconfig",
                            &form.k8s_kubeconfig,
                            t,
                            cx,
                        )),
                    );
                    rows.push(
                        nested(
                            "k8s-kubectl",
                            crate::i18n::t("forms.kubectl_path"),
                            &form.k8s_kubectl,
                            mono_field(&form.k8s_kubectl),
                        )
                        .child(browse_button(
                            "browse-k8s-kubectl",
                            &form.k8s_kubectl,
                            t,
                            cx,
                        )),
                    );
                    rows.push(
                        help(crate::i18n::t(
                            "forms.paths_are_optional_leave_blank_to_use_2",
                        ))
                        .pt(px(layout::SPACE_MD)),
                    );
                }
                security.extend(
                    rows.into_iter()
                        .enumerate()
                        .map(|(index, row)| revealed(row, "k8s-reveal", index, reveal)),
                );
            }
            if form.active_transport() == Transport::CloudSql {
                security.extend(self.render_cloud_sql_rows(t, mono.clone(), cx));
            }
        }

        let mut session = Vec::new();
        // The target decides, as it does for the rows above: a plugin's
        // process and an engine with no session to set draw none.
        if form.target().takes_time_zone() {
            session.push(
                ui::option_row(
                    crate::i18n::t("forms.time_zone"),
                    Some(crate::i18n::t("forms.applied_as_the_session_default_on_every").into()),
                    div()
                        .flex()
                        .items_center()
                        .w(px(layout::chrome(layout::FORM_TIMEOUT_WIDTH * 2.0)))
                        .h(px(Control::Compact.height()))
                        .px(px(layout::SPACE_SM))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .border_1()
                        .border_color(t.border)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(gpui_component::Sizable::small(bare(&form.time_zone))),
                        ),
                    t,
                )
                .debug_selector(|| "form-time-zone".into())
                .into_any_element(),
            );
        }
        if form.target().takes_startup_script() {
            session.push(
                ui::stacked_option_row(
                    crate::i18n::t("form.startup_script"),
                    Some(crate::i18n::t("forms.runs_on_every_session_dbdelve_opens_for").into()),
                    div()
                        .w_full()
                        .child(Textarea::new(&form.startup_script).font_family(mono.clone())),
                    t,
                )
                .into_any_element(),
            );
        }

        let listed = form.target().driver_properties();
        if !listed.is_empty() {
            let keys = listed
                .iter()
                .map(|property| property.key())
                .collect::<Vec<_>>()
                .join(", ");
            session.push(
                ui::stacked_option_row(
                    crate::i18n::t("form.driver_properties"),
                    Some(
                        crate::i18n::tf(
                            "forms.one_key_value_per_line_only_are",
                            &[("keys", &keys)],
                        )
                        .into(),
                    ),
                    div()
                        .w_full()
                        .child(Textarea::new(&form.properties).font_family(mono.clone())),
                    t,
                )
                .debug_selector(|| "form-driver-properties".into())
                .into_any_element(),
            );
        }

        let mut behaviour = Vec::new();
        // Only while creating: past that, `Workspace::set_mode` is the one
        // door a mode changes through, from the titlebar, and it pushes the
        // change into live grids this form has no route to.
        if form.editing.is_none() {
            let access = Mode::ALL.into_iter().enumerate().map(|(index, mode)| {
                ui::segmented_choice(("access", index), mode.label(), mode == form.mode, true, t)
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.mode = mode;
                            // A pass without the Read-only hold did not test it.
                            form.error = None;
                            form.test = None;
                            cx.notify();
                        }
                    }))
            });
            behaviour.push(
                ui::option_row(
                    crate::i18n::t("form.access"),
                    None,
                    ui::segmented(t).children(access),
                    t,
                )
                .into_any_element(),
            );
        }
        // The colour only ever labels a connection, so nothing here can make
        // the form invalid and nothing has to move focus.
        let swatches = std::iter::once(None)
            .chain(ConnectionColor::ALL.map(Some))
            .enumerate()
            .map(|(index, color)| {
                ui::swatch(("color", index), color, color == form.color, t).on_click(cx.listener(
                    move |workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.color = color;
                            cx.notify();
                        }
                    },
                ))
            });
        behaviour.push(
            ui::option_row(
                crate::i18n::t("forms.color"),
                None,
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_XS))
                    .children(swatches),
                t,
            )
            .into_any_element(),
        );
        behaviour.push(
            ui::option_row(
                crate::i18n::t("form.project"),
                None,
                self.project_dropdown(cx),
                t,
            )
            .into_any_element(),
        );
        // Every engine can stop a statement, and this is the only place a
        // profile has to say for how long.
        behaviour.push(
            ui::option_row(
                crate::i18n::t("form.statement_timeout"),
                None,
                seconds_field(&form.statement_timeout, t),
                t,
            )
            .into_any_element(),
        );
        // Asked of the target, so the engines that keep a session open gain the
        // row by turning the fact on, with no change here.
        if form.target().keeps_alive() {
            behaviour.push(
                ui::option_row(
                    crate::i18n::t("form.keep_alive"),
                    Some(crate::i18n::t("forms.pings_the_connection_s_open_sessions_this").into()),
                    seconds_field(&form.keep_alive, t),
                    t,
                )
                .into_any_element(),
            );
        }
        if form.target().can_auto_reconnect() {
            behaviour.push(
                ui::option_row(
                    crate::i18n::t("forms.auto_reconnect"),
                    Some(crate::i18n::t("forms.try_once_after_a_lost_connection_outside").into()),
                    ui::switch("auto-reconnect", form.auto_reconnect, t)
                        .accessibility_label(crate::i18n::t("forms.auto_reconnect"))
                        .toggled(form.auto_reconnect)
                        .debug_selector(|| "auto-reconnect".into())
                        .on_click(cx.listener(|workspace, _, _, cx| {
                            if let Some(form) = &mut workspace.form {
                                form.auto_reconnect = !form.auto_reconnect;
                                cx.notify();
                            }
                        })),
                    t,
                )
                .into_any_element(),
            );
        }
        // A temporary database cannot be closed for idleness without losing
        // its tables. Keep the typed value if the user returns to a file.
        if !form.temporary_database(cx) {
            behaviour.push(
                ui::option_row(
                    crate::i18n::t("form.idle_timeout"),
                    Some(
                        crate::i18n::t("forms.closes_this_connection_s_sessions_after_this").into(),
                    ),
                    number_field(&form.idle_timeout, "min", t),
                    t,
                )
                .debug_selector(|| "connection-idle-timeout".into())
                .into_any_element(),
            );
        }
        // Every target's connect runs the loads this chooses among.
        let depths = Depth::ALL.into_iter().enumerate().map(|(index, depth)| {
            ui::segmented_choice(
                ("introspection", index),
                depth.label(),
                depth == form.depth,
                true,
                t,
            )
            .on_click(cx.listener(move |workspace, _, _, cx| {
                if let Some(form) = &mut workspace.form {
                    form.depth = depth;
                    cx.notify();
                }
            }))
        });
        behaviour.push(
            ui::option_row(
                crate::i18n::t("form.introspection"),
                Some(crate::i18n::t("forms.what_a_connect_reads_before_the_tree").into()),
                ui::segmented(t).children(depths),
                t,
            )
            .into_any_element(),
        );

        let section = |label: &'static str, rows: Vec<AnyElement>| {
            div()
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .px(px(layout::SPACE_XS))
                        .child(section_label(t, label)),
                )
                .child(ui::well(t, rows))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(layout::FORM_SECTION_GAP))
            .px(px(layout::FORM_PADDING))
            .pb(px(layout::FORM_PADDING))
            .child(section(
                crate::i18n::t("form.section.connection"),
                connection,
            ))
            .when(!security.is_empty(), |body| {
                body.child(section(crate::i18n::t("form.section.security"), security))
            })
            .when(!session.is_empty(), |body| {
                body.child(section(crate::i18n::t("form.section.session"), session))
            })
            .child(section(crate::i18n::t("form.section.behaviour"), behaviour))
    }

    /// Test and what it last said, then the way out and the ways to save.
    fn render_form_footer(
        &self,
        compact: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        let status_rows = if compact { 1. } else { 2. };
        let status = footer_status(
            form.notice.as_ref(),
            form.error.as_ref(),
            form.test.as_ref(),
        );
        let missing = self.missing_driver(form.target()).is_some();
        let can_commit = form.creating_database.is_none() && (!missing || form.editing.is_some());
        // Keep the warning beside Save even when the file row is scrolled
        // out of view. A timeout edit can also reconnect the database.
        let discards_tables = form
            .editing
            .as_ref()
            .and_then(|id| self.profiles.iter().find(|profile| profile.id == *id))
            .filter(|profile| {
                profile.config.lives_with_its_connection()
                    && matches!(profile.state, ProfileState::Connected(_))
            })
            .is_some_and(|profile| {
                if profile.config.target() != form.target() {
                    return true;
                }
                form.config(cx).is_ok_and(|(_, mut edited)| {
                    crate::connection_form::keep_schema(&mut edited, &profile.config);
                    profile.config.needs_reconnect(&edited)
                })
            });
        let commit = if form.editing.is_some() {
            crate::i18n::t("form.save")
        } else {
            crate::i18n::t("form.connect")
        };
        let actions = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .child(
                button(
                    "test-connection",
                    crate::i18n::t("form.test_connection"),
                    Tone::Quiet,
                    Control::Standard,
                    t,
                )
                .accessibility_label(crate::i18n::t("chat.custom.test_connection"))
                .tooltip(crate::i18n::t(
                    "forms.test_these_details_without_saving_the_connection",
                ))
                .border_1()
                .border_color(t.border)
                .disabled(missing || form.creating_database.is_some())
                .on_click(cx.listener(Self::test_connection)),
            )
            .child(div().flex_1())
            .child(
                button(
                    "cancel",
                    crate::i18n::t("form.cancel"),
                    Tone::Quiet,
                    Control::Standard,
                    t,
                )
                .debug_selector(|| "cancel-connection".into())
                .on_click(cx.listener(|workspace, _, _, cx| workspace.close_form(cx))),
            )
            .when(form.editing.is_none(), |actions| {
                actions.child(
                    button(
                        "save",
                        crate::i18n::t("form.save"),
                        Tone::Quiet,
                        Control::Standard,
                        t,
                    )
                    .debug_selector(|| "save-connection".into())
                    .accessibility_label(crate::i18n::t("forms.save_without_connecting"))
                    .disabled(form.creating_database.is_some())
                    .tooltip(crate::i18n::t(
                        "forms.save_the_connection_without_connecting",
                    ))
                    .border_1()
                    .border_color(t.border)
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.save_form(false, window, cx)
                    })),
                )
            })
            .child(
                ui::accent_button("connect", commit, can_commit, Control::Standard, t, cx)
                    .accessibility_label(commit)
                    .children(
                        ui::chord_for("submit_connection", &self.settings.custom_keybindings)
                            .map(|chord| ui::keycaps_on_accent(&chord, t)),
                    )
                    .on_click(cx.listener(Self::connect)),
            );
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_MD))
            .px(px(layout::FORM_PADDING))
            .py(px(layout::SPACE_MD))
            .border_t_1()
            .border_color(t.border)
            // A server error can span many lines. Give it the whole width
            // and keep the actions reachable even on a short display.
            .children(status.map(|(status, text)| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .px(px(layout::SPACE_MD))
                    .py(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .bg(t.element_hover)
                    .child(ui::status_dot(t, status))
                    .child(
                        div()
                            .id("connection-status")
                            .flex_1()
                            .min_w_0()
                            .max_h(px(layout::chrome(status_rows * layout::FORM_ROW_HEIGHT)))
                            .overflow_y_scroll()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(if status == Status::Failed {
                                t.danger
                            } else {
                                t.text
                            })
                            .children(ui::lines(&text)),
                    )
            }))
            .children(discards_tables.then(|| {
                let warning =
                    if form.target().can_create_database_file() && !form.temporary_database(cx) {
                        crate::i18n::t("forms.saving_discards_the_temporary_database_its_tables")
                    } else {
                        crate::i18n::t("forms.saving_disconnects_the_temporary_database_its_tables")
                    };
                div()
                    .debug_selector(|| "discard-temporary-database".into())
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.danger)
                    .child(warning)
            }))
            .child(actions)
    }

    fn sslmode_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        Self::form_dropdown(
            "sslmode",
            form.sslmode,
            vec![SslMode::ALL.to_vec()],
            |mode| mode.label().into(),
            |_| None,
            |form, mode| {
                form.sslmode_picked = true;
                form.sslmode_before_aws = None;
                form.set_sslmode(mode)
            },
            cx,
        )
    }

    /// The switch under the Database field that starts the profile with a
    /// filter on that database alone, where the form offers it. Drawn disabled
    /// while the field is blank rather than left out, or nobody who has yet to
    /// fill the field in would learn that it exists; and while no filter
    /// entry could list the name alone.
    fn only_database_row(
        &self,
        form: &ConnectionForm,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        form.offers_only_database().then(|| {
            let database = form.database.read(cx).value();
            let database = database.trim();
            // Unquoted, since spaces survive the trim only inside quotes.
            let named = crate::db::lists_only_itself(&form.engine.unquote_identifier(database));
            ui::option_row(
                crate::i18n::t("forms.list_only_this_database"),
                // No description: the row is always here while creating, and a
                // taller one pushes the tunnel choice below a small window.
                None,
                ui::switch("only-database", form.only_database && named, t)
                    // The title is beside the button, not in it.
                    .accessibility_label(crate::i18n::t("forms.list_only_this_database"))
                    .toggled(form.only_database && named)
                    .disabled(!named)
                    // The switch paints its own track, which the button's
                    // disabled style does not reach.
                    .when(!named, |switch| switch.opacity(0.5))
                    .when(!named && !database.is_empty(), |switch| {
                        switch.tooltip(crate::i18n::t(
                            "forms.not_available_for_a_name_that_contains",
                        ))
                    })
                    .debug_selector(|| "only-database".into())
                    .on_click(cx.listener(|workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.only_database = !form.only_database;
                            cx.notify();
                        }
                    })),
                t,
            )
            .into_any_element()
        })
    }

    /// How the login proves who it is. The choice is the mechanism in the
    /// Options field, read from there and written there, so it is shown once
    /// and what a pasted URL said is what the picker says.
    fn authentication_dropdown(&self, aws_iam: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = popup_theme(cx);
        let label = |aws_iam: &bool| match aws_iam {
            true => crate::i18n::t("forms.aws_iam_mongodb_aws").into(),
            // Not "User and password": Options may name X.509 or another.
            false => crate::i18n::t("chat.composer.default").into(),
        };
        let trigger = ui::picker("authentication", label(&aws_iam), t)
            .border_1()
            .border_color(t.border);
        Self::with_menu(
            trigger,
            aws_iam,
            vec![vec![false, true]],
            label,
            |_| None,
            Self::pick_authentication,
            cx,
        )
    }

    pub(crate) fn pick_authentication(
        &mut self,
        aws_iam: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        // The checked entry can be chosen again, which changes nothing.
        if aws_iam == form.uses_aws_iam(cx) {
            return;
        }
        let options = form.options.read(cx).value().to_string();
        let before = form.options_before_aws.take();
        let rewritten = match (aws_iam, before) {
            (true, _) => {
                form.options_before_aws = Some(options.clone());
                crate::db::with_aws_iam(&options, true)
            }
            (false, Some(before)) if crate::db::with_aws_iam(&before, true) == options => before,
            (false, _) => crate::db::with_aws_iam(&options, false),
        };
        // The row with the focus may be one this takes away.
        form.needs_focus = Some(match aws_iam {
            true => form.aws_profile.clone(),
            false => form.user.clone(),
        });
        form.follow_aws_iam(aws_iam);
        form.options
            .update(cx, |input, cx| input.set_value(rewritten, window, cx));
        form.error = None;
        form.test = None;
    }

    /// The profiles the AWS config files name, to put one in the field beside
    /// it. Narrowed to what is typed there while that is not yet one of them,
    /// which is the search; the field itself takes a name the files do not
    /// list.
    fn aws_profile_picker(&self, t: Theme, cx: &mut Context<Self>) -> AnyElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        let typed = form.aws_profile.read(cx).value().trim().to_string();
        let known = form.aws_profiles.clone().unwrap_or_default();
        let sought = typed.to_lowercase();
        let listed: Vec<String> = match known.contains(&typed) {
            true => known,
            false => known
                .into_iter()
                .filter(|name| name.to_lowercase().contains(&sought))
                .collect(),
        };
        let trigger = icon_button(
            "aws-profiles",
            icon::CHEVRON_DOWN,
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .ml(px(layout::SPACE_SM))
        .tooltip(crate::i18n::t("forms.choose_an_aws_profile"));
        Self::with_menu(
            trigger,
            typed,
            vec![vec![String::new()], listed],
            |name| match name.as_str() {
                "" => crate::i18n::t("connection_form.default_credential_chain").into(),
                name => name.to_string().into(),
            },
            |_| None,
            Self::pick_aws_profile,
            cx,
        )
    }

    /// The clouds' token commands, checked where the field holds one. None
    /// where the login takes no such token.
    fn password_presets_menu(&self, t: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.form.as_ref().expect("drawn only on the form");
        let presets = form.password_presets();
        if presets.is_empty() {
            return None;
        }
        let current = form.current_password_preset(cx);
        let trigger = button(
            "password-presets",
            crate::i18n::t("password_preset.presets"),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .dropdown_caret(true)
        .border_1()
        .border_color(t.border)
        .debug_selector(|| "password-presets".into())
        .ml(px(layout::SPACE_SM))
        .tooltip(crate::i18n::t("password_preset.presets_hint"));
        Some(Self::with_menu(
            trigger,
            current,
            vec![presets.into_iter().map(Some).collect()],
            |preset| preset.map_or("", PasswordPreset::label).into(),
            |_| None,
            |workspace, preset, window, cx| {
                if let (Some(form), Some(preset)) = (&mut workspace.form, preset) {
                    form.apply_password_preset(preset, window, cx);
                }
            },
            cx,
        ))
    }

    pub(crate) fn pick_aws_profile(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        form.aws_profile
            .update(cx, |input, cx| input.set_value(name, window, cx));
        // `set_value` emits no change, so the last test would stand for an
        // identity it never tried.
        form.error = None;
        form.test = None;
    }

    /// Read the AWS profile names once per form, off the UI thread: the files
    /// may sit on a slow home directory.
    fn load_aws_profiles(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        if form.aws_profiles.is_some() || form.aws_profiles_loading {
            return;
        }
        form.aws_profiles_loading = true;
        let asked = form.aws_profile.clone();
        let profiles = spawn_blocking(cx.background_executor(), crate::db::aws_profiles);
        cx.spawn(async move |workspace, cx| {
            let profiles = profiles.await;
            _ = workspace.update(cx, |workspace, cx| {
                // Only the form that asked: another may have opened since.
                if let Some(form) = &mut workspace.form
                    && form.aws_profile == asked
                {
                    form.aws_profiles_loading = false;
                    form.aws_profiles = Some(profiles);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn dialect_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let form = self.form.as_ref().expect("drawn only on the form");
        Self::form_dropdown(
            "dialect",
            form.engine,
            vec![dialects()],
            |engine| engine.label().into(),
            |_| None,
            |form, engine| form.set_dialect(engine),
            cx,
        )
    }

    /// The dialect the driver's last Test said the server speaks, when it is
    /// not the one picked: one click to take it, never taken without one.
    fn dialect_suggestion(&self, t: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.form.as_ref()?;
        let Some(ConnectionTest::Passed(Some(reported))) = &form.test else {
            return None;
        };
        let engine = suggested_dialect(form.engine, reported)?;
        // Only the overlap with a built-in is worth a sentence: the built-in
        // does what a plugin speaking the same dialect cannot.
        let through_plugin = Target {
            engine,
            ..form.target()
        };
        let built_in = engine.has_built_in_driver().then(|| {
            let more = match through_plugin.edits_rows() {
                true => crate::i18n::t("forms.offers_native_tls_settings_and_postgresql_service"),
                false => crate::i18n::t("forms.offers_engine_specific_connection_settings"),
            };
            crate::i18n::tf(
                "forms.dbdelve_also_has_a_built_in_driver",
                &[("engine_label", &(engine.label())), ("more", &more)],
            )
            .into()
        });
        let take = engine.speaks_through_plugins().then(|| {
            button(
                "use-dialect",
                crate::i18n::tf("forms.use_s_sql", &[("engine_label", &(engine.label()))]),
                Tone::Quiet,
                Control::Standard,
                t,
            )
            .border_1()
            .border_color(t.border)
            .on_click(cx.listener(move |workspace, _, _, cx| {
                if let Some(form) = &mut workspace.form {
                    form.set_dialect(engine);
                    // The chip unmounts once the dialect matches; a keyboard
                    // activation would leave focus on it.
                    form.needs_focus = Some(form.connection.clone());
                }
                cx.notify();
            }))
        });
        Some(
            ui::option_row(
                crate::i18n::tf(
                    "forms.the_driver_reports",
                    &[("reported_dbms", &reported.dbms)],
                ),
                built_in,
                div().children(take),
                t,
            )
            .into_any_element(),
        )
    }

    fn check_ssm_dependencies(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        if form.active_transport() != Transport::Ssm || form.ssm_checking {
            return;
        }
        form.ssm_checking = true;
        let input = form.ssm_aws_cli.clone();
        let paths = [
            form.ssm_aws_cli.read(cx).value().trim().to_owned(),
            form.ssm_plugin.read(cx).value().trim().to_owned(),
        ];
        let checked = paths.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |workspace, cx| {
            // Coalesce edits without starting a process for every keystroke.
            executor.timer(Duration::from_millis(400)).await;
            let current = workspace
                .update(cx, |workspace, cx| {
                    let Some(form) = &mut workspace.form else {
                        return false;
                    };
                    if form.ssm_aws_cli != input {
                        return false;
                    }
                    if form.active_transport() != Transport::Ssm
                        || form.ssm_aws_cli.read(cx).value().trim() != paths[0]
                        || form.ssm_plugin.read(cx).value().trim() != paths[1]
                    {
                        form.ssm_checking = false;
                        cx.notify();
                        return false;
                    }
                    true
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            let results = spawn_blocking(&executor, move || {
                crate::db::ssm::dependencies::check(
                    (!checked[0].is_empty()).then(|| std::path::Path::new(&checked[0])),
                    (!checked[1].is_empty()).then(|| std::path::Path::new(&checked[1])),
                )
            })
            .await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(form) = &mut workspace.form else {
                    return;
                };
                if form.ssm_aws_cli != input {
                    return;
                }
                form.ssm_checking = false;
                if form.ssm_aws_cli.read(cx).value().trim() == paths[0]
                    && form.ssm_plugin.read(cx).value().trim() == paths[1]
                {
                    form.ssm_dependencies = Some(results);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn spawn_k8s_load<K, T>(
        &mut self,
        key: K,
        debounce: bool,
        spec: K8sLoad<K, T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        K: Clone + PartialEq + Send + 'static,
        T: Send + 'static,
    {
        let K8sLoad {
            key_now,
            cache,
            fetch,
            on_loaded,
        } = spec;
        let Some(form) = &mut self.form else {
            return;
        };
        // A key can recur (Pod → Service → Pod) while its first fetch is still in flight.
        let request = Rc::new(());
        let slot = cache(form);
        if let Some(entry) = slot
            && entry.key == key
        {
            entry.pending = Some(request.clone());
            if matches!(entry.state, K8sDiscovery::Failed(_)) {
                entry.state = K8sDiscovery::Loading;
            }
        } else {
            *slot = Some(K8sCache {
                key: key.clone(),
                state: K8sDiscovery::Loading,
                pending: Some(request.clone()),
            });
        }
        let executor = cx.background_executor().clone();
        let task_key = key.clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let current = |workspace: &mut Workspace, cx: &mut Context<Workspace>| {
                let Some(form) = &mut workspace.form else {
                    return false;
                };
                if !cache(form)
                    .as_ref()
                    .and_then(|entry| entry.pending.as_ref())
                    .is_some_and(|id| Rc::ptr_eq(id, &request))
                {
                    return false;
                }
                if form.active_transport() != Transport::Kubernetes
                    || key_now(form, cx).as_ref() != Some(&key)
                {
                    *cache(form) = None;
                    cx.notify();
                    return false;
                }
                true
            };
            if debounce {
                executor.timer(Duration::from_millis(400)).await;
                if !workspace.update(cx, current).unwrap_or(false) {
                    return;
                }
            }
            let result = spawn_blocking(&executor, move || fetch(&task_key)).await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                if !current(workspace, cx) {
                    return;
                }
                let Some(form) = &mut workspace.form else {
                    return;
                };
                let namespace = form.effective_k8s_namespace(cx);
                let ok = result.is_ok();
                let state = match result {
                    Ok(value) => K8sDiscovery::Loaded(value),
                    Err(error) => K8sDiscovery::Failed(error),
                };
                *cache(form) = Some(K8sCache {
                    key: key.clone(),
                    state,
                    pending: None,
                });
                if namespace != form.effective_k8s_namespace(cx) {
                    form.test = None;
                    workspace.sync_k8s_discovery(false, None, window, cx);
                }
                if ok {
                    on_loaded(workspace, window, cx);
                }
                workspace.refresh_k8s_palette(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_cloud_sql_rows(
        &self,
        t: Theme,
        mono: gpui::SharedString,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mono_field = |input: &Entity<InputState>| bare(input).font_family(mono.clone());
        let Some(form) = &self.form else {
            return Vec::new();
        };
        let reveal = !cx.reduce_motion();
        let nested =
            |id: &'static str, label: &'static str, input: &Entity<InputState>, control: Input| {
                nested_field_row(layout::SPACE_MD, id, label, input, control, t)
            };
        let help = |text: String| {
            div()
                .px(px(layout::SPACE_LG))
                .py(px(layout::SPACE_SM))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(text)
        };

        let project_row = nested(
            "cloud-sql-project",
            crate::i18n::t("form.project"),
            &form.cloud_sql_project,
            bare(&form.cloud_sql_project),
        );
        let instance_row = nested(
            "cloud-sql-instance",
            crate::i18n::t("forms.instance"),
            &form.cloud_sql_instance,
            mono_field(&form.cloud_sql_instance),
        )
        .child(
            div()
                .ml(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_CONTROL))
                .border_1()
                .border_color(t.border)
                .child(
                    button(
                        "cloud-sql-explore",
                        crate::i18n::t("forms.explore"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(|| "cloud-sql-explore".into())
                    .on_click(cx.listener(|workspace, _, window, cx| {
                        workspace.explore_cloud_sql(window, cx);
                    })),
                ),
        );
        let mut instance_block = div().flex().flex_col().child(instance_row);
        let family = form.target().cloud_sql_family();
        let typed = form.cloud_sql_instance.read(cx).value().trim().to_string();
        // A list fetched for another project or gcloud is not this one's.
        let list_key = form.cloud_sql_list_key(cx);
        let listed = form
            .cloud_sql_instances
            .as_ref()
            .filter(|cache| cache.pending.is_some() || cache.key == list_key);
        match listed.map(|cache| &cache.state) {
            Some(K8sDiscovery::Loading) => {
                instance_block =
                    instance_block.child(help(crate::i18n::t("forms.listing_instances").into()));
            }
            Some(K8sDiscovery::Failed(error)) => {
                instance_block = instance_block.child(help(error.clone()));
            }
            Some(K8sDiscovery::Loaded(instances)) if instances.is_empty() => {
                instance_block = instance_block.child(help(
                    crate::i18n::t("forms.no_cloud_sql_instances_in_this_project").into(),
                ));
            }
            Some(K8sDiscovery::Loaded(instances)) => {
                let mut sorted = instances.clone();
                sorted.sort_by_key(|instance| !family.is_some_and(|family| instance.runs(family)));
                let chips = sorted.into_iter().enumerate().map(|(index, instance)| {
                    let fits = family.is_some_and(|family| instance.runs(family));
                    let selected = typed == instance.connection_name;
                    let state = if instance.state == "RUNNABLE" {
                        String::new()
                    } else {
                        format!(", {}", instance.state.to_lowercase())
                    };
                    let label = format!(
                        "{} ({}{state})",
                        instance.connection_name,
                        instance.version_label()
                    );
                    div()
                        .rounded(px(layout::RADIUS_CONTROL))
                        .border_1()
                        .border_color(if selected {
                            t.accent.opaque()
                        } else {
                            t.border
                        })
                        .when(selected, |chip| chip.bg(t.element_active))
                        .when(!fits, |chip| chip.opacity(0.5))
                        .child(
                            button(
                                ("cloud-sql-instance-chip", index),
                                label,
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(move || format!("cloud-sql-instance-chip-{index}"))
                            .on_click(cx.listener(
                                move |workspace, _, window, cx| {
                                    if let Some(form) = &mut workspace.form {
                                        let name = instance.connection_name.clone();
                                        form.cloud_sql_instance.update(cx, |input, cx| {
                                            input.set_value(name, window, cx)
                                        });
                                        // An IP type from a newer build stays until one is picked.
                                        if form.cloud_sql_unknown_ip.is_none()
                                            && !instance.ips.contains(&form.cloud_sql_ip)
                                            && let Some(ip) = instance.ips.first()
                                        {
                                            form.cloud_sql_ip = *ip;
                                        }
                                        form.needs_focus = Some(form.cloud_sql_instance.clone());
                                        form.error = None;
                                        form.test = None;
                                        cx.notify();
                                    }
                                },
                            )),
                        )
                });
                instance_block = instance_block.child(
                    div()
                        .px(px(layout::SPACE_LG))
                        .pl(px(layout::SPACE_LG + layout::FORM_LABEL_WIDTH))
                        .pb(px(layout::SPACE_SM))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(layout::SPACE_XS))
                        .children(chips),
                );
            }
            None => {}
        }

        let ips = CloudSqlIp::ALL.into_iter().enumerate().map(|(index, ip)| {
            ui::segmented_choice(
                ("cloud-sql-ip", index),
                ip.label(),
                form.cloud_sql_unknown_ip.is_none() && form.cloud_sql_ip == ip,
                true,
                t,
            )
            .debug_selector(move || format!("cloud-sql-ip-{index}"))
            .on_click(cx.listener(move |workspace, _, _, cx| {
                if let Some(form) = &mut workspace.form {
                    form.cloud_sql_ip = ip;
                    form.cloud_sql_unknown_ip = None;
                    form.error = None;
                    form.test = None;
                    cx.notify();
                }
            }))
        });
        let ip_row = div()
            .flex()
            .items_center()
            .px(px(layout::SPACE_LG))
            .py(px(layout::SPACE_SM))
            .child(
                div()
                    .w(px(layout::FORM_LABEL_WIDTH))
                    .pl(px(layout::SPACE_MD))
                    .text_color(t.text_muted)
                    .child("IP"),
            )
            .child(ui::segmented(t).children(ips));

        let mut rows = vec![project_row, instance_block, ip_row];
        if form
            .password_presets()
            .contains(&PasswordPreset::CloudSqlIam)
        {
            let set = form.current_password_preset(cx) == Some(PasswordPreset::CloudSqlIam);
            let control = if set {
                div()
                    .debug_selector(|| "cloud-sql-iam-set".into())
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t("password_preset.iam_login_set"))
            } else {
                div()
                    .rounded(px(layout::RADIUS_CONTROL))
                    .border_1()
                    .border_color(t.border)
                    .child(
                        button(
                            "cloud-sql-iam",
                            crate::i18n::t("password_preset.use_iam_login"),
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .debug_selector(|| "cloud-sql-iam".into())
                        .tooltip(crate::i18n::t("password_preset.use_iam_login_hint"))
                        .on_click(cx.listener(
                            |workspace, _, window, cx| {
                                if let Some(form) = &mut workspace.form {
                                    form.apply_password_preset(
                                        PasswordPreset::CloudSqlIam,
                                        window,
                                        cx,
                                    );
                                    // The fields it filled, and the focus, are
                                    // above what a short window shows.
                                    let scope =
                                        form.editing.clone().unwrap_or_else(|| "new".into());
                                    crate::scroller::scroll_to(
                                        "connection-form-scroll",
                                        scope,
                                        0,
                                        cx,
                                    );
                                    cx.notify();
                                }
                            },
                        )),
                    )
            };
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .px(px(layout::SPACE_LG))
                    .py(px(layout::SPACE_SM))
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(layout::FORM_LABEL_WIDTH))
                            .pl(px(layout::SPACE_MD))
                            .text_color(t.text_muted)
                            .child(crate::i18n::t("password_preset.login")),
                    )
                    .child(div().min_w_0().child(control)),
            );
        }
        rows.push(
            div()
                .flex()
                .px(px(layout::SPACE_LG))
                .py(px(layout::SPACE_SM))
                .child(
                    button(
                        "cloud-sql-advanced",
                        if form.cloud_sql_advanced {
                            crate::i18n::t("forms.advanced")
                        } else {
                            crate::i18n::t("forms.advanced_2")
                        },
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .px(px(layout::SPACE_XS))
                    .debug_selector(|| "cloud-sql-advanced".into())
                    .on_click(cx.listener(|workspace, _, _, cx| {
                        if let Some(form) = &mut workspace.form {
                            form.cloud_sql_advanced = !form.cloud_sql_advanced;
                            if !form.cloud_sql_advanced {
                                form.needs_focus = Some(form.cloud_sql_instance.clone());
                            }
                            cx.notify();
                        }
                    })),
                ),
        );
        if form.cloud_sql_advanced {
            for (id, browse, label, input) in [
                (
                    "cloud-sql-proxy-path",
                    "browse-cloud-sql-proxy",
                    crate::i18n::t("forms.auth_proxy_path"),
                    &form.cloud_sql_proxy,
                ),
                (
                    "cloud-sql-gcloud-path",
                    "browse-cloud-sql-gcloud",
                    crate::i18n::t("forms.gcloud_path"),
                    &form.cloud_sql_gcloud,
                ),
                (
                    "cloud-sql-credentials",
                    "browse-cloud-sql-credentials",
                    crate::i18n::t("forms.credentials_file"),
                    &form.cloud_sql_credentials,
                ),
            ] {
                rows.push(
                    nested(id, label, input, mono_field(input))
                        .child(browse_button(browse, input, t, cx)),
                );
            }
            rows.push(nested(
                "cloud-sql-impersonate",
                crate::i18n::t("forms.impersonate"),
                &form.cloud_sql_impersonate,
                mono_field(&form.cloud_sql_impersonate),
            ));
            rows.push(help(
                crate::i18n::t("forms.paths_are_optional_leave_blank_to_use_3").into(),
            ));
        }
        rows.into_iter()
            .enumerate()
            .map(|(index, row)| revealed(row, "cloud-sql-reveal", index, reveal))
            .collect()
    }

    /// Lists the typed project's instances, first filling the project from
    /// gcloud's own configuration when it is blank.
    pub(crate) fn explore_cloud_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        let (gcloud, project) = form.cloud_sql_list_key(cx);
        let request = Rc::new(());
        form.cloud_sql_instances = Some(K8sCache {
            key: (gcloud.clone(), project.clone()),
            state: K8sDiscovery::Loading,
            pending: Some(request.clone()),
        });
        cx.notify();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let gcloud_path = (!gcloud.is_empty()).then(|| std::path::PathBuf::from(&gcloud));
            let listed = spawn_blocking(&executor, move || {
                let project = if project.is_empty() {
                    crate::db::cloudsql::active_project(gcloud_path.as_deref())?.ok_or_else(
                        || crate::i18n::t("forms.type_a_project_or_set_one_with").to_string(),
                    )?
                } else {
                    project
                };
                crate::db::cloudsql::list_instances(gcloud_path.as_deref(), &project)
                    .map(|instances| (project, instances))
            })
            .await;
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let Some(form) = &mut workspace.form else {
                    return;
                };
                let gcloud_now = form.cloud_sql_list_key(cx).0;
                let Some(cache) = &mut form.cloud_sql_instances else {
                    return;
                };
                if !cache
                    .pending
                    .as_ref()
                    .is_some_and(|id| Rc::ptr_eq(id, &request))
                {
                    return;
                }
                cache.pending = None;
                // gcloud changed while it ran: its project is not the new one's.
                if gcloud_now != cache.key.0 {
                    form.cloud_sql_instances = None;
                    cx.notify();
                    return;
                }
                match listed {
                    Ok((project, instances)) => {
                        let started_blank = cache.key.1.is_empty();
                        cache.key.1 = project.clone();
                        cache.state = K8sDiscovery::Loaded(instances);
                        if started_blank
                            && form.cloud_sql_project.read(cx).value().trim().is_empty()
                        {
                            form.cloud_sql_project
                                .update(cx, |input, cx| input.set_value(project, window, cx));
                        }
                    }
                    Err(error) => cache.state = K8sDiscovery::Failed(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn sync_k8s_discovery(
        &mut self,
        debounce: bool,
        refresh: Option<K8sPicker>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &self.form else {
            return;
        };
        if form.active_transport() != Transport::Kubernetes {
            return;
        }
        fn stale<K: PartialEq, T>(cache: &Option<K8sCache<K, T>>, key: &K, refresh: bool) -> bool {
            cache
                .as_ref()
                .is_none_or(|entry| entry.key != *key || (refresh && entry.pending.is_none()))
        }
        let tools_key = form.k8s_tools_key(cx);
        let ns_key = form.k8s_namespace_key(cx);
        let res_key = form.k8s_resource_key(cx);
        let load_contexts = stale(
            &form.k8s_contexts,
            &tools_key,
            refresh == Some(K8sPicker::Context),
        );
        let load_namespaces = ns_key.as_ref().is_some_and(|key| {
            stale(
                &form.k8s_namespaces,
                key,
                refresh == Some(K8sPicker::Namespace),
            )
        });
        let load_resources = res_key.as_ref().is_some_and(|key| {
            stale(
                &form.k8s_resources,
                key,
                refresh == Some(K8sPicker::Resource),
            )
        });

        if load_contexts {
            self.spawn_k8s_load(
                tools_key,
                debounce,
                K8sLoad {
                    key_now: |form: &crate::connection_form::ConnectionForm, cx: &App| {
                        Some(form.k8s_tools_key(cx))
                    },
                    cache: |form| &mut form.k8s_contexts,
                    fetch: |(kubeconfig, kubectl)| {
                        crate::db::k8s::list_contexts(
                            (!kubectl.is_empty()).then(|| Path::new(kubectl)),
                            (!kubeconfig.is_empty()).then(|| Path::new(kubeconfig)),
                        )
                    },
                    on_loaded: |workspace, window, cx| {
                        let Some(form) = &mut workspace.form else {
                            return;
                        };
                        if !form.k8s_context.read(cx).value().trim().is_empty() {
                            return;
                        }
                        let Some(K8sDiscovery::Loaded(summary)) = form.k8s_contexts_state(cx)
                        else {
                            return;
                        };
                        let Some(picked) = summary
                            .current_context
                            .clone()
                            .or_else(|| summary.contexts.first().map(|c| c.name.clone()))
                        else {
                            return;
                        };
                        form.k8s_context
                            .update(cx, |input, cx| input.set_value(picked, window, cx));
                        workspace.sync_k8s_discovery(false, None, window, cx);
                    },
                },
                window,
                cx,
            );
        }
        if load_namespaces && let Some(ns_key) = ns_key {
            self.spawn_k8s_load(
                ns_key,
                debounce,
                K8sLoad {
                    key_now: crate::connection_form::ConnectionForm::k8s_namespace_key,
                    cache: |form| &mut form.k8s_namespaces,
                    fetch: |(kubeconfig, kubectl, context)| {
                        crate::db::k8s::list_namespaces(
                            (!kubectl.is_empty()).then(|| Path::new(kubectl)),
                            (!kubeconfig.is_empty()).then(|| Path::new(kubeconfig)),
                            context,
                        )
                    },
                    on_loaded: |_, _, _| {},
                },
                window,
                cx,
            );
        }
        if load_resources && let Some(res_key) = res_key {
            self.spawn_k8s_load(
                res_key,
                debounce,
                K8sLoad {
                    key_now: crate::connection_form::ConnectionForm::k8s_resource_key,
                    cache: |form| &mut form.k8s_resources,
                    fetch: |(kubeconfig, kubectl, context, namespace, kind)| {
                        crate::db::k8s::list_resources(
                            (!kubectl.is_empty()).then(|| Path::new(kubectl)),
                            (!kubeconfig.is_empty()).then(|| Path::new(kubeconfig)),
                            context,
                            namespace,
                            *kind,
                        )
                    },
                    on_loaded: |_, _, _| {},
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn pick_k8s_context(
        &mut self,
        context: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        form.k8s_context
            .update(cx, |input, cx| input.set_value(context, window, cx));
        form.error = None;
        form.test = None;
        self.sync_k8s_discovery(false, None, window, cx);
    }

    pub(crate) fn pick_k8s_namespace(
        &mut self,
        namespace: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        form.k8s_namespace
            .update(cx, |input, cx| input.set_value(namespace, window, cx));
        form.error = None;
        form.test = None;
        self.sync_k8s_discovery(false, None, window, cx);
    }

    pub(crate) fn pick_k8s_resource(
        &mut self,
        resource: String,
        port: Option<u16>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else {
            return;
        };
        form.k8s_resource
            .update(cx, |input, cx| input.set_value(resource, window, cx));
        if let Some(port) = port {
            form.k8s_port.update(cx, |input, cx| {
                input.set_value(port.to_string(), window, cx)
            });
        }
        form.error = None;
        form.test = None;
        cx.notify();
    }

    fn render_ssm_setup(&self, t: Theme, cx: &mut Context<Self>) -> Div {
        use crate::db::ssm::dependencies::Status as ToolStatus;
        let form = self.form.as_ref().expect("form is open");
        let mut setup = div()
            .px(px(layout::SPACE_LG))
            .py(px(layout::SPACE_SM))
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_SM))
            .text_size(px(layout::chrome(layout::TEXT_SM)));
        for (index, (label, url)) in [
            (crate::i18n::t("forms.aws_cli"), "https://docs.aws.amazon.com/cli/latest/userguide/getting-started-install.html"),
            (crate::i18n::t("forms.session_manager_plugin"), "https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html"),
        ].into_iter().enumerate() {
            let status = form.ssm_dependencies.as_ref().map(|results| &results[index]);
            let title = match status {
                _ if form.ssm_checking => crate::i18n::t("chat.setup.checking"),
                Some(ToolStatus::Found(_)) => crate::i18n::t("forms.found"),
                Some(ToolStatus::Missing) => crate::i18n::t("forms.missing"),
                Some(ToolStatus::WrongExecutable(_)) => crate::i18n::t("forms.wrong_executable"),
                // Unavailable, and any status a newer ssm-tunnel adds.
                Some(_) => crate::i18n::t("forms.couldn_t_run"),
                None => crate::i18n::t("chat.setup.checking"),
            };
            let mut row = div().flex().flex_col().gap(px(layout::SPACE_XS))
                .child(div().flex().items_center().justify_between().gap(px(layout::SPACE_MD))
                    .child(div().text_color(t.text).child(label))
                    .child(div().debug_selector(move || format!("ssm-status-{index}: {title}")).text_color(t.text_muted).child(title)));
            if let Some(ToolStatus::Unavailable(message) | ToolStatus::WrongExecutable(message)) = status {
                row = row.child(div().text_color(t.text_muted).child(message.clone()));
            }
            if matches!(status, Some(ToolStatus::Missing | ToolStatus::Unavailable(_) | ToolStatus::WrongExecutable(_))) {
                row = row.child(div().flex().flex_wrap().items_center().gap(px(layout::SPACE_SM))
                    .child(div().rounded(px(layout::RADIUS_CONTROL)).border_1().border_color(t.border).bg(t.element_active)
                        .child(button(("ssm-choose", index), crate::i18n::t("forms.choose_executable"), Tone::Primary, Control::Compact, t)
                        .debug_selector(move || format!("ssm-choose-{index}"))
                        .on_click(cx.listener(move |workspace, _, window, cx| {
                            if let Some(form) = &mut workspace.form {
                                form.ssm_advanced = true;
                                let input = if index == 0 { form.ssm_aws_cli.clone() } else { form.ssm_plugin.clone() };
                                cx.notify();
                                workspace.browse_into(input, window, cx);
                            }
                        }))))
                    .child(button(("ssm-install", index), crate::i18n::t("chat.setup.installation_guide"), Tone::Quiet, Control::Compact, t)
                        .debug_selector(move || format!("ssm-install-{index}"))
                        .on_click(move |_, _, cx| cx.open_url(url))));
            }
            setup = setup.child(row);
        }
        setup
            .child(div().text_color(t.text_muted).child(crate::i18n::t(
                "forms.checks_installed_tools_only_use_test_to",
            )))
            .child(
                div().flex().child(
                    div()
                        .rounded(px(layout::RADIUS_CONTROL))
                        .border_1()
                        .border_color(t.border)
                        .bg(t.element_active)
                        .child(
                            button(
                                "ssm-check-again",
                                crate::i18n::t("chat.setup.check_again"),
                                Tone::Primary,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(|| "ssm-check-again".into())
                            .disabled(form.ssm_checking)
                            .on_click(cx.listener(
                                |workspace, _, _, cx| {
                                    workspace.check_ssm_dependencies(cx);
                                },
                            )),
                        ),
                ),
            )
    }

    fn create_database_file(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else { return };
        let target = form.target();
        if !target.can_create_database_file() || form.creating_database.is_some() {
            return;
        }
        let directory = crate::store::home().unwrap_or_else(|_| PathBuf::from("/"));
        let chosen = cx.prompt_for_new_path(&directory, Some("database.duckdb"));
        let executor = cx.background_executor().clone();
        form.creating_database = Some(cx.spawn_in(window, async move |workspace, cx| {
            let result = match chosen.await {
                Ok(Ok(Some(path))) => {
                    Some(spawn_blocking(&executor, move || target.create_database_file(path)).await)
                }
                Ok(Err(error)) => Some(Err(error.to_string())),
                Ok(Ok(None)) | Err(_) => None,
            };
            _ = workspace.update_in(cx, |workspace, window, cx| {
                let Some(form) = &mut workspace.form else {
                    return;
                };
                let Some(task) = form.creating_database.take() else {
                    return;
                };
                task.detach();
                form.needs_focus = Some(form.path.clone());
                match result {
                    Some(Ok(path)) => {
                        form.path
                            .update(cx, |field, cx| field.set_value(path, window, cx));
                        form.error = None;
                        form.test = None;
                        form.notice = None;
                    }
                    Some(Err(message)) => {
                        form.notice = None;
                        form.error = Some(message);
                    }
                    None => {}
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The native Open dialog, for a file found rather than typed into
    /// `input`. A dismissed dialog leaves the field as it was.
    fn browse_into(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wallet = self
            .form
            .as_ref()
            .is_some_and(|form| form.uses_oracle_wallet() && input == form.root_certificate);
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: !wallet,
            directories: wallet,
            multiple: false,
            prompt: Some(crate::i18n::t("forms.choose").into()),
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let chosen = chosen.await;
            _ = workspace.update_in(cx, |workspace, window, cx| match chosen {
                Ok(Ok(Some(paths))) => {
                    let (Some(path), Some(form)) = (paths.into_iter().next(), &mut workspace.form)
                    else {
                        return;
                    };
                    // The dialog does not hold the window: by now the form may
                    // be another one, or its field gone with the engine or a
                    // switch, and the pick no longer has anywhere to go.
                    if form.creating_database.is_some()
                        || !shown_file_fields(form, cx).contains(&&input)
                        || wallet != (form.uses_oracle_wallet() && input == form.root_certificate)
                    {
                        return;
                    }
                    let path = path.to_string_lossy().into_owned();
                    if input == form.ssm_aws_cli || input == form.ssm_plugin {
                        form.ssm_dependencies = None;
                    }
                    input.update(cx, |input, cx| input.set_value(path, window, cx));
                    form.needs_focus = Some(input);
                    // A pass was for the file that was there before.
                    form.error = None;
                    form.test = None;
                    cx.notify();
                }
                Ok(Err(error)) => workspace.note(error.to_string(), cx),
                Ok(Ok(None)) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Closes the form without saving, from its ×, Cancel or Escape.
    pub(crate) fn close_form(&mut self, cx: &mut Context<Self>) {
        if !self
            .form
            .take()
            .and_then(|form| form.return_palette)
            .is_some_and(|list| self.resume_palette(list, cx))
        {
            self.refocus_front();
        }
        cx.notify();
    }

    /// Where an import's connections go, asked before any is added: a new
    /// project named for the client by default, one already made, or none.
    /// The dialogs, under a focus of their own that the one going up takes
    /// from whatever held the keyboard: left in the editor or the grid behind
    /// it, `enter` went on editing what the dialog covers.
    pub(crate) fn dialog_layer(
        &self,
        dialogs: impl IntoIterator<Item = (&'static str, Option<AnyElement>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (names, dialogs): (Vec<_>, Vec<_>) = dialogs
            .into_iter()
            .filter_map(|(name, dialog)| Some((name, dialog?)))
            .unzip();
        let front = names.last().copied();
        let behind = self.dialog_in_front.replace(front);
        let raised = behind != front;
        if dialogs.is_empty() {
            // The last one closing unmounts the keyboard with it. Handed back
            // only after the frame, and only if nothing took it during it:
            // Edit anyway puts it in the cell input the grid opens as it draws.
            if self.dialog_focus.contains_focused(window, cx) {
                let stranded = window.focused(cx);
                cx.on_next_frame(window, move |workspace, window, cx| {
                    let before = workspace.focus_before_dialog.take();
                    if window.focused(cx) != stranded {
                        return;
                    }
                    // Back where it was taken from while that is still drawn:
                    // a cell input the mode prompt went up over waits there
                    // for the `enter` that commits it.
                    match (before, workspace.form.as_mut()) {
                        (Some(before), _) if workspace.focus.contains(&before, window) => {
                            before.focus(window, cx)
                        }
                        (_, Some(form)) => form.needs_focus = Some(form.lead_field()),
                        (_, None) => workspace.refocus_front(),
                    }
                    cx.notify();
                });
            }
            return None;
        }
        if behind.is_none() && !self.dialog_focus.contains_focused(window, cx) {
            self.focus_before_dialog.replace(window.focused(cx));
        }
        // The palette and MCP popover draw over dialogs without changing which
        // one is in front, so an approval under either is not being shown.
        let covered = self.palette.is_some() || self.agent_popover_open;
        // An approval's Approve counts its wait from when the person can see the
        // dialog: raised to the front, a different call come to the front, or
        // the palette over it gone.
        if front == Some("agent-approval")
            && let Some(id) = self.front_approval_id()
        {
            if covered {
                // Forgotten, so it is revealed afresh once the palette goes;
                // the window still asks for attention once, as it may be
                // behind another application.
                if self.agent.revealed.is_some() || self.agent.attended != Some(id) {
                    cx.on_next_frame(window, move |workspace, window, cx| {
                        if workspace.agent.attended != Some(id) {
                            workspace.reveal_approval(window, cx);
                        }
                        workspace.agent.revealed = None;
                    });
                }
            } else if raised || self.agent.revealed != Some(id) {
                cx.on_next_frame(window, |workspace, window, cx| {
                    workspace.reveal_approval(window, cx)
                });
            }
        }
        // An Approve is live only while its own dialog is the one in front and
        // nothing covers it: a dialog or the palette raised over it, or another
        // call in front of it, ends the arm, so what is shown again is armed
        // afresh.
        if self.agent.armed.is_some()
            && (covered
                || front != Some("agent-approval")
                || self.front_approval_id() != self.agent.armed)
        {
            cx.on_next_frame(window, |workspace, _, cx| {
                if workspace.palette.is_some()
                    || workspace.agent_popover_open
                    || workspace.dialog_in_front.get() != Some("agent-approval")
                    || workspace.front_approval_id() != workspace.agent.armed
                {
                    workspace.agent.armed = None;
                    cx.notify();
                }
            });
        }
        if raised {
            // Every dialog opens on its primary button, as a native one does,
            // except the one that ends the user's transaction and the one that
            // widens what an agent may reach: they open on Cancel, so an `enter`
            // held or repeated from the click that raised them cancels rather
            // than commits, discards or grants. The ring is drawn by the dialogs
            // above, before this ran.
            let first = match front {
                // Cancel, wherever a failed transaction's missing Commit puts it.
                Some("end-transaction") => self.dialog_buttons().saturating_sub(1),
                Some("board-leave") => self.dialog_buttons() - 1,
                _ => first_choice(front),
            };
            self.dialog_choice.set(first);
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
        // The palette is stacked over the dialogs and holds the keyboard
        // itself. A field inside the dialog in front keeps it, but not one in
        // a dialog another has just gone up over, or come down off with the
        // focused button in it.
        if self.palette.is_none() && (raised || !self.dialogs_hold_keyboard(window, cx)) {
            if front == Some("settings") {
                self.settings_search.focus_handle(cx).focus(window, cx);
            } else if front == Some("text-editor")
                && let Some(open) = self.text_editor_in_front()
            {
                // As it opens, and again as a prompt over it goes.
                open.editor
                    .update(cx, |editor, cx| editor.focus(window, cx));
            } else {
                self.dialog_focus.focus(window, cx);
            }
        }
        Some(
            Self::dialog_steps(div(), cx)
                .absolute()
                .inset_0()
                .track_focus(&self.dialog_focus)
                .key_context("Dialog")
                .on_action(cx.listener(Self::confirm_dialog))
                .on_action(cx.listener(|workspace, _: &TickDialogBox, window, cx| {
                    let ringed = workspace.dialog_checkbox()
                        && workspace.dialog_choice.get() + 1 == workspace.dialog_buttons();
                    match ringed {
                        true => workspace.confirm_dialog(&ConfirmDialog, window, cx),
                        false => cx.propagate(),
                    }
                }))
                .children(dialogs)
                .into_any_element(),
        )
    }

    /// A dialog's button in the ring that marks the one `enter` presses,
    /// counted from the right so the primary is 0. Every button wears the
    /// frame, pulled out by its own width, so moving the ring moves nothing.
    pub(crate) fn choice(
        &self,
        dialog: &'static str,
        from_right: usize,
        button: impl IntoElement,
        t: Theme,
    ) -> Div {
        let chosen =
            self.dialog_in_front.get() == Some(dialog) && self.dialog_choice.get() == from_right;
        div()
            .debug_selector(|| format!("{dialog}-{from_right}"))
            .m(px(-2.))
            .p(px(1.))
            .border_1()
            .rounded(px(layout::RADIUS_CONTROL + 2.))
            .border_color(match chosen {
                true => t.accent.into(),
                false => gpui::transparent_black(),
            })
            .child(button)
    }

    /// How many controls the dialog in front has to move the ring across:
    /// its buttons, then its "Don't ask again" box or its project, which sit
    /// left of and above them. None for the import and the schema export,
    /// forms with controls of their own, which Tab moves the keyboard itself
    /// through.
    fn dialog_buttons(&self) -> usize {
        let checkbox = usize::from(self.dialog_checkbox());
        match self.dialog_in_front.get() {
            Some("stale-edit") => {
                let editing = self
                    .profile()
                    .and_then(|profile| profile.session.stale_edit.as_ref())
                    .is_some_and(|stale| stale.resume.is_some());
                if editing { 3 + checkbox } else { 2 }
            }
            Some("import-choice") => 3,
            Some("pending-export") => {
                let all = self
                    .profile()
                    .and_then(|profile| profile.session.pending_export.as_ref())
                    .is_some_and(|pending| pending.offers_every_row());
                if all { 3 } else { 2 }
            }
            Some("extension-mismatch") => 2,
            Some("stable-import") => self.stable_import_buttons(),
            Some("board-leave") => {
                if self.board_leave.as_ref().is_some_and(|l| l.save) {
                    3
                } else {
                    2
                }
            }
            Some("unsaved") => 3,
            Some("about") => 4,
            // Forms with fields and a list of their own, which Tab moves the
            // keyboard through and whose buttons act through their own handlers.
            // The role form's Tab reaches its buttons (`step_role_form`).
            Some(
                "board" | "import-rows" | "schema-export" | "csv-options" | "filter-picker"
                | "role-form" | "settings" | "text-editor",
            )
            | None => 0,
            Some("show-grants") => 1,
            // Deny alone: Approve is click-only and never a stop.
            Some("agent-approval") => 1,
            Some("agent-audit") => 1,
            // Commit is not offered over a failed transaction.
            Some("end-transaction") => match self
                .profile()
                .is_some_and(crate::session::Profile::transaction_failed)
            {
                true => 2,
                false => 3,
            },
            Some(_) => 2 + checkbox,
        }
    }

    /// Whether the dialog in front offers to stop asking: the run prompt over
    /// a kind that can be silenced or a statement dbdelve cannot parse, and the
    /// stale-edit prompt over an edit.
    pub(crate) fn dialog_checkbox(&self) -> bool {
        let Some(profile) = self.profile() else {
            return false;
        };
        match self.dialog_in_front.get() {
            Some("pending-run") => profile.session.pending_run.as_ref().is_some_and(|pending| {
                match sql::gate(&pending.verdict, profile.mode, &profile.confirmed) {
                    Some(Stop::Confirm(kind)) => kind.suppressible(),
                    Some(Stop::RunOnce) => pending.own_run,
                    _ => false,
                }
            }),
            Some("stale-edit") => profile
                .session
                .stale_edit
                .as_ref()
                .is_some_and(|stale| stale.resume.is_some()),
            _ => false,
        }
    }

    /// Whether the keyboard is somewhere the dialogs' Tab order reaches: in
    /// the dialogs, or in a cleanup notice shown above them.
    fn dialogs_hold_keyboard(&self, window: &Window, cx: &App) -> bool {
        if self.cleanup_focus.contains_focused(window, cx) {
            return true;
        }
        // A dialog stacked over Settings shares the layer but has its own Tab order.
        if self.settings_open {
            let in_settings = self.settings_focus.contains_focused(window, cx);
            if self.dialog_in_front.get() == Some("settings") {
                // A newly focused Custom field isn't in the previous frame's focus tree yet.
                return in_settings
                    || matches!(&self.custom_limit, Some((LimitTarget::Default, input))
                        if input.focus_handle(cx).is_focused(window));
            }
            if in_settings {
                return false;
            }
        }
        self.dialog_focus.contains_focused(window, cx)
    }

    /// `tab` and `shift-tab` through the dialogs, on anything in their Tab order.
    pub(super) fn dialog_steps(element: Div, cx: &mut Context<Self>) -> Div {
        element
            .on_action(
                cx.listener(|workspace, _: &PreviousDialogButton, window, cx| {
                    workspace.step_dialog_button(true, window, cx)
                }),
            )
            .on_action(cx.listener(|workspace, _: &NextDialogButton, window, cx| {
                workspace.step_dialog_button(false, window, cx)
            }))
    }

    fn step_dialog_button(&mut self, leftward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_in_front.get() == Some("role-form") {
            self.step_role_form(leftward, window, cx);
            return;
        }
        let buttons = self.dialog_buttons();
        if buttons == 0 {
            self.step_dialog_focus(leftward, window, cx);
            return;
        }
        // The ring is where the keyboard is, so the layer takes it back from
        // anything inside that took it, or `enter` would go there instead.
        if !self.dialog_focus.is_focused(window) {
            self.dialog_focus.focus(window, cx);
        }
        let choice = self.dialog_choice.get();
        self.dialog_choice.set(match leftward {
            true => (choice + 1) % buttons,
            false => (choice + buttons - 1) % buttons,
        });
        cx.notify();
    }

    /// Tab order through the import's controls, kept inside the dialog. Its
    /// preview grid and its SQL are passed over: each binds `tab` itself, and
    /// once in either the keyboard could never Tab back out.
    pub(crate) fn step_dialog_focus(
        &mut self,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A wheel scroll may have unmounted the focused button. Bring its
        // neighbours back before asking GPUI to step to the next control.
        if self.dialog_in_front.get() == Some("settings")
            && self.settings_focus.is_focused(window)
            && let Some(cursor) = &mut self.shortcut_cursor
            && cursor.index < self.settings_list.item_count()
        {
            self.settings_list.scroll_to(gpui::ListOffset {
                item_ix: cursor.index.saturating_sub(1),
                offset_in_item: gpui::px(0.),
            });
            cursor.resume_backward = Some(backward);
            cx.notify();
            return;
        }
        let passed_over = self
            .profile()
            .and_then(|profile| profile.session.import_rows.as_ref())
            .map(|dialog| vec![dialog.preview.focus_handle(cx), dialog.sql.focus_handle(cx)])
            .unwrap_or_default();
        let mut first = None;
        loop {
            match backward {
                true => window.focus_prev(cx),
                false => window.focus_next(cx),
            }
            let focused = window.focused(cx);
            let landed = self.dialogs_hold_keyboard(window, cx)
                && !passed_over
                    .iter()
                    .any(|handle| handle.contains_focused(window, cx));
            if landed || focused.is_none() {
                break;
            }
            match &first {
                None => first = focused,
                Some(first) if Some(first) == focused.as_ref() => {
                    self.dialog_focus.focus(window, cx);
                    break;
                }
                Some(_) => {}
            }
        }
        cx.notify();
    }

    /// `enter` presses the button the ring is on, in the dialog drawn in
    /// front, and ticks or unticks its box -- wherever focus is inside it.
    /// The import has no ring: a control there that holds focus itself takes
    /// the key as it would anywhere.
    pub(crate) fn confirm_dialog(
        &mut self,
        _: &ConfirmDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_buttons() == 0 && !self.dialog_focus.is_focused(window) {
            cx.propagate();
            return;
        }
        let choice = self.dialog_choice.get();
        let Some(dialog) = self.dialog_in_front.get() else {
            return;
        };
        let session = self.profile().map(|profile| &profile.session);
        let editing = session
            .and_then(|session| session.stale_edit.as_ref())
            .is_some_and(|stale| stale.resume.is_some());
        let deleting = session.and_then(|session| session.pending_delete.clone());
        let running = session.is_some_and(|session| {
            matches!(session.active_query(), Some(QueryState::Running { .. }))
        });
        let every_row = session
            .and_then(|session| session.pending_export.as_ref())
            .is_some_and(|pending| pending.offers_every_row());
        match (dialog, choice) {
            ("import-choice", 0) => self.confirm_import(window, cx),
            ("import-choice", 2) => self.open_palette(PaletteMode::ImportProject, window, cx),
            ("import-choice", _) => {
                self.pending_import = None;
                cx.notify();
            }
            ("stable-import", choice) => self.answer_stable_import(choice, cx),
            ("about", choice) => self.answer_about(choice, window, cx),
            ("stale-edit", 3) if editing => self.toggle_stale_dont_ask(cx),
            ("stale-edit", 0) if editing => self.edit_stale_anyway(window, cx),
            ("stale-edit", 0) => self.refresh_stale(window, cx),
            ("stale-edit", 1) if editing => self.refresh_stale(window, cx),
            ("stale-edit", _) => _ = self.cancel_stale_edit(cx),
            ("queue-failure", 0) => self.continue_queue(cx),
            ("queue-failure", _) => self.stop_queue(cx),
            ("pending-run", 2) => self.toggle_dont_ask(cx),
            ("pending-export", 0) => self.answer_pending_export(every_row, cx),
            ("pending-export", 1) if every_row => self.answer_pending_export(false, cx),
            ("pending-export", _) => _ = self.cancel_pending_export(cx),
            ("extension-mismatch", 0) => self.answer_extension_warning(false, cx),
            ("extension-mismatch", _) => self.answer_extension_warning(true, cx),
            ("pending-run", 0) => self.approve_pending_run(cx),
            ("pending-run", _) => self.cancel_pending_run(cx),
            ("agent-visibility", 0) => self.confirm_agent_visibility(cx),
            ("agent-visibility", _) => _ = self.cancel_agent_visibility(cx),
            ("agent-writes-auto", 0) => self.confirm_agent_writes_auto(cx),
            ("agent-writes-auto", _) => _ = self.cancel_agent_writes_auto(cx),
            // Every index denies: no key approves an agent's call.
            ("agent-approval", _) => _ = self.deny_front_approval(cx),
            ("agent-audit", _) => _ = self.close_agent_audit(cx),
            ("discard", 0) => self.confirm_discard_close(window, cx),
            ("discard", _) => _ = self.cancel_discard_close(cx),
            ("board-leave", choice) => {
                let offset = usize::from(self.board_leave.as_ref().is_some_and(|l| !l.save));
                self.answer_board_leave(choice + offset, window, cx);
            }
            ("quit", 0) => self.confirm_quit(cx),
            ("quit", _) => _ = self.cancel_quit(cx),
            ("forget-file", 0) => self.confirm_forget_file(cx),
            ("forget-file", _) => _ = self.cancel_forget_file(cx),
            ("end-transaction", choice) => match self.end_transaction_choice(choice) {
                Some(verb) => self.end_transaction_for_auto(verb, window, cx),
                None => _ = self.cancel_auto_commit_prompt(cx),
            },
            ("delete", 0) => match deleting {
                Some(PendingDelete::Query(name)) => self.delete_saved_query(name, window, cx),
                Some(PendingDelete::Folder(name, _)) => self.delete_folder(name, cx),
                None => {}
            },
            ("delete", _) => _ = self.cancel_delete_query(cx),
            // The button is disabled while the batch runs.
            ("apply-review", 0) if !running => self.run_apply_review(cx),
            ("apply-review", 1) => _ = self.close_apply_review(cx),
            ("show-ddl", 0) => _ = self.close_ddl_view(cx),
            ("show-grants", _) => _ = self.close_grants_view(cx),
            // Apply, which does nothing while the options are not valid.
            ("csv-options", _) => self.apply_csv_options(cx),
            ("role-form", 0) => self.submit_role_form(window, cx),
            ("role-form", _) => _ = self.close_role_form(cx),
            ("show-ddl", _) => self.copy_shown_ddl(cx),
            _ => {}
        }
    }

    /// Where an import's connections can go, a group per separator: a new
    /// project named for the client unless one already is, the projects
    /// there are, and none.
    pub(crate) fn import_destinations(&self) -> Option<Vec<Vec<Option<String>>>> {
        let pending = self.pending_import.as_ref()?;
        let known = self.projects.iter().map(|project| project.name.clone());
        let suggested = crate::i18n::tf(
            "forms.imported_from",
            &[("pending_source_label", &(pending.source.label()))],
        );
        let mut groups = Vec::new();
        if !self
            .projects
            .iter()
            .any(|project| project.name == suggested)
        {
            groups.push(vec![Some(suggested)]);
        }
        if !self.projects.is_empty() {
            groups.push(known.map(Some).collect());
        }
        groups.push(vec![None]);
        Some(groups)
    }

    pub(crate) fn set_import_project(&mut self, project: Option<String>) {
        if let Some(pending) = &mut self.pending_import {
            pending.project = project;
        }
    }

    /// Whether picking `project` for the import makes it.
    pub(crate) fn import_makes(&self, project: &Option<String>) -> bool {
        project
            .as_ref()
            .is_some_and(|name| !self.projects.iter().any(|known| &known.name == name))
    }

    pub(crate) fn render_import_choice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let pending = self.pending_import.as_ref()?;
        let source = pending.source.label();
        let groups = self.import_destinations()?;
        let new: Vec<Option<String>> = groups
            .iter()
            .flatten()
            .filter(|project| self.import_makes(project))
            .cloned()
            .collect();
        let marked = new.clone();
        let picker = Self::dropdown(
            "import-project",
            pending.project.clone(),
            groups,
            move |project| match project {
                None => crate::i18n::t("sidebar.no_project").into(),
                Some(name) if new.contains(project) => {
                    crate::i18n::tf("palette.new_project_2", &[("name", &name)]).into()
                }
                Some(name) => name.clone().into(),
            },
            move |project| {
                let path = match project {
                    None => return None,
                    Some(_) if marked.contains(project) => icon::PLUS,
                    Some(_) => icon::PROJECT,
                };
                Some(row_icon(t, path).into_any_element())
            },
            |workspace, project, _, _| workspace.set_import_project(project),
            cx,
        );
        let count = pending.fresh;
        let heading = crate::i18n::tf(
            if count == 1 {
                "forms.import_connection_from"
            } else {
                "forms.import_connections_from"
            },
            &[("count", &count), ("source", &source)],
        );

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, &heading))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("forms.choose_the_project_they_join")),
                        )
                        .child(self.choice(
                            "import-choice",
                            2,
                            self.labelled_field(crate::i18n::t("form.project"), picker, cx),
                            t,
                        ))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "import-choice",
                                        1,
                                        button(
                                            "cancel-import",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            cx.listener(|workspace, _, _, cx| {
                                                workspace.pending_import = None;
                                                cx.notify();
                                            }),
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "import-choice",
                                        0,
                                        button(
                                            "confirm-import",
                                            crate::i18n::t("settings.button.import"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            cx.listener(|workspace, _, window, cx| {
                                                workspace.confirm_import(window, cx);
                                            }),
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn labelled_field(
        &self,
        label: &'static str,
        control: impl IntoElement,
        cx: &App,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(layout::SPACE_XS))
            .child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme(cx).text_muted)
                    .child(label),
            )
            .child(control)
    }

    /// What `cmd+w` asks before it takes unapplied cell edits with the tab.
    pub(crate) fn render_reference_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let popup = self.reference_popup.as_ref()?;
        let at = popup.at?;
        let rows: Vec<AnyElement> = match &popup.choices {
            None => vec![note(t, crate::i18n::t("chat.setup.checking"))],
            Some(choices) if choices.is_empty() => {
                vec![note(t, crate::i18n::t("forms.no_rows_reference_this_key"))]
            }
            Some(choices) => choices
                .iter()
                .map(|(index, label, answer)| {
                    let index = *index;
                    if let Err(message) = answer {
                        return div()
                            .px(px(layout::SPACE_SM))
                            .py(px(layout::SPACE_XS))
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .child(div().text_color(t.text_muted).child(label.clone()))
                            .child(div().text_color(t.danger).child(crate::i18n::tf(
                                "palette.could_not_check",
                                &[("message", &message)],
                            )))
                            .into_any_element();
                    }
                    div()
                        .id(("reference-choice", index))
                        .px(px(layout::SPACE_SM))
                        .py(px(layout::SPACE_XS))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text)
                        .cursor_pointer()
                        .hover(|row| row.bg(t.element_hover))
                        .child(label.clone())
                        .on_click(cx.listener(move |workspace, _, window, cx| {
                            if let Some(popup) = workspace.reference_popup.take() {
                                workspace.open_listed_reference(&popup.source, index, window, cx);
                            }
                        }))
                        .into_any_element()
                })
                .collect(),
        };

        Some(
            div()
                .id("reference-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .child(
                    div()
                        .absolute()
                        .left(at.x)
                        .top(at.y)
                        .min_w(px(180.))
                        .max_w(px(420.))
                        .p(px(layout::SPACE_XS))
                        .flex()
                        .flex_col()
                        .rounded(px(layout::RADIUS_CONTROL))
                        .map(|card| frosted_card(card, t))
                        .border_1()
                        .border_color(t.border)
                        .children(rows)
                        // Out of the panel, not on the backdrop: a press on a
                        // choice is also a press on the backdrop, and closing
                        // there drops the choice before its click lands.
                        .on_mouse_down_out(cx.listener(|workspace, _, _, cx| {
                            workspace.reference_popup = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    /// The discard prompt's title and its sentence.
    pub(crate) fn discard_question(
        &self,
        pending: &crate::session::PendingDiscard,
        cx: &App,
    ) -> (&'static str, String) {
        // Close All Tabs holds the unsaved files with them, for the question
        // after this one.
        let held = 1 + pending
            .also
            .iter()
            .filter(|tab| self.would_lose_on_close(**tab, cx))
            .count();
        // Only a close drops a text editor's text.
        let text = matches!(pending.then, crate::session::AfterEdits::Close { .. })
            && self.profile().is_some_and(|profile| {
                pending
                    .tabs()
                    .any(|tab| profile.session.has_unsaved_text(Some(tab), cx))
            });
        match pending.row {
            _ if held > 1 => (
                crate::i18n::t("forms.close_tabs"),
                crate::i18n::tf(
                    match text {
                        true => "forms.tabs_have_unsaved_text_or_cell_edits",
                        false => "forms.tabs_have_cell_edits_that_have_not",
                    },
                    &[("held", &held)],
                ),
            ),
            Some(_) => pending.then.discards_refused_row(),
            None if text => (
                crate::i18n::t("palette.close_tab"),
                crate::i18n::t("forms.this_tab_has_unsaved_text_or_cell_edits").into(),
            ),
            None => pending.then.discards(),
        }
    }

    pub(crate) fn render_discard_confirmation(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let pending = self.profile()?.session.pending_discard.as_ref()?;
        if pending.unsaved {
            return None;
        }
        let (title, sentence) = self.discard_question(pending, cx);
        let cancel_workspace = cx.entity().downgrade();
        let discard_workspace = cancel_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, title))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                // The edits are held against the fetched rows
                                // and never written to them, so whatever
                                // replaces or closes them is the moment they
                                // stop existing.
                                .child(sentence),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "discard",
                                        1,
                                        button(
                                            "cancel-discard-close",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel_workspace.update(cx, |workspace, cx| {
                                                    workspace.cancel_discard_close(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "discard",
                                        0,
                                        button(
                                            "confirm-discard-close",
                                            crate::i18n::t("toolbar.discard"),
                                            Tone::Danger,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = discard_workspace.update(
                                                    cx,
                                                    |workspace, cx| {
                                                        workspace.confirm_discard_close(window, cx);
                                                    },
                                                );
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Remove / Keep, over a recent file found gone when its row was opened.
    pub(crate) fn render_forget_file(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let path = self.profile()?.session.pending_forget.as_ref()?;
        Some(self.question(
            "forget-file",
            crate::i18n::t("palette.verb.open"),
            crate::i18n::tf(
                "forms.is_not_there_any_more_remove_it",
                &[("value1", &(crate::sql_file::file_name(path)))],
            ),
            [
                (
                    "keep-file",
                    crate::i18n::t("forms.keep"),
                    Tone::Quiet,
                    |workspace, _, cx| {
                        workspace.cancel_forget_file(cx);
                    },
                ),
                (
                    "forget-file",
                    crate::i18n::t("palette.verb.remove"),
                    Tone::Primary,
                    |workspace, _, cx| workspace.confirm_forget_file(cx),
                ),
            ],
            cx,
        ))
    }

    pub(super) fn render_board_leave(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let leave = self.board_leave.as_ref()?;
        if leave.saving {
            return Some(self.question(
                "board-leave",
                crate::i18n::t("forms.saving_dashboard"),
                crate::i18n::t("forms.the_tab_will_close_when_the_snapshot").into(),
                [],
                cx,
            ));
        }
        let cancel: (_, _, _, DialogAnswer) = (
            "board-leave-cancel",
            crate::i18n::t("menu.cancel"),
            Tone::Quiet,
            |w, _, cx| w.cancel_board_leave(cx),
        );
        let discard: (_, _, _, DialogAnswer) = (
            "board-leave-discard",
            crate::i18n::t("toolbar.discard"),
            Tone::Danger,
            |w, window, cx| w.answer_board_leave(1, window, cx),
        );
        Some(if leave.save {
            self.question(
                "board-leave",
                crate::i18n::t("forms.save_dashboard"),
                leave.message.clone(),
                [
                    cancel,
                    discard,
                    (
                        "board-leave-save",
                        crate::i18n::t("forms.save_snapshot"),
                        Tone::Primary,
                        |w, window, cx| w.answer_board_leave(0, window, cx),
                    ),
                ],
                cx,
            )
        } else {
            self.question(
                "board-leave",
                crate::i18n::t("forms.unsaved_changes"),
                leave.message.clone(),
                [cancel, discard],
                cx,
            )
        })
    }

    /// Buttons are supplied left to right, with the primary action last.
    fn question<const N: usize>(
        &self,
        name: &'static str,
        heading: &str,
        question: String,
        buttons: [(&'static str, &'static str, Tone, DialogAnswer); N],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = popup_theme(cx);
        let buttons = buttons
            .into_iter()
            .enumerate()
            .map(|(at, (id, label, tone, answer))| {
                let workspace = cx.entity().downgrade();
                let revision = self.board_leave.as_ref().map(|l| l.revision);
                self.choice(
                    name,
                    N - 1 - at,
                    button(id, label, tone, Control::Standard, t)
                        .when(name == "board-leave", |b| {
                            b.debug_selector(move || id.to_owned())
                        })
                        .on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |workspace, cx| {
                                if revision == workspace.board_leave.as_ref().map(|l| l.revision) {
                                    answer(workspace, window, cx);
                                }
                            });
                        }),
                    t,
                )
            });
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                dialog(t)
                    .child(section_label(t, heading))
                    .child(
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_SM)))
                            .text_color(t.text_muted)
                            .child(question),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(layout::SPACE_SM))
                            .children(buttons),
                    ),
            )
            .into_any_element()
    }

    /// An object's definition as the server wrote it, read-only: a header and a
    /// block that scrolls in the editor's face, drawn like the apply review's
    /// statement but with nothing to run, so there is no editor and no buffer
    /// behind it. Copy is the only way the text leaves.
    pub(crate) fn render_show_ddl(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = self.ddl_view_in_front()?;
        let t = popup_theme(cx);
        let code = fonts(cx).editor.clone();
        let syntax = self.engine().syntax();
        let text_size = px(layout::chrome(layout::TEXT_SM));
        let copyable = view
            .sections
            .iter()
            .any(|section| matches!(&section.text, DdlText::Ready(text) if !text.is_empty()));
        let highlight = cx.theme().highlight_theme.clone();
        // One definition as the dialog draws it. `suffix` tells the sections
        // of several apart; `scrolls` is whether this block scrolls itself,
        // which several leave to the list that holds them.
        let block = |text: &DdlText, name: &str, suffix: String, scrolls: bool| -> AnyElement {
            match text {
                DdlText::Loading => div()
                    .debug_selector({
                        let suffix = suffix.clone();
                        move || format!("show-ddl-loading{suffix}")
                    })
                    .text_color(t.text_muted)
                    .child(crate::i18n::t("views.reading_the_definition"))
                    .into_any_element(),
                DdlText::Failed(message) => div()
                    .debug_selector({
                        let suffix = suffix.clone();
                        move || format!("show-ddl-failed{suffix}")
                    })
                    .text_color(t.danger)
                    .child(message.clone())
                    .into_any_element(),
                DdlText::Ready(text) if text.is_empty() => div()
                    .debug_selector({
                        let suffix = suffix.clone();
                        move || format!("show-ddl-empty{suffix}")
                    })
                    .text_color(t.text_muted)
                    .child(crate::i18n::tf(
                        "forms.the_server_returned_no_definition_for",
                        &[("name", &name)],
                    ))
                    .into_any_element(),
                // Nothing moves in it, so it takes no smooth-scroll modifier.
                DdlText::Ready(text) => div()
                    .id(format!("show-ddl-text{suffix}"))
                    .debug_selector(move || format!("show-ddl-text{suffix}"))
                    .when(scrolls, |block| {
                        block
                            .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                            .overflow_y_scroll()
                    })
                    .font_family(code.clone())
                    .children(
                        code_lines(text, syntax, &highlight)
                            .into_iter()
                            .map(|line| div().child(line)),
                    )
                    .into_any_element(),
            }
        };
        let body = match view.sections.as_slice() {
            [only] => block(&only.text, &view.name, String::new(), true),
            sections => div()
                .id("show-ddl-sections")
                .debug_selector(|| "show-ddl-sections".into())
                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_MD))
                .children(sections.iter().enumerate().map(|(at, section)| {
                    let copy_workspace = cx.entity().downgrade();
                    let ready = matches!(&section.text, DdlText::Ready(text) if !text.is_empty());
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(layout::SPACE_XS))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(layout::SPACE_MD))
                                .child(section_label(t, &section.title))
                                .child(
                                    div()
                                        .debug_selector(move || format!("show-ddl-copy-{at}"))
                                        .child(
                                            button(
                                                format!("show-ddl-copy-{at}"),
                                                crate::i18n::t("result_grid.copy"),
                                                Tone::Quiet,
                                                Control::Compact,
                                                t,
                                            )
                                            .disabled(!ready)
                                            .on_click(
                                                move |_, _, cx| {
                                                    _ = copy_workspace.update(
                                                        cx,
                                                        |workspace, cx| {
                                                            workspace.copy_ddl_section(at, cx);
                                                        },
                                                    );
                                                },
                                            ),
                                        ),
                                ),
                        )
                        .child(block(
                            &section.text,
                            &section.title,
                            format!("-{at}"),
                            false,
                        ))
                }))
                .into_any_element(),
        };
        let close_workspace = cx.entity().downgrade();
        let copy_workspace = close_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, &view.heading()))
                        .child(div().text_size(text_size).child(body))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "show-ddl",
                                        1,
                                        button(
                                            "copy-shown-ddl",
                                            crate::i18n::t("result_grid.copy"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .disabled(!copyable)
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = copy_workspace.update(cx, |workspace, cx| {
                                                    workspace.copy_shown_ddl(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "show-ddl",
                                        0,
                                        button(
                                            "close-shown-ddl",
                                            crate::i18n::t("palette.close"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = close_workspace.update(cx, |workspace, cx| {
                                                    workspace.close_ddl_view(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What Quit asks while a transaction is open or a text editor holds
    /// unsaved text: quitting ends every session, the server rolls back what
    /// an open transaction ran, and the text is kept nowhere.
    pub(crate) fn render_quit(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.quit_prompt {
            return None;
        }
        let open = self.open_transactions();
        let unsaved = self.unsaved_text(cx);
        let mut said = Vec::new();
        if !open.is_empty() {
            said.push(crate::i18n::tf(
                "forms.a_transaction_is_open_on_quitting_ends",
                &[("open_join", &(open.join(", ")))],
            ));
        }
        if !unsaved.is_empty() {
            said.push(crate::i18n::tf(
                "forms.a_text_editor_holds_unsaved_text_on_quitting",
                &[("names", &(unsaved.join(", ")))],
            ));
        }
        if said.is_empty() {
            return None;
        }
        Some(self.question(
            "quit",
            crate::i18n::t("forms.quit"),
            said.join(" "),
            [
                (
                    "cancel-quit",
                    crate::i18n::t("menu.cancel"),
                    Tone::Quiet,
                    |workspace, _, cx| {
                        workspace.cancel_quit(cx);
                    },
                ),
                (
                    "confirm-quit",
                    crate::i18n::t("forms.quit"),
                    Tone::Danger,
                    |workspace, _, cx| workspace.confirm_quit(cx),
                ),
            ],
            cx,
        ))
    }

    /// What the Auto dialog's button `choice`, counted from the right, ends
    /// the transaction with; `None` for Cancel. Commit is not offered over a
    /// failed transaction, which moves the others one to the right.
    fn end_transaction_choice(&self, choice: usize) -> Option<&'static str> {
        let failed = self
            .profile()
            .is_some_and(crate::session::Profile::transaction_failed);
        let verbs: &[&'static str] = match failed {
            true => &["ROLLBACK"],
            false => &["COMMIT", "ROLLBACK"],
        };
        verbs.get(choice).copied()
    }

    /// What turning auto-commit back on asks while a transaction is open:
    /// commit it, roll it back, or leave it, with the statements it has run
    /// behind a toggle. Drawn only while the transaction is still open under
    /// a switch still reading Manual, so one that ended under the prompt
    /// draws nothing.
    pub(crate) fn render_end_transaction(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let prompt = profile.session.auto_commit_prompt.as_ref()?;
        if !profile.in_transaction || profile.auto_commit {
            return None;
        }
        let syntax = profile.config.engine().syntax();
        let statements = &profile.transaction_statements;
        let shown = prompt.statements_shown;
        // A failed transaction only rolls back: a `COMMIT` would roll it back
        // under a button that said otherwise.
        let failed = profile.transaction_failed();
        let at = |verb| {
            (0..3)
                .find(|choice| self.end_transaction_choice(*choice) == verb)
                .unwrap_or_default()
        };
        let highlight = cx.theme().highlight_theme.clone();
        let code = fonts(cx).editor.clone();
        let cancel = cx.entity().downgrade();
        let rollback = cancel.clone();
        let commit = cancel.clone();
        let toggle = cancel.clone();

        let list = shown.then(|| {
            div()
                .id("end-transaction-statement-list")
                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                .overflow_y_scroll()
                .p(px(layout::SPACE_SM))
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.surface)
                .font_family(code)
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text)
                .children(statements.iter().enumerate().map(|(i, statement)| {
                    div()
                        .debug_selector(move || format!("end-transaction-statement-{i}"))
                        .children(
                            code_lines(statement, syntax, &highlight)
                                .into_iter()
                                .map(|line| div().child(line)),
                        )
                }))
        });

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, crate::i18n::t("forms.auto_commit")))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(match failed {
                                    true => crate::i18n::t(
                                        "forms.the_transaction_open_on_this_connection_s",
                                    ),
                                    false => crate::i18n::t(
                                        "forms.a_transaction_is_open_on_this_connection",
                                    ),
                                }),
                        )
                        .child(
                            div()
                                .id("end-transaction-statements")
                                .debug_selector(|| "end-transaction-statements".into())
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_XS))
                                .cursor_pointer()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(row_icon(
                                    t,
                                    match shown {
                                        true => icon::CHEVRON_DOWN,
                                        false => icon::CHEVRON_RIGHT,
                                    },
                                ))
                                .child(crate::i18n::tf(
                                    "forms.statements_in_this_transaction",
                                    &[("statements_len", &(statements.len()))],
                                ))
                                .on_click(move |_, _, cx| {
                                    _ = toggle.update(cx, |workspace, cx| {
                                        workspace.toggle_auto_commit_statements(cx);
                                    });
                                }),
                        )
                        .children(list)
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "end-transaction",
                                        at(None),
                                        button(
                                            "cancel-end-transaction",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel.update(cx, |workspace, cx| {
                                                    workspace.cancel_auto_commit_prompt(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "end-transaction",
                                        at(Some("ROLLBACK")),
                                        button(
                                            "rollback-end-transaction",
                                            crate::i18n::t("toolbar.roll_back"),
                                            Tone::Danger,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = rollback.update(cx, |workspace, cx| {
                                                    workspace.end_transaction_for_auto(
                                                        "ROLLBACK", window, cx,
                                                    );
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .children((!failed).then(|| {
                                    self.choice(
                                        "end-transaction",
                                        at(Some("COMMIT")),
                                        button(
                                            "commit-end-transaction",
                                            crate::i18n::t("toolbar.commit"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = commit.update(cx, |workspace, cx| {
                                                    workspace.end_transaction_for_auto(
                                                        "COMMIT", window, cx,
                                                    );
                                                });
                                            },
                                        ),
                                        t,
                                    )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What making a connection visible to agents asks first: which hold the
    /// engine has while the profile is Read-only, and that rows an agent reads
    /// leave this machine. Nothing here asks a server; the facts are static.
    /// Nothing is drawn unless the prompt's profile is still in the list.
    pub(crate) fn render_agent_visibility(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let id = self.agent_visibility_prompt.as_deref()?;
        let profile = self.profiles.iter().find(|profile| profile.id == id)?;
        let mut facts = if profile.config.lives_with_its_connection() {
            vec![
                crate::i18n::t("forms.agents_can_read_the_files_below_while").into(),
                crate::i18n::t("forms.duckdb_enforces_read_only_access_files_opened").into(),
            ]
        } else {
            visibility_facts(
                profile.config.engine(),
                profile.config.agent_reads_are_held(),
                self.agent_mode(profile),
                self.agent_visibility_blocks_commits,
                self.agent_privileged_warning(profile).is_some(),
            )
        };
        if profile.config.session_only_visibility() {
            facts[0] = crate::i18n::t("forms.agents_get_a_separate_read_only_connection").into();
            facts[1] =
                crate::i18n::t("forms.disconnecting_reconnecting_or_losing_this_session_ends")
                    .into();
        }
        let cancel_workspace = cx.entity().downgrade();
        let confirm_workspace = cancel_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, crate::i18n::t("forms.agent_access")))
                        // Not in the label: it is upper-cased there, and a
                        // connection's name is spelt the way its owner wrote it.
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text)
                                .child(crate::i18n::tf(
                                    "forms.make_visible_to_agents",
                                    &[("profile_name", &profile.name)],
                                )),
                        )
                        .children(facts.into_iter().map(|fact| {
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(fact)
                        }))
                        .when(profile.config.lives_with_its_connection(), |dialog| {
                            let files = &self.agent.visibility_files;
                            dialog
                                .child(
                                    div()
                                        .id("agent-shared-files")
                                        .max_h(px(140.))
                                        .overflow_y_scroll()
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .when(files.is_empty(), |list| {
                                            list.child(crate::i18n::t(
                                                "forms.no_open_files_to_share",
                                            ))
                                        })
                                        .children(files.iter().filter_map(|(id, stamp)| {
                                            let file =
                                                profile.session.query_tab(*id)?.data_file()?;
                                            (file.stamp == *stamp)
                                                .then(|| div().child(ui::display_path(file.path())))
                                        })),
                                )
                                .when(!files.is_empty(), |dialog| {
                                    dialog.child(
                                        gpui_component::checkbox::Checkbox::new(
                                            "remember-agent-files",
                                        )
                                        .debug_selector(|| "remember-agent-files".into())
                                        .label(crate::i18n::t(
                                            "forms.keep_sharing_these_files_after_restart",
                                        ))
                                        .checked(self.agent.remember_files)
                                        .on_click(
                                            cx.listener(|w, on: &bool, _, cx| {
                                                w.agent.remember_files = *on;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                })
                        })
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "agent-visibility",
                                        1,
                                        button(
                                            "cancel-agent-visibility",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel_workspace.update(cx, |workspace, cx| {
                                                    workspace.cancel_agent_visibility(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "agent-visibility",
                                        0,
                                        button(
                                            "confirm-agent-visibility",
                                            crate::i18n::t("forms.make_visible"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = confirm_workspace.update(
                                                    cx,
                                                    |workspace, cx| {
                                                        workspace.confirm_agent_visibility(cx);
                                                    },
                                                );
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Confirmation before switching `execute_sql` writes to Auto. Cancel is
    /// the default choice so a held Enter never grants automatic writes.
    pub(crate) fn render_agent_writes_auto(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.agent_writes_auto_prompt {
            return None;
        }
        let t = popup_theme(cx);
        let cancel_workspace = cx.entity().downgrade();
        let confirm_workspace = cancel_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, crate::i18n::t("settings.tab.ai")))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text)
                                .child(crate::i18n::t("forms.allow_automatic_writes")),
                        )
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("forms.agents_will_be_able_to_change_data")),
                        )
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t(
                                    "forms.read_only_connections_still_refuse_writes_and",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "agent-writes-auto",
                                        1,
                                        button(
                                            "cancel-agent-writes-auto",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel_workspace.update(cx, |workspace, cx| {
                                                    workspace.cancel_agent_writes_auto(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "agent-writes-auto",
                                        0,
                                        button(
                                            "confirm-agent-writes-auto",
                                            crate::i18n::t("forms.allow_automatic_writes_2"),
                                            Tone::Danger,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = confirm_workspace.update(
                                                    cx,
                                                    |workspace, cx| {
                                                        workspace.confirm_agent_writes_auto(cx);
                                                    },
                                                );
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// One AI Features policy row: its label and a choice of its levels, in the
    /// titlebar popover and in Settings alike. `id` keeps the two surfaces'
    /// buttons apart; the debug selectors are the popover's.
    pub(crate) fn render_policy_row(
        &self,
        row: crate::agent::policy::PolicyRow,
        indented: bool,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = popup_theme(cx);
        let current = self.settings.agent_policy.get(row);
        let choices = row.choices();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(layout::SPACE_SM))
            .when(indented, |el| el.pl(px(layout::SPACE_MD)))
            .child(
                div()
                    .font_family(fonts(cx).chrome.clone())
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .text_color(if indented { t.text_muted } else { t.text })
                    .child(row.label()),
            )
            .child(
                ui::segmented(t).children(choices.iter().copied().map(|level| {
                    let selected = level == current;
                    let selector = format!("{id}-{}-{}", row.slug(), level.slug())
                        .replace("agent-policy-", "policy-");
                    div().debug_selector(move || selector.clone()).child(
                        ui::segmented_choice(
                            (id, row as usize * 3 + level as usize),
                            level.label(),
                            selected,
                            true,
                            t,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &gpui::ClickEvent, _, cx| {
                                workspace.set_agent_policy(row, level, cx);
                            },
                        )),
                    )
                })),
            )
    }

    /// The titlebar MCP popover: status, waiting calls with Review, per-tool
    /// and per-class policy rows, registration command, Activity log, AI
    /// settings and Disconnect agents.
    pub(crate) fn render_agent_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::agent::policy::PolicyRow;

        if !self.agent_popover_open {
            return None;
        }
        let mark = self.agent_mark_state()?;
        let t = popup_theme(cx);
        let mono = fonts(cx).editor.clone();
        let waiting = self.agent.calls.len();
        let status_label = match mark {
            ui::AgentMark::Listening => crate::i18n::t("forms.mcp_server_listening"),
            ui::AgentMark::Connected { .. } => crate::i18n::t("forms.mcp_server_connected"),
        };
        let reachable: Vec<String> = self
            .agent_reachable_profiles()
            .map(|profile| profile.name.clone())
            .collect();
        let reachable_text = if reachable.is_empty() {
            crate::i18n::t("forms.reachable_none").to_string()
        } else {
            crate::i18n::tf(
                "forms.reachable",
                &[("reachable_join", &(reachable.join(", ")))],
            )
        };
        let command = self.agent_registration_command().unwrap_or_else(|| {
            crate::i18n::t("settings_panel.claude_mcp_add_dbdelve_dbdelve_mcp").to_string()
        });

        let policy_row_el = |row: PolicyRow, indented: bool, cx: &mut Context<Self>| {
            self.render_policy_row(row, indented, "agent-policy", cx)
        };

        let schema_rows: Vec<_> = [PolicyRow::Schema]
            .into_iter()
            .map(|row| policy_row_el(row, false, cx))
            .collect();
        let sql_rows: Vec<_> = PolicyRow::SQL_CLASSES
            .into_iter()
            .map(|row| policy_row_el(row, true, cx))
            .collect();
        let workspace_rows: Vec<_> = [PolicyRow::ReadQueryTab, PolicyRow::OpenTabs]
            .into_iter()
            .map(|row| policy_row_el(row, false, cx))
            .collect();

        Some(
            div()
                .id("agent-popover-backdrop")
                .absolute()
                .top(px(layout::TITLEBAR_HEIGHT))
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|workspace, _, _, cx| {
                        workspace.close_agent_popover(cx);
                    }),
                )
                .child(
                    div()
                        .id("agent-popover")
                        .debug_selector(|| "agent-popover".into())
                        .absolute()
                        .top(px(layout::SPACE_XS))
                        .right(px(layout::SPACE_MD))
                        .w(px(380.))
                        .max_h(gpui::relative(0.92))
                        .overflow_hidden()
                        .border_1()
                        .border_color(t.border_strong)
                        .rounded(px(layout::RADIUS_CARD))
                        .map(|card| ui::raised_card(card, t))
                        .p(px(layout::SPACE_MD))
                        .flex()
                        .flex_col()
                        .gap(px(layout::SPACE_SM))
                        // Stop clicks inside the card from dismissing it via
                        // the backdrop handler.
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_SM))
                                        .child(
                                            icon(icon::AGENT_MARK)
                                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                                .text_color(t.accent),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(layout::chrome(layout::TEXT_MD)))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(t.text)
                                                .child(crate::i18n::t("settings.tab.ai")),
                                        ),
                                )
                                .child(
                                    div()
                                        .px(px(layout::SPACE_SM))
                                        .py(px(2.))
                                        .rounded_full()
                                        .bg(t.surface)
                                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                                        .text_color(t.accent)
                                        .child(format!("\u{2022} {status_label}")),
                                ),
                        )
                        .when(waiting > 0, |card| {
                            let label = if waiting == 1 {
                                crate::i18n::t("forms.claude_code_is_attached_1_call_waiting").to_string()
                            } else {
                                crate::i18n::tf("forms.claude_code_is_attached_calls_waiting_for", &[("waiting", &(waiting))])
                            };
                            card.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(layout::SPACE_SM))
                                    .px(px(layout::SPACE_SM))
                                    .py(px(layout::SPACE_SM))
                                    .rounded(px(layout::RADIUS_CONTROL))
                                    .bg(t.surface)
                                    .border_1()
                                    .border_color(t.accent)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                                            .text_color(t.text)
                                            .child(label),
                                    )
                                    .child(
                                        button(
                                            "agent-popover-review",
                                            crate::i18n::t("forms.review"),
                                            Tone::Primary,
                                            Control::Compact,
                                            t,
                                        )
                                        .debug_selector(|| "agent-popover-review".into())
                                        .on_click(
                                            cx.listener(|workspace, _, window, cx| {
                                                // Review can reveal a waiting call, but an
                                                // expired call must not dismiss Settings.
                                                if workspace.dialog_in_front.get() == Some("settings")
                                                    && workspace.front_approval_id().is_some()
                                                {
                                                    workspace.close_settings(window, cx);
                                                }
                                                workspace.close_agent_popover(cx);
                                            }),
                                        ),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                                        .text_color(t.text_muted)
                                        .child(reachable_text),
                                )
                                .child(
                                    button(
                                        "agent-popover-manage",
                                        crate::i18n::t("forms.manage_in_settings"),
                                        Tone::Quiet,
                                        Control::Compact,
                                        t,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, window, cx| {
                                            workspace.open_ai_settings(window, cx);
                                        },
                                    )),
                                ),
                        )
                        // Scrollable middle: keeps header and footer (including
                        // the Disconnect agents kill switch) pinned and clickable
                        // regardless of how many tool policy rows are shown.
                        .child(
                            div()
                                .id("agent-popover-body")
                                .flex_1()
                                .min_h(px(0.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(layout::SPACE_MD))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(layout::SPACE_XS))
                                        .pt(px(layout::SPACE_XS))
                                        .border_t_1()
                                        .border_color(t.border)
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .child(section_label(t, crate::i18n::t("forms.tools")))
                                                .child(
                                                    div()
                                                        .text_size(px(layout::chrome(
                                                            layout::TEXT_XS,
                                                        )))
                                                        .text_color(t.text_faint)
                                                        .child(crate::i18n::t("forms.deny_ask_first_auto")),
                                                ),
                                        )
                                        .children(schema_rows)
                                        .child(
                                            div()
                                                .pt(px(layout::SPACE_XS))
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(
                                                    div()
                                                        .font_family(mono.clone())
                                                        .text_size(px(layout::chrome(
                                                            layout::TEXT_XS,
                                                        )))
                                                        .text_color(t.text)
                                                        .child("execute_sql"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(layout::chrome(
                                                            layout::TEXT_XS,
                                                        )))
                                                        .text_color(t.text_faint)
                                                        .child(
                                                            crate::i18n::t("forms.sorted_by_what_each_statement_does_writes"),
                                                        ),
                                                ),
                                        )
                                        .children(sql_rows)
                                        .child(
                                            div()
                                                .pt(px(layout::SPACE_SM))
                                                .mt(px(layout::SPACE_XS))
                                                .border_t_1()
                                                .border_color(t.border)
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.))
                                                .child(section_label(t, crate::i18n::t("forms.workspace")))
                                                .child(
                                                    div()
                                                        .text_size(px(layout::chrome(
                                                            layout::TEXT_XS,
                                                        )))
                                                        .text_color(t.text_faint)
                                                        .child(
                                                            crate::i18n::t("forms.see_your_query_tabs_and_open_new"),
                                                        ),
                                                ),
                                        )
                                        .children(workspace_rows),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(layout::SPACE_XS))
                                        .pt(px(layout::SPACE_XS))
                                        .border_t_1()
                                        .border_color(t.border)
                                        .child(section_label(t, crate::i18n::t("settings_panel.connect_an_agent")))
                                        .child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(layout::SPACE_XS))
                                                .p(px(layout::SEGMENT_INSET))
                                                .rounded(px(
                                                    layout::RADIUS_CONTROL + layout::SEGMENT_INSET,
                                                ))
                                                .bg(t.element_hover)
                                                .children(crate::agent::shim::AgentClient::ALL.map(
                                                    |choice| {
                                                        let selector = format!(
                                                            "popover-connect-{}",
                                                            choice.slug()
                                                        );
                                                        div()
                                                            .debug_selector(move || {
                                                                selector.clone()
                                                            })
                                                            .child(
                                                                ui::segmented_icon_choice(
                                                                    (
                                                                        "popover-agent-client",
                                                                        choice as usize,
                                                                    ),
                                                                    choice.icon(),
                                                                    choice.label(),
                                                                    choice == self.agent_client,
                                                                    true,
                                                                    t,
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |workspace, _, _, cx| {
                                                                        workspace.set_agent_client(
                                                                            choice, cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_start()
                                                .gap(px(layout::SPACE_SM))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .px(px(layout::SPACE_SM))
                                                        .py(px(layout::SPACE_XS))
                                                        .rounded(px(layout::RADIUS_CONTROL))
                                                        .bg(t.surface)
                                                        .border_1()
                                                        .border_color(t.border)
                                                        .font_family(mono)
                                                        .text_size(px(layout::chrome(
                                                            layout::TEXT_XS,
                                                        )))
                                                        .text_color(t.text)
                                                        .child(command),
                                                )
                                                .child(
                                                    button(
                                                        "agent-popover-copy",
                                                        crate::i18n::t("result_grid.copy"),
                                                        Tone::Quiet,
                                                        Control::Compact,
                                                        t,
                                                    )
                                                    .on_click(cx.listener(
                                                        |workspace, _, _, cx| {
                                                            workspace.copy_agent_registration(cx);
                                                        },
                                                    )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                .text_color(t.text_faint)
                                                .child(self.agent_client.note()),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(layout::SPACE_SM))
                                .pt(px(layout::SPACE_XS))
                                .border_t_1()
                                .border_color(t.border)
                                .child(
                                    button(
                                        "agent-popover-activity",
                                        crate::i18n::t("forms.activity_log"),
                                        Tone::Quiet,
                                        Control::Compact,
                                        t,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, _, cx| {
                                            workspace.agent_popover_open = false;
                                            workspace.show_agent_activity(cx);
                                        },
                                    )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(layout::SPACE_SM))
                                        .child(
                                            button(
                                                "agent-popover-settings",
                                                crate::i18n::t("forms.ai_settings"),
                                                Tone::Quiet,
                                                Control::Compact,
                                                t,
                                            )
                                            .on_click(
                                                cx.listener(|workspace, _, window, cx| {
                                                    workspace.open_ai_settings(window, cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .debug_selector(|| {
                                                    "agent-popover-disconnect".into()
                                                })
                                                .child(
                                                    button(
                                                        "agent-popover-disconnect",
                                                        crate::i18n::t("forms.disconnect_agents"),
                                                        Tone::Danger,
                                                        Control::Compact,
                                                        t,
                                                    )
                                                    .on_click(cx.listener(|workspace, _, _, cx| {
                                                        workspace.agent_popover_open = false;
                                                        workspace.disconnect_agents(cx);
                                                    })),
                                                ),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What agents did this session, newest first: one block per call with its
    /// tool, connection, verdict, row counts, time and statement, and the full
    /// error of a call that failed. Never a row. Drawn below the titlebar, as
    /// an approval is, so the mark stays reachable.
    ///
    /// ponytail: every entry is laid out while the dialog is open. The upgrade
    /// is a virtual list, if five hundred entries ever prove slow.
    pub(crate) fn render_agent_audit(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.agent_audit_open {
            return None;
        }
        let t = popup_theme(cx);
        let code = fonts(cx).editor.clone();
        let now = agent::unix_millis();
        let text_size = px(layout::chrome(layout::TEXT_SM));
        let close_workspace = cx.entity().downgrade();
        let entries: Vec<Div> = self
            .agent
            .log
            .iter()
            .map(|entry| {
                let mut lines = vec![
                    div()
                        .text_color(t.text)
                        .child(super::agent_log_label(entry, now)),
                ];
                if let Some(verdict) = &entry.verdict {
                    lines.push(div().text_color(t.text_muted).child(verdict.line()));
                }
                if let (Some(shown), Some(total)) = (entry.shown, entry.total) {
                    let of = match total {
                        Total::Exact(total) => total.to_string(),
                        Total::AtLeast(total) => {
                            crate::i18n::tf("forms.at_least", &[("total", &total)])
                        }
                    };
                    let capped = if entry.capped() {
                        crate::i18n::t("forms.capped")
                    } else {
                        ""
                    };
                    lines.push(div().text_color(t.text_muted).child(crate::i18n::tf(
                        "forms.rows_shown_of_ms",
                        &[
                            ("shown", &shown),
                            ("of", &of),
                            ("capped", &capped),
                            ("entry_elapsed_ms", &entry.elapsed_ms),
                        ],
                    )));
                } else {
                    lines.push(
                        div()
                            .text_color(t.text_muted)
                            .child(format!("{} ms", entry.elapsed_ms)),
                    );
                }
                if let Some(sql) = &entry.sql {
                    lines.push(
                        div()
                            .debug_selector(|| "agent-audit-sql".into())
                            .font_family(code.clone())
                            .text_color(t.text_muted)
                            .child(sql.clone()),
                    );
                }
                if let Some(error) = &entry.error {
                    lines.push(div().text_color(t.text_muted).child(error.clone()));
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_XS))
                    .children(lines)
            })
            .collect();

        Some(
            div()
                .absolute()
                .top(px(layout::TITLEBAR_HEIGHT))
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, crate::i18n::t("forms.agent_activity")))
                        .child(
                            div()
                                .id("agent-audit-list")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(layout::SPACE_MD))
                                .text_size(text_size)
                                .when(entries.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .debug_selector(|| "agent-audit-empty".into())
                                            .text_color(t.text_muted)
                                            .child(crate::i18n::t(
                                                "forms.no_agent_calls_in_this_session",
                                            )),
                                    )
                                })
                                .children(entries),
                        )
                        .child(
                            div().flex().justify_end().child(
                                self.choice(
                                    "agent-audit",
                                    0,
                                    button(
                                        "close-agent-audit",
                                        crate::i18n::t("palette.close"),
                                        Tone::Quiet,
                                        Control::Standard,
                                        t,
                                    )
                                    .on_click(
                                        move |_, _, cx| {
                                            _ = close_workspace.update(cx, |workspace, cx| {
                                                workspace.close_agent_audit(cx);
                                            });
                                        },
                                    ),
                                    t,
                                ),
                            ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What an agent asks to run: the connection by the profile's own name, the
    /// facts the gate and the profile give, and the statement exactly as the
    /// agent sent it, in a block that scrolls. Deny is the ring's only stop;
    /// Approve is a click, off until [`agent::ARM_DELAY`] has passed since this
    /// was drawn, and never a stop for a key. The profile is read by id, never
    /// by anything the agent sent. Nothing is drawn unless the oldest waiting
    /// call still has its profile.
    pub(crate) fn render_agent_approval(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let call = self.front_approval()?;
        let id = call.id;
        let tool = call.tool;
        let profile = call.profile_id.as_deref().and_then(|profile_id| {
            self.profiles
                .iter()
                .find(|profile| profile.id == profile_id)
        });
        if call.profile_id.is_some() && profile.is_none() {
            return None;
        }
        let luau = matches!(&call.approval, agent::Approval::Tool(approval)
            if tool == crate::agent::tools::Tool::RenderDashboard
                && approval.args.layout.as_deref().is_some_and(|s| !s.trim_start().starts_with('{')));
        let source_key = match &call.approval {
            agent::Approval::Sql(approval) => approval.sql.clone(),
            agent::Approval::Tool(approval) => agent::tool_approval_source(tool, &approval.args),
        };
        // What Approve will compare the pending call with: the source string,
        // never the marked text drawn from it. Written only on a change, so a
        // frame costs one comparison.
        {
            let mut shown = self.approval_shown.borrow_mut();
            if shown
                .as_ref()
                .is_none_or(|(shown_id, src)| *shown_id != id || *src != source_key)
            {
                *shown = Some((id, source_key));
            }
        }
        // The block's scroll offset, fresh for each call.
        let scroll = {
            let mut kept = self.approval_scroll.borrow_mut();
            match kept.as_ref() {
                Some((kept_id, handle)) if *kept_id == id => handle.clone(),
                _ => {
                    let handle = gpui::ScrollHandle::new();
                    *kept = Some((id, handle.clone()));
                    handle
                }
            }
        };
        let code = fonts(cx).editor.clone();
        let marker = approval_marker(t);
        let fixed = || div().flex_shrink_0();
        let waiting = self.agent.calls.len().saturating_sub(1);
        let deny_workspace = cx.entity().downgrade();
        let approve_workspace = deny_workspace.clone();
        let larger_preview = match &call.approval {
            agent::Approval::Sql(sql) => sql.larger_preview,
            _ => None,
        };
        let armed = self.agent.armed == Some(id);

        let (header_row, facts_el, body_label, body_block, footer_size): (
            gpui::Div,
            gpui::Div,
            &'static str,
            AnyElement,
            Option<String>,
        ) = match &call.approval {
            agent::Approval::Sql(approval) => {
                let profile = profile?;
                let engine = profile.config.engine();
                let lines = code_lines_visible(
                    &approval.sql,
                    engine.syntax(),
                    &cx.theme().highlight_theme,
                    marker,
                );
                let size = size_fact(&approval.sql);
                let facts = approval_facts(
                    engine,
                    &approval.verdict,
                    &approval.sql,
                    approval.locks_the_file,
                    approval.config.agent_reads_are_held(),
                )
                .into_iter()
                .filter(|fact| *fact != size)
                .map(|fact| div().child(fact));
                // A count of none usually means a WHERE that misses, so it is
                // drawn as a warning rather than one more fact.
                let matched = approval.matched.map(|matched| {
                    let line = div().child(matched.fact());
                    if matched == agent::Matched::Rows(0) {
                        line.text_color(t.danger)
                    } else {
                        line
                    }
                });
                let reason = approval.reason.clone().map(|reason| {
                    div()
                        .debug_selector(|| "agent-approval-reason".into())
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("forms.the_agent_s_note_not_checked")),
                        )
                        .child(
                            div()
                                .id(("approval-note", id.0))
                                .max_h(px(layout::chrome(layout::TEXT_SM) * 3.5))
                                .overflow_y_scroll()
                                .text_color(t.text)
                                .child(reason),
                        )
                });
                let database = approval.config.database_name();
                let header = fixed()
                    .flex()
                    .gap(px(layout::SPACE_SM))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .child(div().text_color(t.text).child(profile.name.clone()))
                    .child(div().text_color(t.text_muted).child(engine.label()))
                    .children(
                        database.map(|database| div().text_color(t.text_muted).child(database)),
                    )
                    .children(approval.client.clone().map(|client| {
                        div()
                            .debug_selector(|| "agent-approval-client".into())
                            .text_color(t.text_muted)
                            .child(crate::i18n::tf("forms.from", &[("client", &client)]))
                    }));
                let facts_div = fixed()
                    .debug_selector(|| "agent-approval-facts".into())
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_XS))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .when_some(larger_preview, |facts, rows| {
                        let guidance = if rows > 10_000 {
                            crate::i18n::t("forms.large_plots_can_slow_the_app_prefer")
                        } else {
                            crate::i18n::t("forms.aggregating_in_sql_uses_less_memory")
                        };
                        facts.child(
                            div()
                                .debug_selector(|| "preview-cost".into())
                                .text_color(t.text)
                                .whitespace_normal()
                                .child(crate::i18n::tf(
                                    "forms.load_up_to_rows_locally_this_once",
                                    &[
                                        ("value1", &(group_thousands(rows as u64))),
                                        (
                                            "preview_estimate_mib_rows",
                                            &(preview::estimate_mib(rows)),
                                        ),
                                        ("guidance", &guidance),
                                    ],
                                )),
                        )
                    })
                    .children(reason)
                    .children(facts)
                    .children(matched);
                let block = div()
                    .id("agent-approval-sql")
                    .debug_selector(|| "agent-approval-sql".into())
                    .track_scroll(&scroll)
                    .overflow_y_scroll()
                    .min_h(px(0.))
                    .p(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .bg(t.surface)
                    .font_family(code)
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text)
                    .children(lines.into_iter().enumerate().map(|(index, line)| {
                        div()
                            .debug_selector(move || format!("agent-approval-line-{index}"))
                            .child(line)
                    }));
                (
                    header,
                    facts_div,
                    crate::i18n::t("forms.statement_from_the_agent_exactly_as_sent"),
                    block.into_any_element(),
                    Some(size),
                )
            }
            agent::Approval::Tool(approval) => {
                let header = match profile {
                    Some(profile) => fixed()
                        .flex()
                        .gap(px(layout::SPACE_SM))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(div().text_color(t.text).child(profile.name.clone()))
                        .child(
                            div()
                                .text_color(t.text_muted)
                                .child(profile.config.engine().label()),
                        ),
                    None => fixed()
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(t.text)
                        .child(if tool == crate::agent::tools::Tool::OpenFiles {
                            crate::i18n::t("forms.share_data_files_with_agents")
                        } else {
                            crate::i18n::t("forms.visible_connections")
                        }),
                };
                let opens_files = tool == crate::agent::tools::Tool::OpenFiles;
                let extra_fact = match tool {
                    crate::agent::tools::Tool::OpenFiles => Some(crate::i18n::t(
                        "forms.all_connected_agents_can_then_read_them",
                    )),
                    crate::agent::tools::Tool::OpenQueryTab => Some(crate::i18n::t(
                        "forms.opens_a_new_untitled_query_tab_without",
                    )),
                    crate::agent::tools::Tool::ReadQueryTab => {
                        Some(crate::i18n::t("forms.reads_the_sql_text_of_the_named"))
                    }
                    crate::agent::tools::Tool::RenderDashboard if luau => Some(crate::i18n::t(
                        "forms.open_dashboard_runs_this_luau_script_locally",
                    )),
                    crate::agent::tools::Tool::RenderDashboard => Some(crate::i18n::t(
                        "forms.opens_a_dashboard_tab_using_this_agent",
                    )),
                    crate::agent::tools::Tool::GetTheme => Some(crate::i18n::t(
                        "forms.shares_the_active_theme_and_light_and",
                    )),
                    crate::agent::tools::Tool::OpenTable => {
                        Some(crate::i18n::t("forms.opens_a_new_tab_and_brings_it"))
                    }
                    _ => None,
                };
                let facts_div = fixed()
                    .debug_selector(|| "agent-approval-facts".into())
                    .flex()
                    .flex_col()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(crate::i18n::tf(
                        "forms.tool",
                        &[("tool_name", &(tool.name()))],
                    ))
                    .child(if luau {
                        crate::i18n::t("forms.review_the_luau_source_opening_runs_it")
                    } else if opens_files {
                        crate::i18n::t("forms.an_agent_asks_to_open_the_files")
                    } else {
                        crate::i18n::t("forms.held_because_this_tool_s_ai_features")
                    })
                    // The list scrolls, so what is out of view is counted.
                    .when(opens_files, |col| {
                        let files = approval.args.paths.as_ref().map_or(0, Vec::len);
                        col.child(crate::i18n::tf("forms.files", &[("files", &files)]))
                    })
                    .when(
                        opens_files
                            && self
                                .settings
                                .agent_policy
                                .get(crate::agent::policy::PolicyRow::OpenTabs)
                                == crate::agent::policy::PolicyLevel::Ask,
                        |col| {
                            col.child(crate::i18n::t(
                                "forms.this_agent_can_then_open_dashboards_from",
                            ))
                        },
                    )
                    .when_some(extra_fact, |col, fact| col.child(fact));
                let arg_rows = agent::tool_approval_args(tool, &approval.args);
                let block = div()
                    .id("agent-approval-sql")
                    .debug_selector(|| "agent-approval-tool-args".into())
                    .track_scroll(&scroll)
                    .overflow_y_scroll()
                    .min_h(px(0.))
                    .p(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .bg(t.surface)
                    .font_family(code)
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text)
                    .flex()
                    .flex_col()
                    .gap(px(layout::SPACE_XS))
                    .when(arg_rows.is_empty(), |box_el| {
                        box_el.child(
                            div()
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("forms.no_arguments")),
                        )
                    })
                    .when_some(self.agent.sample_reports.get(&id.0), |body, report| {
                        body.child(
                            div()
                                .debug_selector(|| "dashboard-sample-report".into())
                                .flex_shrink_0()
                                .child(ui::visible(report).display),
                        )
                    })
                    .children(arg_rows.into_iter().map(|(label, value)| {
                        div()
                            .flex()
                            .gap(px(layout::SPACE_SM))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(t.text_muted)
                                    .child(format!("{label}:")),
                            )
                            .child(
                                if label == "layout"
                                    && tool == crate::agent::tools::Tool::RenderDashboard
                                {
                                    agent_code(&value, ui::dashboard_grammar(value.chars()), cx)
                                        .whitespace_normal()
                                } else {
                                    div().min_w_0().child(ui::visible(&value).display)
                                },
                            )
                    }));
                (
                    header,
                    facts_div,
                    if opens_files {
                        crate::i18n::t("forms.files_to_share")
                    } else {
                        crate::i18n::t("forms.tool_arguments_from_the_agent")
                    },
                    block.into_any_element(),
                    None,
                )
            }
        };

        Some(
            div()
                // Below the titlebar rather than over it: the agent mark's
                // waiting count and its turn-off item must stay clickable
                // while an approval waits, and the window controls live in
                // that strip too.
                .absolute()
                .top(px(layout::TITLEBAR_HEIGHT))
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .py(px(layout::SPACE_LG))
                .child(
                    dialog(t)
                        .w(px(layout::APPROVAL_DIALOG_WIDTH))
                        .max_w(gpui::relative(0.9))
                        .max_h_full()
                        .child(fixed().child(section_label(t, crate::i18n::t("forms.agent"))))
                        .child(header_row)
                        .child(facts_el)
                        .child(
                            fixed()
                                .debug_selector(|| "agent-approval-label".into())
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(body_label),
                        )
                        // Nothing on this surface moves on its own, so the block
                        // has no smooth-scroll modifier and its scrollbar is
                        // always drawn rather than faded in: a statement that
                        // goes on below the fold shows that it does. One
                        // element per line, so none is left out of a long
                        // statement.
                        .child(
                            div()
                                .relative()
                                .flex()
                                .flex_col()
                                .min_h(px(0.))
                                .max_h(px(layout::APPROVAL_TEXT_MAX_HEIGHT))
                                .child(body_block)
                                .child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .debug_selector(|| "agent-approval-scrollbar".into())
                                        .child(
                                            Scrollbar::vertical(&scroll)
                                                .id(("agent-approval-scrollbar", id.0))
                                                .mode(ScrollbarMode::Always),
                                        ),
                                ),
                        )
                        .when_some(footer_size, |card, size| {
                            card.child(
                                fixed()
                                    .debug_selector(|| "agent-approval-size".into())
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(t.text_muted)
                                    .child(size),
                            )
                        })
                        .when(waiting > 0, |card| {
                            card.child(
                                fixed()
                                    .debug_selector(|| "agent-approval-waiting".into())
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(t.text_muted)
                                    .child(crate::i18n::tf(
                                        "forms.more_waiting",
                                        &[("waiting", &waiting)],
                                    )),
                            )
                        })
                        .child(
                            fixed()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "agent-approval",
                                        0,
                                        button(
                                            "deny-agent-approval",
                                            crate::i18n::t("agent.policy.deny"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = deny_workspace.update(cx, |workspace, cx| {
                                                    workspace.deny_call(id, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .when(larger_preview.is_some(), |mut row| {
                                    for (selector, label, aggregate) in [
                                        (
                                            "preview-aggregate",
                                            crate::i18n::t("forms.use_aggregation"),
                                            true,
                                        ),
                                        (
                                            "preview-default",
                                            crate::i18n::t("forms.keep_2_000"),
                                            false,
                                        ),
                                    ] {
                                        let owner = cx.entity().downgrade();
                                        row = row.child(
                                            button(
                                                format!("{selector}-{}", id.0),
                                                label,
                                                Tone::Quiet,
                                                Control::Standard,
                                                t,
                                            )
                                            .debug_selector(move || selector.into())
                                            .tab_stop(false)
                                            .disabled(!armed)
                                            .tooltip(if aggregate {
                                                crate::i18n::t(
                                                    "forms.run_nothing_ask_the_agent_to_summarize",
                                                )
                                            } else {
                                                crate::i18n::t(
                                                    "forms.run_this_query_once_with_the_standard",
                                                )
                                            })
                                            .on_click(
                                                move |event, _, cx| {
                                                    if approves(event) {
                                                        _ = owner.update(cx, |w, cx| {
                                                            if aggregate {
                                                                w.ask_for_aggregation(id, cx);
                                                            } else {
                                                                w.approve_with_preview(
                                                                    id, false, cx,
                                                                );
                                                            }
                                                        });
                                                    }
                                                },
                                            ),
                                        );
                                    }
                                    row
                                })
                                // Outside the ring, and with an id of this call
                                // alone: a press that began on one call's button
                                // cannot finish on the next call's.
                                .child(
                                    div()
                                        .debug_selector(|| "agent-approval-approve".into())
                                        .child(
                                            button_inked(
                                                format!("approve-write-{}", id.0),
                                                if larger_preview.is_some() {
                                                    crate::i18n::t("forms.allow_once")
                                                } else if luau {
                                                    crate::i18n::t("chat.open_dashboard")
                                                } else if tool
                                                    == crate::agent::tools::Tool::OpenFiles
                                                {
                                                    crate::i18n::t("forms.share_files")
                                                } else {
                                                    crate::i18n::t("forms.approve")
                                                },
                                                Tone::Quiet,
                                                Control::Standard,
                                                approve_ink(t, armed),
                                            )
                                            // A key cannot move onto it, so a key
                                            // cannot press it.
                                            .tab_stop(false)
                                            .disabled(!armed)
                                            .on_click(
                                                move |event, _, cx| {
                                                    if !approves(event) {
                                                        return;
                                                    }
                                                    _ = approve_workspace.update(
                                                        cx,
                                                        |workspace, cx| {
                                                            workspace.approve_call(id, cx);
                                                        },
                                                    );
                                                },
                                            ),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// What Delete asks before a saved query's file goes, since nothing
    /// brings it back, or before a folder holding anything goes.
    pub(crate) fn render_delete_confirmation(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let session = &self.profile()?.session;
        let deleting = session.pending_delete.clone()?;
        let (heading, question) = match &deleting {
            PendingDelete::Query(query)
                if session
                    .deleted_with(query)
                    .is_some_and(|path| self.tab_on_file(&path).is_some()) =>
            {
                let name = crate::explorer::query_file_name(query);
                (
                    crate::i18n::t("palette.delete_query"),
                    crate::i18n::tf(
                        "forms.delete_its_tab_is_closed_too_this",
                        &[("name", &name)],
                    ),
                )
            }
            PendingDelete::Query(query) => (
                crate::i18n::t("palette.delete_query"),
                crate::i18n::tf(
                    "forms.delete_this_cannot_be_undone",
                    &[("value1", &(crate::explorer::query_file_name(query)))],
                ),
            ),
            PendingDelete::Folder(name, held) => (
                crate::i18n::t("forms.delete_folder"),
                crate::i18n::tf(
                    "forms.delete_only_the_folder_goes_the_in",
                    &[
                        ("name", &name),
                        ("held", &held),
                        (
                            "if_held_1_item_else_items",
                            &(if *held == 1 {
                                crate::i18n::t("forms.item")
                            } else {
                                crate::i18n::t("forms.items")
                            }),
                        ),
                        (
                            "if_held_1_stays_else_stay",
                            &(if *held == 1 {
                                crate::i18n::t("forms.stays")
                            } else {
                                crate::i18n::t("forms.stay")
                            }),
                        ),
                    ],
                ),
            ),
        };
        let cancel_workspace = cx.entity().downgrade();
        let delete_workspace = cancel_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, heading))
                        .child(
                            div()
                                .debug_selector({
                                    let question = question.clone();
                                    move || format!("delete-question: {question}")
                                })
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(question),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "delete",
                                        1,
                                        button(
                                            "cancel-delete-query",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel_workspace.update(cx, |workspace, cx| {
                                                    workspace.cancel_delete_query(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "delete",
                                        0,
                                        button(
                                            "confirm-delete-query",
                                            crate::i18n::t("palette.verb.delete"),
                                            Tone::Danger,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = delete_workspace.update(cx, |workspace, cx| {
                                                    match deleting.clone() {
                                                        PendingDelete::Query(name) => workspace
                                                            .delete_saved_query(name, window, cx),
                                                        PendingDelete::Folder(name, _) => {
                                                            workspace.delete_folder(name, cx)
                                                        }
                                                    }
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The statement `execute_and_then` stopped, in one of three shapes
    /// derived from `sql::gate` -- never stored, so the shape shown and the
    /// verdict behind it cannot disagree about what they are asking (spec
    /// §5).
    pub(crate) fn render_pending_run(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let pending = profile.session.pending_run.as_ref()?;
        // Re-derived rather than trusted from when the prompt was raised: the
        // mode or the silenced list may have changed underneath it (the
        // upgrade arm changes the mode itself, mid-prompt). With the plain
        // gate, not `gate_run`: the opt-in decides whether a prompt goes up,
        // and one already up that it later waved through would vanish with
        // its statement neither run nor cancelled.
        let stop = sql::gate(&pending.verdict, profile.mode, &profile.confirmed)?;
        let name = profile.name.clone();
        let current_mode = profile.mode.label();
        let syntax = profile.config.engine().syntax();
        let sql = pending
            .resume
            .as_ref()
            .map(|resume| code_lines(&resume.sql, syntax, &cx.theme().highlight_theme));
        let code = fonts(cx).editor.clone();
        let dont_ask = pending.dont_ask;
        let own_run = pending.own_run;

        let (title, message, confirm, tone) = match stop {
            Stop::Upgrade(needed) => (
                crate::i18n::t("forms.mode"),
                // `Destructive::Unreadable` only reaches `Upgrade` where the
                // server's read-only setting cannot be relied on to stop a
                // write dbdelve cannot parse (`Engine::unreadable_reason`), so
                // the reason is worth spelling out rather than reading like an
                // ordinary mode shortfall.
                if pending
                    .verdict
                    .destructive
                    .contains(&Destructive::Unreadable)
                {
                    crate::i18n::tf(
                        "forms.is_in_mode_dbdelve_can_t_parse",
                        &[
                            ("name", &name),
                            ("current_mode", &current_mode),
                            ("value1", &(profile.config.engine().unreadable_reason())),
                            ("needed_label", &(needed.label())),
                        ],
                    )
                } else {
                    crate::i18n::tf(
                        "forms.is_in_mode_this_needs",
                        &[
                            ("name", &name),
                            ("current_mode", &current_mode),
                            ("needed_label", &(needed.label())),
                        ],
                    )
                },
                if sql.is_some() {
                    crate::i18n::tf(
                        "forms.switch_to_and_run",
                        &[("needed_label", &(needed.label()))],
                    )
                } else {
                    crate::i18n::tf("forms.switch_to", &[("needed_label", &(needed.label()))])
                },
                Tone::Primary,
            ),
            Stop::Confirm(kind) => (
                crate::i18n::t("forms.confirm"),
                crate::i18n::tf(
                    "forms.this_is_a_it_cannot_be_undone",
                    &[("kind_label", &(kind.label()))],
                ),
                crate::i18n::t("toolbar.run").to_string(),
                Tone::Danger,
            ),
            Stop::RunOnce => (
                crate::i18n::t("forms.unreadable_statement"),
                crate::i18n::t("forms.dbdelve_can_t_parse_this_so_it").to_string(),
                crate::i18n::t("boards.refresh.run_once").to_string(),
                Tone::Danger,
            ),
        };

        let cancel = cx.entity().downgrade();
        let approve = cancel.clone();
        let tick = cancel.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, title))
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(message),
                        )
                        // The statement itself, because a dialog asking about
                        // SQL that does not show the SQL is asking the user to
                        // trust it rather than read it. Absent for the edit
                        // refusal (Task 6), which has no statement to show.
                        .children(sql.map(|sql| {
                            div()
                                .id("pending-run-sql")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .p(px(layout::SPACE_SM))
                                .rounded(px(layout::RADIUS_CONTROL))
                                .bg(t.surface)
                                .font_family(code)
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text)
                                .children(sql.into_iter().map(|line| div().child(line)))
                        }))
                        // An unreadable statement's box turns on the app-wide
                        // setting, never this connection's silenced list: it
                        // silences every future typo, not one kind, so it is a
                        // setting the panel shows and can take back.
                        .children(
                            match stop {
                                Stop::Confirm(kind) if kind.suppressible() => {
                                    Some(crate::i18n::tf(
                                        "forms.don_t_ask_again_for_on",
                                        &[("kind_label", &(kind.label())), ("name", &name)],
                                    ))
                                }
                                Stop::RunOnce if own_run => Some(
                                    crate::i18n::t(
                                        "forms.run_statements_dbdelve_can_t_parse_without",
                                    )
                                    .to_string(),
                                ),
                                _ => None,
                            }
                            .map(|label| {
                                self.choice(
                                    "pending-run",
                                    2,
                                    Checkbox::new("dont-ask-again")
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .font_weight(FontWeight::BOLD)
                                        .label(label)
                                        .checked(dont_ask)
                                        .on_click(move |_, _, cx| {
                                            _ = tick.update(cx, |workspace, cx| {
                                                workspace.toggle_dont_ask(cx);
                                            });
                                        }),
                                    t,
                                )
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "pending-run",
                                        1,
                                        button(
                                            "cancel-pending-run",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel.update(cx, |workspace, cx| {
                                                    workspace.cancel_pending_run(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "pending-run",
                                        0,
                                        button(
                                            "approve-pending-run",
                                            confirm,
                                            tone,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = approve.update(cx, |workspace, cx| {
                                                    workspace.approve_pending_run(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// A queue's statement failed with more of the queue left to run, so the
    /// rest waits here until the user says whether it still runs.
    pub(crate) fn render_queue_failure(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let Tab::Query(id) = profile.session.queue_failure? else {
            return None;
        };
        let queue = profile.session.query_tab(id)?.queue.as_ref()?;
        let failed = queue.done.last()?;
        let QueryState::Failed(error) = &failed.state else {
            return None;
        };
        // The buffer may have been typed in since the run started, so this
        // is the line the statement ran from, in the text it ran from.
        let line = queue.sql.get(..failed.start)?.matches('\n').count() + 1;
        let message = crate::i18n::tf(
            "forms.statement_of_the_selection_at_line_failed",
            &[
                ("queue_done_len", &(queue.done.len())),
                ("line", &line),
                ("value2", &(crate::session::query_label(&failed.sql))),
                ("error_message", &error.message),
                ("queue_remaining_len", &(queue.remaining.len())),
                (
                    "value5",
                    &(match queue.remaining.len() {
                        1 => crate::i18n::t("forms.statement_after_it_has"),
                        _ => crate::i18n::t("forms.statements_after_it_have"),
                    }),
                ),
            ],
        );

        let stop = cx.entity().downgrade();
        let carry_on = stop.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, crate::i18n::t("forms.run_stopped")))
                        .child(
                            div()
                                .id("queue-failure-message")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(message),
                        )
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::t("forms.stop_leaves_the_results_so_far_on")),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "queue-failure",
                                        1,
                                        button(
                                            "stop-queue",
                                            crate::i18n::t("forms.stop"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = stop.update(cx, |workspace, cx| {
                                                    workspace.stop_queue(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "queue-failure",
                                        0,
                                        button(
                                            "continue-queue",
                                            crate::i18n::t("forms.continue"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = carry_on.update(cx, |workspace, cx| {
                                                    workspace.continue_queue(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Asked before the first edit on rows restored from an earlier session,
    /// which may no longer be what the database holds.
    pub(crate) fn render_stale_edit(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let profile = self.profile()?;
        let stale = profile.session.stale_edit.as_ref()?;
        let dont_ask = stale.dont_ask;
        let editing = stale.resume.is_some();
        let age = profile
            .session
            .active_results()
            .and_then(|results| results.read(cx).delegate().captured())
            .map(|captured| relative_age(store::captured_at().saturating_sub(captured)))
            .unwrap_or_else(|| crate::i18n::t("ui.moments").into());
        // What Refresh sends, shown for the same reason the mode prompt shows
        // its statement. Only a buffer's: a relation's is dbdelve's own
        // preview of the table.
        let refresh_sql = profile
            .session
            .active_query_tab()
            .and_then(|tab| tab.snapshot_refresh(profile.config.engine(), cx))
            .map(|(_, sql)| sql)
            .map(|sql| {
                code_lines(
                    sql,
                    profile.config.engine().syntax(),
                    &cx.theme().highlight_theme,
                )
            });
        let code = fonts(cx).editor.clone();

        let cancel = cx.entity().downgrade();
        let refresh = cancel.clone();
        let approve = cancel.clone();
        let tick = cancel.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(
                            t,
                            match editing {
                                true => crate::i18n::t(
                                    "forms.edit_rows_restored_from_your_last_session",
                                ),
                                false => crate::i18n::t("forms.refresh_with_this_query"),
                            },
                        ))
                        // From the status bar's Refresh, the statement alone:
                        // it is what the question is about.
                        .children(editing.then(|| {
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .child(crate::i18n::tf(
                                    "forms.these_rows_were_fetched_ago_before_dbdelve",
                                    &[("age", &age)],
                                ))
                        }))
                        .children(refresh_sql.map(|sql| {
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(layout::SPACE_XS))
                                .children(editing.then(|| {
                                    div()
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .text_color(t.text_muted)
                                        .child(crate::i18n::t("forms.refresh_runs"))
                                }))
                                .child(
                                    div()
                                        .id("stale-edit-sql")
                                        .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                        .overflow_y_scroll()
                                        .p(px(layout::SPACE_SM))
                                        .rounded(px(layout::RADIUS_CONTROL))
                                        .bg(t.surface)
                                        .font_family(code)
                                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                                        .text_color(t.text)
                                        .children(sql.into_iter().map(|line| div().child(line))),
                                )
                        }))
                        .children(editing.then(|| {
                            self.choice(
                                "stale-edit",
                                3,
                                Checkbox::new("dont-ask-stale")
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .font_weight(FontWeight::BOLD)
                                    .label(crate::i18n::t(
                                        "forms.don_t_ask_again_for_this_connection",
                                    ))
                                    .checked(dont_ask)
                                    .on_click(move |_, _, cx| {
                                        _ = tick.update(cx, |workspace, cx| {
                                            workspace.toggle_stale_dont_ask(cx);
                                        });
                                    }),
                                t,
                            )
                        }))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "stale-edit",
                                        if editing { 2 } else { 1 },
                                        button(
                                            "cancel-stale-edit",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel.update(cx, |workspace, cx| {
                                                    workspace.cancel_stale_edit(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    self.choice(
                                        "stale-edit",
                                        usize::from(editing),
                                        button(
                                            "refresh-stale-edit",
                                            crate::i18n::t("sidebar.refresh"),
                                            match editing {
                                                true => Tone::Quiet,
                                                false => Tone::Primary,
                                            },
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = refresh.update(cx, |workspace, cx| {
                                                    workspace.refresh_stale(window, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .children(editing.then(|| {
                                    self.choice(
                                        "stale-edit",
                                        0,
                                        button(
                                            "approve-stale-edit",
                                            crate::i18n::t("forms.edit_anyway"),
                                            Tone::Primary,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, window, cx| {
                                                _ = approve.update(cx, |workspace, cx| {
                                                    workspace.edit_stale_anyway(window, cx);
                                                });
                                            },
                                        ),
                                        t,
                                    )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// A relation tab's generated batch, on screen before it runs.
    ///
    /// The statement is the point of the panel: a relation tab has no buffer, so
    /// this is where rule 1's "the statement that runs is the statement on
    /// screen" is satisfied, and Run is the ask.
    ///
    /// It stays up until the batch succeeds. On a target whose batch has no
    /// transaction `execute_sql` clears the grid as it starts and the pending
    /// edits go with it, so after a failure this is the only remaining copy of
    /// what was attempted; elsewhere the edits stay too, and the panel carries
    /// the server's message.
    pub(crate) fn render_apply_review(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let code = fonts(cx).editor.clone();
        let profile = self.profile()?;
        let review = profile.session.apply_review.as_ref()?;
        if !review.covers(profile.session.active) {
            return None;
        }
        let scope = review.tab.scroll_scope(&profile.id);
        // A send that keeps the draft says why it failed in the review itself
        // (`ApplyReview::error`); a target that clears the grid ends the tab in
        // `Failed`, and the batch is the only thing this tab can have run while
        // the panel is open, so that failure is this batch's.
        //
        // A grant review runs on sessions of its own and never through the
        // tab: what that tab's own statement came to is not its failure, nor
        // is its running the review's.
        let grants = review.grants.as_ref();
        let error = review
            .error
            .clone()
            .or_else(|| match profile.session.active_query() {
                Some(QueryState::Failed(error)) if grants.is_none() => Some(error.message.clone()),
                _ => None,
            });
        let running = match grants {
            Some(run) => run.running.is_some(),
            None => matches!(
                profile.session.active_query(),
                Some(QueryState::Running { .. })
            ),
        };
        let lines = code_lines(
            &review.sql,
            profile.config.engine().syntax(),
            &cx.theme().highlight_theme,
        );
        let cancel_workspace = cx.entity().downgrade();
        let run_workspace = cancel_workspace.clone();

        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    dialog(t)
                        .child(section_label(t, review.title))
                        .child(
                            div()
                                .id("apply-review-sql")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .smooth_scroll(&smooth_scoped("apply-review-sql", &scope, cx))
                                .font_family(code)
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .children(lines.into_iter().map(|line| div().child(line))),
                        )
                        .children((!review.notes.is_empty()).then(|| {
                            div()
                                .id("apply-review-notes")
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(layout::SPACE_SM))
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text_muted)
                                .children(review.notes.iter().map(|note| div().child(note.clone())))
                        }))
                        .children(error.map(|message| {
                            div()
                                .id("apply-review-error")
                                .debug_selector(|| "apply-review-error".into())
                                .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                .overflow_y_scroll()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.danger)
                                .child(message)
                        }))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    self.choice(
                                        "apply-review",
                                        1,
                                        button(
                                            "cancel-apply",
                                            crate::i18n::t("menu.cancel"),
                                            Tone::Quiet,
                                            Control::Standard,
                                            t,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = cancel_workspace.update(cx, |workspace, cx| {
                                                    workspace.close_apply_review(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                )
                                .child(
                                    // Quiet while it runs, because the library's
                                    // disabled fill is the only thing that
                                    // dims and our pinned label would stay
                                    // bright over it.
                                    self.choice(
                                        "apply-review",
                                        0,
                                        button(
                                            "run-apply",
                                            if running && grants.is_some() {
                                                crate::i18n::t("views.running")
                                            } else {
                                                crate::i18n::t("toolbar.run")
                                            },
                                            if running { Tone::Quiet } else { Tone::Primary },
                                            Control::Standard,
                                            t,
                                        )
                                        .disabled(running)
                                        .on_click(
                                            move |_, _, cx| {
                                                _ = run_workspace.update(cx, |workspace, cx| {
                                                    workspace.run_apply_review(cx);
                                                });
                                            },
                                        ),
                                        t,
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The one place that always names the connection, so it stays reachable
    /// even with the sidebar folded.
    pub(crate) fn render_connection_name(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = *theme(cx);
        let active_name = self
            .profile()
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| crate::i18n::t("welcome.recent_connections").into());
        let active_color = self.profile().and_then(|profile| profile.color);
        // The logo keeps its brand here, never the connection's colour: the
        // band or pill behind it is already wearing that colour, and the logo
        // would sink into it. So its lightness is tuned to whatever it sits on.
        let behind_logo = match active_color {
            Some(color) if self.settings.color_titlebar => color.band(t).flatten(t.surface),
            Some(color) => color.chip(t),
            None => t.surface,
        };
        let active_logo = match self.profile() {
            Some(profile) => {
                engine_logo(t, profile.config.target(), &[behind_logo]).into_any_element()
            }
            None => row_icon(t, icon::DATABASE).into_any_element(),
        };
        // A hidden connection is drawn exactly as it always was; only a visible
        // one gains the marker, beside the logo that leads its name.
        let active_logo = match self.profile() {
            Some(profile) if profile.agent_visible => div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .child(active_logo)
                .child(row_icon(t, icon::AGENT_VISIBLE))
                .into_any_element(),
            _ => active_logo,
        };
        let project_name = self.current_group().map(str::to_string);
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            // The titlebar's own gap, so this `/` spaces like the
            // breadcrumb's after it.
            .gap(px(layout::SPACE_SM))
            .when_some(project_name, |path, name| {
                path.child(
                    crumb(
                        "project-switcher",
                        t,
                        Some(row_icon(t, icon::PROJECT).into_any_element()),
                        name,
                        false,
                        true,
                        layout::SIDEBAR_DEFAULT_WIDTH / 2.,
                    )
                    .map(|button| Crumb::Project.picker(button, self, cx)),
                )
                .child(crumb_separator(t))
            })
            .child(
                crumb(
                    "profile-switcher",
                    t,
                    Some(active_logo),
                    active_name,
                    false,
                    false,
                    layout::SIDEBAR_DEFAULT_WIDTH,
                )
                // Without a coloured band to say which connection this is,
                // the name becomes a pill in its own hue.
                .when_some(
                    active_color.filter(|_| !self.settings.color_titlebar),
                    |pill, color| pill.bg(color.chip(t)),
                )
                .map(|button| Crumb::Connection.picker(button, self, cx)),
            )
            .into_any_element()
    }

    /// The database the connection is on and, where the engine has one, the
    /// active schema, each a step after the connection that opens its picker,
    /// and the way to read what they hold again.
    pub(crate) fn render_breadcrumb(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = *theme(cx);
        let Some(profile) = self.profile() else {
            return Vec::new();
        };
        let segment = |id: &'static str, label: String, placeholder: bool| {
            crumb(
                id,
                t,
                None,
                label,
                placeholder,
                false,
                layout::SIDEBAR_DEFAULT_WIDTH / 2.,
            )
        };
        let separator = || crumb_separator(t);
        let mut steps = Vec::new();
        if profile.config.target().switches_database() {
            let database = profile
                .active_database()
                .unwrap_or_else(|| crate::i18n::t("form.database").into());
            let button = if profile.config.is_temporary_catalog(&database) {
                let label = profile.config.target().label();
                let button = if profile.name == label {
                    // Keep the picker without repeating “DuckDB / DuckDB”.
                    icon_button(
                        "database-switcher",
                        icon::DATABASE,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(|| "database-switcher".into())
                } else {
                    segment("database-switcher", label, false)
                };
                button
                    .accessibility_label(crate::i18n::t(
                        "forms.duckdb_temporary_database_switch_database",
                    ))
                    .tooltip(crate::i18n::t(
                        "forms.temporary_duckdb_database_tables_disappear_when_you",
                    ))
            } else {
                segment("database-switcher", database, false)
            };
            steps.push(separator());
            steps.push(Crumb::Database.picker(button, self, cx).into_any_element());
        }
        if profile.config.target().picks_schema() {
            let schema = profile.active_schema();
            steps.push(separator());
            steps.push(
                segment(
                    "schema-switcher",
                    schema
                        .unwrap_or(crate::i18n::t("diagram_view.schema"))
                        .to_string(),
                    schema.is_none(),
                )
                .map(|button| Crumb::Schema.picker(button, self, cx))
                .into_any_element(),
            );
        }
        steps.push(self.render_refresh_schema(profile, t).into_any_element());
        steps
    }

    /// Rename and delete, revealed by hovering a row grouped as
    /// `project-row-{index}`, and held in view while the keyboard is on one
    /// of them or the delete is armed.
    pub(super) fn project_actions(
        &self,
        index: usize,
        name: &str,
        window: &Window,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let workspace = cx.entity().downgrade();
        let rename_workspace = workspace.clone();
        let nest_workspace = workspace.clone();
        let rename_name = name.to_string();
        let nest_name = format!("{name}/");
        let delete_name = name.to_string();
        let pending = self.pending_project_deletion.as_deref() == Some(name);
        let held = self.welcome_project_focus(index, cx);
        let focused = held.contains_focused(window, cx);
        div()
            .track_focus(&held)
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .when(!pending && !focused, |actions| {
                actions
                    .opacity(0.)
                    .group_hover(format!("project-row-{index}"), |style| style.opacity(1.))
            })
            .child(
                icon_button(
                    ("nest-project", index),
                    icon::ADD_TO_PROJECT,
                    Tone::Quiet,
                    Control::Inline,
                    t,
                )
                .tooltip(crate::i18n::t("forms.new_project_in_this_one"))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    _ = nest_workspace.update(cx, |workspace, cx| {
                        workspace.start_naming_project(None, nest_name.clone(), window, cx);
                    });
                }),
            )
            .child(
                icon_button(
                    ("rename-project", index),
                    icon::RENAME,
                    Tone::Quiet,
                    Control::Inline,
                    t,
                )
                .tooltip(crate::i18n::t("palette.rename_project"))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    _ = rename_workspace.update(cx, |workspace, cx| {
                        let name = rename_name.clone();
                        workspace.start_naming_project(Some(name.clone()), name, window, cx);
                    });
                }),
            )
            .child(
                icon_button(
                    ("delete-project", index),
                    icon::DELETE,
                    if pending { Tone::Danger } else { Tone::Quiet },
                    Control::Inline,
                    t,
                )
                .when(pending, |armed| {
                    armed.w_auto().px(px(layout::SPACE_XS)).child(button_label(
                        crate::i18n::t("forms.delete"),
                        Tone::Danger,
                        Control::Inline,
                        t,
                    ))
                })
                .tooltip(crate::i18n::t(
                    "forms.delete_project_its_connections_are_kept",
                ))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    _ = workspace.update(cx, |workspace, cx| {
                        workspace.delete_project(&delete_name, cx);
                    });
                }),
            )
    }

    /// Dispatches what the shortcut does, so the two cannot come apart.
    fn render_refresh_schema(&self, profile: &Profile, t: Theme) -> Button {
        if profile.refreshing_schema() {
            return ui::control("refresh-schema", Tone::Quiet, Control::Compact)
                .w(px(Control::Compact.height()))
                .p_0()
                .loading(true)
                .child(
                    Spinner::new()
                        .with_size(px(layout::chrome(layout::ICON_SIZE)))
                        .color(Tone::Quiet.ink(t).into()),
                );
        }
        let hint = ui::chord_hint("refresh_connection", &self.settings.custom_keybindings);
        let tooltip = match hint.is_empty() {
            true => crate::i18n::t("palette.refresh_schema").to_string(),
            false => crate::i18n::tf("forms.refresh_schema", &[("hint", &hint)]),
        };
        icon_button(
            "refresh-schema",
            icon::REFRESH,
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .tooltip(tooltip)
        .on_click(|_, window, cx| window.dispatch_action(Box::new(RefreshConnection), cx))
    }

    pub(crate) fn render_explorer(
        &self,
        profile: &Profile,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = *theme(cx);
        let workspace = cx.entity().downgrade();
        let leaves = profile.session.explorer_leaves.clone();
        let highlights = profile.session.explorer_highlights.clone();
        let shortcuts = profile.session.explorer_shortcuts.clone();
        let category_sizes = profile.session.explorer_category_sizes.clone();
        let menu_shortcuts = shortcuts.clone();
        let profile_id = profile.id.clone();
        let menu_leaves = leaves.clone();
        let menu_workspace = workspace.clone();
        let syntax = profile.config.engine().syntax();
        let active_schema = profile.active_schema().map(gpui::SharedString::from);
        let menu_profile = profile.id.clone();
        // The database the rows are drawn from, which the connections tree's
        // rows name as theirs, so an export the menu offers is refused once a
        // switch has moved the connection.
        let menu_database = profile.listed_database();
        let drop_line = self.explorer_drop.clone();
        let open_queries: HashSet<String> = profile
            .session
            .queries
            .iter()
            .filter_map(|tab| profile.session.saved_query_of(tab).map(str::to_string))
            .collect();
        let files = ListedFiles::of(profile);
        let menu_files = files.clone();
        let renaming = profile.session.query_rename.as_ref().map(|rename| {
            (
                rename.row.clone(),
                rename.input.clone(),
                rename.error.clone(),
            )
        });
        let shared_files = profile.agent_files().count() + profile.absent_files().count();
        let message = match &profile.catalog {
            CatalogState::Loading => Some((
                crate::i18n::t("palette.loading_database_objects").to_string(),
                t.text_muted,
            )),
            CatalogState::Failed(message) => Some((message.clone(), t.danger)),
            // Their tables are on the agents' own connection, so without this
            // a connection made to share files looks like it holds nothing.
            CatalogState::Loaded(catalog, _)
                if catalog.schemas.is_empty() && profile.chat_files && shared_files > 0 =>
            {
                Some((
                    crate::i18n::tf(
                        "forms.shared_with_agents_manage_in_ai_features",
                        &[
                            (
                                "value1",
                                &(if shared_files == 1 {
                                    crate::i18n::t("forms.1_file").to_owned()
                                } else {
                                    crate::i18n::tf(
                                        "forms.files_2",
                                        &[("shared_files", &(shared_files))],
                                    )
                                }),
                            ),
                            (
                                "value2",
                                &(if shared_files == 1 {
                                    crate::i18n::t("forms.it")
                                } else {
                                    crate::i18n::t("forms.them")
                                }),
                            ),
                        ],
                    ),
                    t.text_muted,
                ))
            }
            CatalogState::Loaded(catalog, _) if catalog.schemas.is_empty() => Some((
                crate::sidebar::empty_catalog_line(
                    profile.config.target().levels(),
                    catalog.left_out,
                ),
                t.text_muted,
            )),
            CatalogState::Loaded(..) => None,
        };
        let lists_schemas = matches!(
            &profile.catalog,
            CatalogState::Loaded(catalog, _) if !catalog.schemas.is_empty()
        );
        let show_sizes = self.settings.show_sizes;
        let tree = explorer_drawn(profile).then(|| {
            render_tree(
                &profile.session.explorer_tree,
                move |index, entry, selected, _, cx| {
                    let t = *theme(cx);
                    let id = entry.item().id.as_str();
                    let leaf = leaves.get(id).copied();
                    let shortcut = shortcuts.get(id);
                    let missing = matches!(shortcut, Some(Shortcut::Member { missing: true, .. }));
                    let hidden = matches!(shortcut, Some(Shortcut::Member { hidden: true, .. }));
                    let hidden_relation = shortcut
                        .and_then(Shortcut::hidden_relation)
                        .map(|(object, kind)| (object.clone(), kind));
                    let query = saved_query(id)
                        .or_else(|| shortcut.and_then(Shortcut::query))
                        .map(str::to_string);
                    let file = files.paths.get(id).cloned();
                    let file_missing = files.missing.contains(id);
                    let pinned_group = id == PINNED_GROUP;
                    let group = id == FILES_GROUP || pinned_group;
                    // A shortcut is listed away from its schema, which is
                    // then all that tells two of the same name apart.
                    let schema = match shortcut {
                        Some(Shortcut::Member {
                            member: Member::Object(object),
                            ..
                        }) => Some(object.schema.clone()),
                        _ => None,
                    };
                    let label = entry.item().label.clone();
                    let drag_label = label.clone();
                    let line = drop_line
                        .as_ref()
                        .filter(|(row, _)| row.as_str() == id && cx.has_active_drag())
                        .map(|(_, after)| *after);
                    let schema_row = is_schema_row(id);
                    let active = schema_row && active_schema.as_ref() == Some(&label);
                    let open = query
                        .as_ref()
                        .is_some_and(|name| open_queries.contains(name))
                        || files.open.contains(id);
                    let marker = match (active, open) {
                        (true, _) => Some((t.accent, crate::i18n::t("forms.current_schema"))),
                        (_, true) => Some((t.text_muted, crate::i18n::t("forms.open_in_a_tab"))),
                        _ => None,
                    };
                    let rename = renaming.as_ref().filter(|(row, ..)| row.as_str() == id);
                    let matched = highlights
                        .get(entry.item().id.as_str())
                        .map_or(&[][..], Vec::as_slice);
                    // A schema is a row like any other, set apart by its icon
                    // and a little weight; a category only labels the run of
                    // objects under it, in the voice of the Files group.
                    let (label, row) = match (leaf, entry.depth()) {
                        // Should be there and is not: greyed, and opens nothing,
                        // but for a file, which asks to leave the list.
                        _ if missing || file_missing => (
                            highlighted(label, matched, t),
                            ListItem::new(index).text_color(t.text_muted),
                        ),
                        (Some(_), _) => (
                            highlighted(label, matched, t),
                            ListItem::new(index).text_color(t.text),
                        ),
                        _ if query.is_some()
                            || file.is_some()
                            || hidden_relation.is_some()
                            || matches!(shortcut, Some(Shortcut::Folder(_))) =>
                        {
                            (
                                highlighted(label, matched, t),
                                ListItem::new(index).text_color(t.text),
                            )
                        }
                        (None, 0) if !group => (
                            highlighted(label, matched, t),
                            ListItem::new(index)
                                .text_color(t.text)
                                .font_weight(FontWeight::MEDIUM),
                        ),
                        (None, _) => (
                            StyledText::new(label.to_uppercase()),
                            ListItem::new(index)
                                .text_color(t.text_muted)
                                .font_weight(FontWeight::MEDIUM),
                        ),
                    };
                    // A folder shows which way it is facing; an object shows what
                    // kind of object it is. Both occupy the same slot, so the
                    // labels line up down the column either way.
                    let row_icon_path = match (leaf, shortcut) {
                        (Some(leaf), _) => object_icon(leaf.kind),
                        (
                            None,
                            Some(Shortcut::Member {
                                member: Member::Object(object),
                                ..
                            }),
                        ) => object_icon(object.kind),
                        _ if query.is_some() || file.is_some() || missing => {
                            saved_query_icon(syntax)
                        }
                        _ if entry.is_expanded() => icon::CHEVRON_DOWN,
                        _ => icon::CHEVRON_RIGHT,
                    };
                    let heading_icon = if id == FILES_GROUP {
                        Some(queries_group_icon(syntax))
                    } else if pinned_group {
                        Some(icon::PIN)
                    } else if schema_row {
                        Some(icon::SCHEMA)
                    } else if matches!(shortcut, Some(Shortcut::Folder(_))) {
                        Some(icon::FOLDER)
                    } else {
                        None
                    };
                    let row = row
                        .mx(px(layout::SPACE_XS))
                        .rounded(px(layout::RADIUS_CONTROL))
                        // `ListItem` sizes its text in `rems`, which tracks
                        // the library's 16 rather than dbdelve's body size.
                        .text_size(px(layout::chrome(layout::TEXT_MD)))
                        .pl(px(
                            layout::SPACE_SM + entry.depth() as f32 * layout::SPACE_MD
                        ))
                        .child(
                            div()
                                .relative()
                                .flex()
                                .items_center()
                                .gap(px(layout::SPACE_SM))
                                .min_w_0()
                                .flex_1()
                                .children(super::sidebar::tree_marker(
                                    t,
                                    selected,
                                    entry.depth(),
                                    layout::SPACE_MD,
                                ))
                                .child(match missing || file_missing {
                                    true => {
                                        row_icon_tinted(t, row_icon_path, None).into_any_element()
                                    }
                                    false => row_icon(t, row_icon_path).into_any_element(),
                                })
                                .when_some(heading_icon, |row, path| row.child(row_icon(t, path)))
                                .child(match rename {
                                    Some((_, input, error)) => {
                                        rename_field(label, input, error.clone(), t)
                                    }
                                    None => div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(label),
                                })
                                .when_some(schema.filter(|_| rename.is_none()), |row, schema| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .whitespace_nowrap()
                                            .text_color(t.text_faint)
                                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                                            .font_weight(FontWeight::NORMAL)
                                            .child(schema),
                                    )
                                })
                                .when_some(
                                    crate::sidebar::shown_size(
                                        leaf.and_then(|leaf| leaf.size)
                                            .or_else(|| category_sizes.get(id).copied()),
                                        show_sizes,
                                    ),
                                    |row, size| {
                                        row.child(
                                            div()
                                                .flex_none()
                                                .whitespace_nowrap()
                                                .text_color(t.text_faint)
                                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                                .child(human_bytes(size)),
                                        )
                                    },
                                )
                                // In a slot as wide as the icon column, so the
                                // dot has something to hover and sits as far
                                // in from the right edge as the icons do from
                                // the left.
                                .when_some(
                                    marker.filter(|_| rename.is_none()),
                                    |row, (fill, tip)| {
                                        row.child(
                                            div()
                                                .id("explorer-marker")
                                                .flex_none()
                                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(dot(fill))
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(tip).build(window, cx)
                                                }),
                                        )
                                    },
                                )
                                .when_some(line, |row, after| {
                                    // Out through `ListItem`'s own `py_1` to
                                    // the row's edge.
                                    let edge = gpui::rems(-0.25);
                                    row.child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .right_0()
                                            .h(px(2.))
                                            .rounded(px(1.))
                                            .bg(t.accent)
                                            .map(|line| match after {
                                                true => line.bottom(edge),
                                                false => line.top(edge),
                                            }),
                                    )
                                }),
                        )
                        .debug_selector(move || format!("explorer-row-{index}"))
                        .when_some(leaf.filter(|_| !hidden && rename.is_none()), |row, leaf| {
                            let (profile, workspace) = (profile_id.clone(), workspace.clone());
                            super::sidebar::leaf_tip(row, entry.item(), leaf, move |cx| {
                                let workspace = workspace.upgrade()?;
                                let workspace = workspace.read(cx);
                                let comment =
                                    workspace.relation_comment(&profile, None, leaf.target)?;
                                Some(comment.to_string())
                            })
                        })
                        .when_some(file.clone(), |row, path| {
                            row.tooltip(move |window, cx| {
                                Tooltip::new(path.display().to_string()).build(window, cx)
                            })
                        })
                        .when(hidden, |row| {
                            row.tooltip(|window, cx| {
                                Tooltip::new(super::sidebar::hidden_by_filter()).build(window, cx)
                            })
                        });
                    // A drag that starts while the database is not known
                    // carries nothing, as the menus offer nothing then.
                    let dragged = match (shortcut, &query, leaf) {
                        _ if rename.is_some() => None,
                        (Some(shortcut), _, _) => Some(shortcut.pin()),
                        (None, Some(name), _) => Some(Pin::Member(Member::Query(name.clone()))),
                        (None, None, Some(leaf)) => workspace
                            .upgrade()
                            .and_then(|workspace| {
                                workspace.read(cx).member_in(&profile_id, leaf.target)
                            })
                            .map(Pin::Member),
                        _ => None,
                    };
                    let row = match dragged {
                        Some(pin) => {
                            let workspace = workspace.clone();
                            let dragged = DragShortcut {
                                profile: profile_id.clone(),
                                pin,
                                from: shortcut.and_then(|shortcut| shortcut.container(id)),
                                label: drag_label,
                            };
                            row.on_drag(dragged, move |dragged, grab, _, cx| {
                                _ = workspace.update(cx, |workspace, _| {
                                    workspace.explorer_drop = None;
                                });
                                cx.new(|_| DragLabel {
                                    label: dragged.label.clone(),
                                    strip: None,
                                    grab,
                                })
                            })
                        }
                        None => row,
                    };
                    let row = match rename.is_none() && (pinned_group || shortcut.is_some()) {
                        true => drop_target(
                            row,
                            entry.item().id.clone(),
                            shortcut.cloned(),
                            &workspace,
                            t,
                        ),
                        false => row,
                    };
                    // A click inside the field is the field's.
                    if rename.is_some() || missing {
                        return row;
                    }
                    if let Some(path) = file {
                        let workspace = workspace.clone();
                        return row.on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |workspace, cx| {
                                workspace.open_listed_file(path.clone(), window, cx);
                            });
                        });
                    }
                    if let Some(name) = query {
                        let workspace = workspace.clone();
                        return row.on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |workspace, cx| {
                                workspace.open_saved_query(name.clone(), window, cx);
                            });
                        });
                    }
                    if let Some((object, kind)) = hidden_relation {
                        let workspace = workspace.clone();
                        return row.on_click(move |_, window, cx| {
                            _ = workspace.update(cx, |workspace, cx| {
                                workspace.open_hidden_relation(&object, kind, window, cx);
                            });
                        });
                    }
                    let Some(leaf) = leaf else {
                        return row;
                    };
                    let workspace = workspace.clone();
                    // Every opened object gets a tab that stays until it is
                    // closed, so a second click on the same row is the same
                    // gesture as the first.
                    row.on_click(move |_, window, cx| {
                        _ = workspace.update(cx, |workspace, cx| {
                            workspace.open_explorer_target(leaf.target, window, cx);
                        });
                    })
                },
            )
            .context_menu(move |_, entry, menu, window, cx| {
                let id = entry.item().id.clone();
                let shortcut = menu_shortcuts.get(id.as_ref()).cloned();
                let Some(entity) = menu_workspace.upgrade() else {
                    return menu;
                };
                let state = entity.read(cx);
                if id.as_ref() == FILES_GROUP {
                    return files_group_menu(menu, state.settings.files_order, &menu_workspace);
                }
                let shortcuts = state
                    .profile()
                    .map(|profile| profile.shortcuts.clone())
                    .unwrap_or_default();
                if let Some(path) = menu_files.paths.get(id.as_ref()) {
                    return file_row_menu(menu, path, &menu_profile, &menu_workspace);
                }
                if is_shortcut_row(&id, shortcut.as_ref()) {
                    return shortcut_row_menu(
                        menu,
                        id,
                        shortcut.as_ref(),
                        &shortcuts,
                        &menu_profile,
                        &menu_workspace,
                        true,
                        window,
                        cx,
                    );
                }
                explorer_menu(
                    menu,
                    MenuRow {
                        leaf: menu_leaves.get(id.as_ref()).copied(),
                        label: entry.item().label.clone(),
                        id,
                        profile: menu_profile.clone(),
                        database: None,
                        listed: menu_database.clone(),
                        shortcut,
                    },
                    &menu_workspace,
                    window,
                    cx,
                )
            })
        });
        let content = div()
            .size_full()
            .flex()
            .flex_col()
            .when(message.is_none(), |column| {
                column.children(super::sidebar::empty_filter(
                    &profile.session.explorer_tree,
                    &profile.session.explorer_filter,
                    t,
                    cx,
                ))
            })
            .children(message.map(|(message, color)| {
                div()
                    .p(px(layout::SPACE_MD))
                    .text_color(color)
                    .child(message)
            }))
            .children(tree.map(|tree| {
                div()
                    .flex_1()
                    .min_h_0()
                    .key_context("Explorer")
                    .track_focus(&self.explorer_focus)
                    .on_action(cx.listener(Self::open_sidebar_item))
                    .child(tree)
            }));

        div()
            .size_full()
            .h_full()
            .flex()
            .flex_col()
            // No border of its own: the resizable split's handle already
            // paints the one hairline this edge gets.
            .child(
                ui::sidebar_filter(
                    &profile.session.explorer_filter,
                    crate::i18n::t("forms.filter_queries_and_objects"),
                    t,
                )
                .when(lists_schemas, |row| {
                    row.child(self.render_fold_schemas(true, t))
                        .child(self.render_fold_schemas(false, t))
                }),
            )
            .child(div().flex_1().min_h_0().child(content))
    }

    /// Dispatches what a bound shortcut does, so the two cannot come apart.
    fn render_fold_schemas(&self, open: bool, t: Theme) -> Button {
        let (id, glyph, label, chord) = match open {
            true => (
                "expand-schemas",
                icon::EXPAND_ALL,
                crate::i18n::t("palette.expand_all_schemas"),
                "expand_all_schemas",
            ),
            false => (
                "collapse-schemas",
                icon::COLLAPSE_ALL,
                crate::i18n::t("palette.collapse_all_schemas"),
                "collapse_all_schemas",
            ),
        };
        let hint = ui::chord_hint(chord, &self.settings.custom_keybindings);
        let tooltip = match hint.is_empty() {
            true => label.to_string(),
            false => format!("{label}  {hint}"),
        };
        icon_button(id, glyph, Tone::Quiet, Control::Inline, t)
            .tooltip(tooltip)
            .on_click(move |_, window, cx| match open {
                true => window.dispatch_action(Box::new(ExpandAllSchemas), cx),
                false => window.dispatch_action(Box::new(CollapseAllSchemas), cx),
            })
    }
}

/// One object's or schema's row of either tree, as its menu needs to know it.
pub(super) struct MenuRow {
    /// The row's id among simple mode's rows.
    pub(super) id: gpui::SharedString,
    pub(super) label: gpui::SharedString,
    /// The connection the row belongs to, which comes to the front before an
    /// item acts.
    pub(super) profile: String,
    /// The database the connections tree lists the row under.
    pub(super) database: Option<String>,
    /// The database the row was drawn from, which an export of it checks the
    /// connection is still on: `database` in the connections tree, and in
    /// simple mode, whose rows name none, the one its catalog is of.
    pub(super) listed: Option<String>,
    /// What the row opens, if it is an object.
    pub(super) leaf: Option<ExplorerLeaf>,
    pub(super) shortcut: Option<Shortcut>,
}

/// What an object's or a schema's row offers on a right click, in either
/// tree. Resolved against the row's own connection and database rather than
/// the one in front: a row's indices mean what they do in the catalog that
/// listed it, and a `main.t` of another database is not this one's.
pub(super) fn explorer_menu(
    menu: PopupMenu,
    row: MenuRow,
    workspace: &gpui::WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let Some(entity) = workspace.upgrade() else {
        return menu;
    };
    let state = entity.read(cx);
    let Some(profile) = state.profiles.iter().find(|found| found.id == row.profile) else {
        return menu;
    };
    let target = profile.config.target();
    let shortcuts = profile.shortcuts.clone();
    let held_in = match &row.shortcut {
        Some(Shortcut::Member { folder, .. }) => folder.clone(),
        _ => None,
    };
    // The connection's own database is the connection itself: it takes the
    // shortcuts, the export and the schema switch, which name no database.
    // What the menu offers is decided from it; an action is handed the row's
    // database as it is, and asks which that is when it runs, as a database
    // switch can land while the menu is open.
    let elsewhere = row
        .database
        .clone()
        .filter(|database| profile.active_database().as_deref() != Some(database.as_str()));
    // A diagram is of the row's database, read on a session of its own there.
    let draws_diagrams = profile.draws_diagrams();
    let node = state.row_node(&row.profile, row.database.as_deref(), &row.id, row.leaf);
    let Some(leaf) = row.leaf else {
        let Some(node) = node else {
            return menu;
        };
        let mut menu = menu;
        // First, where it was before the node actions came.
        if draws_diagrams && is_schema_row(&row.id) {
            let (workspace, profile_id) = (workspace.clone(), row.profile.clone());
            let (schema, database) = (row.label.to_string(), row.database.clone());
            menu = menu.item(
                PopupMenuItem::new(crate::i18n::t("forms.show_diagram")).on_click(
                    move |_, window, cx| {
                        let (schema, database) = (schema.clone(), database.clone());
                        on_profile(&workspace, &profile_id, cx, |workspace, cx| {
                            workspace.open_diagram(database, schema, None, window, cx);
                        });
                    },
                ),
            );
        }
        if target.picks_schema() && elsewhere.is_none() {
            let (workspace, profile_id) = (workspace.clone(), row.profile.clone());
            let schema = row.label.to_string();
            menu = menu.item(
                PopupMenuItem::new(crate::i18n::t("forms.set_as_active_schema"))
                    .checked(
                        profile
                            .active_schema()
                            .map(gpui::SharedString::from)
                            .as_ref()
                            == Some(&row.label),
                    )
                    .on_click(move |_, _, cx| {
                        let schema = schema.clone();
                        on_profile(&workspace, &profile_id, cx, |workspace, cx| {
                            workspace.set_schema(schema, cx);
                        });
                    }),
            );
        }
        let mut actions = node_actions(node.kind, &node.name, target);
        actions.retain(|action| {
            *action != NodeAction::FilterTables || state.table_scope_of(&node).is_some()
        });
        let menu = node_items(menu, &node, actions, workspace);
        let menu = if target.levels() == crate::db::Levels::DatabaseIsSchema
            || (elsewhere.is_none() && state.view_mode() == crate::sidebar::ViewMode::Simple)
        {
            super::database_tools::tools_menu(menu, &node, workspace, window, cx)
        } else {
            menu
        };
        // Last, below the node's own actions. The export reads the
        // connection's own database, so another one's schemas offer none.
        if !is_schema_row(&row.id) || elsewhere.is_some() || target.exports_schema().is_none() {
            return menu;
        }
        let (workspace, profile_id) = (workspace.clone(), row.profile.clone());
        let (schema, database) = (row.label.to_string(), row.listed.clone());
        return menu.separator().item(
            PopupMenuItem::new(crate::i18n::t("palette.export_schema_as_sql")).on_click(
                move |_, _, cx| {
                    let (schema, database) = (schema.clone(), database.clone());
                    on_profile(&workspace, &profile_id, cx, |workspace, cx| {
                        workspace.open_schema_export(database, schema, cx);
                    });
                },
            ),
        );
    };
    let member = match elsewhere {
        None => state.member_in(&row.profile, leaf.target),
        Some(_) => None,
    };
    let unknown = elsewhere.is_none() && profile.shortcut_database() == ShortcutDatabase::Unknown;
    let maintenance = node.as_ref().and_then(|node| {
        let actions = state.table_maintenance(node);
        (!actions.is_empty()).then(|| (node.clone(), actions))
    });
    let with_shortcuts = |mut menu: PopupMenu, window: &mut Window, cx: &mut App| {
        if let Some((node, actions)) = maintenance {
            let submenu = PopupMenu::build(window, cx, |menu, _, _| {
                // Right-arrow selects item zero, so the hint belongs at the end.
                node_items(menu, &node, actions, workspace)
                    .separator()
                    .item(PopupMenuItem::label(crate::i18n::t(
                        "forms.opens_sql_for_review",
                    )))
            });
            menu = menu.separator().item(PopupMenuItem::submenu(
                crate::i18n::t("forms.table_maintenance"),
                submenu,
            ));
        }
        match member.clone() {
            Some(member) => shortcut_menu(
                menu,
                member,
                held_in.clone(),
                &shortcuts,
                &row.profile,
                workspace,
                window,
                cx,
            ),
            None if unknown => unknown_database_items(menu),
            None => menu,
        }
    };
    let Some(node) = node else {
        return with_shortcuts(menu, window, cx);
    };
    let (schema, relation, kind) = match (node.kind, &node.schema) {
        (NodeKind::Relation(kind), Some(schema)) => (schema.clone(), node.name.clone(), kind),
        // A routine or a sequence offers its own actions and what a folder or
        // a pin does, and no more.
        _ => {
            let actions = node_actions(node.kind, &node.name, target);
            let menu = node_items(menu, &node, actions, workspace);
            return with_shortcuts(menu, window, cx);
        }
    };
    let engine = target.engine;
    let copy = |label: &'static str, text: String| {
        PopupMenuItem::new(label).on_click(move |_, _, cx| {
            views::copy_to_clipboard(ClipboardItem::new_string(text.clone()), cx);
        })
    };
    let ddl_names = (schema.clone(), relation.clone());
    let open = |label: &'static str, structure: bool| {
        let (workspace, profile) = (workspace.clone(), row.profile.clone());
        let (schema, relation, database) = (schema.clone(), relation.clone(), row.database.clone());
        PopupMenuItem::new(label).on_click(move |_, window, cx| {
            let (schema, relation, database) = (schema.clone(), relation.clone(), database.clone());
            on_profile(&workspace, &profile, cx, |workspace, cx| {
                workspace
                    .open_relation_view(database, schema, relation, kind, structure, window, cx);
            });
        })
    };
    let import_names = (schema.clone(), relation.clone());
    // Built here rather than through `PopupMenu::submenu`, for the reason the
    // grid's "Copy Rows As" gives: that wants the menu's own context, and a
    // tree hands over its own.
    let (export_workspace, export_names, export_profile) = (
        workspace.clone(),
        (row.listed.clone(), schema.clone(), relation.clone()),
        row.profile.clone(),
    );
    let exports = PopupMenu::build(window, cx, move |submenu, _, _| {
        let export = |label: &'static str, format: ExportFormat| {
            let (workspace, profile) = (export_workspace.clone(), export_profile.clone());
            let (database, schema, relation) = export_names.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                let (database, schema, relation) =
                    (database.clone(), schema.clone(), relation.clone());
                on_profile(&workspace, &profile, cx, |workspace, cx| {
                    workspace.export_relation(format, database, schema, relation, cx);
                });
            })
        };
        // The same list the selector beside Export offers, for the relation
        // this row names.
        let target = InsertTarget {
            relation: Some((export_names.1.clone(), export_names.2.clone())),
            ..InsertTarget::default()
        };
        ExportFormat::ALL
            .into_iter()
            .filter(|format| format.offered_on(engine, &target))
            .fold(submenu, |submenu, format| {
                submenu.item(export(format.label(), format))
            })
    });
    let mut menu = menu
        .item(open(crate::i18n::t("forms.open_data"), false))
        .item(open(crate::i18n::t("forms.open_structure"), true));
    if draws_diagrams && super::drawn_in_diagrams(kind) {
        let (workspace, profile) = (workspace.clone(), row.profile.clone());
        let (schema, relation, database) = (schema.clone(), relation.clone(), row.database.clone());
        menu = menu.item(
            PopupMenuItem::new(crate::i18n::t("forms.show_in_diagram")).on_click(
                move |_, window, cx| {
                    let (schema, relation, database) =
                        (schema.clone(), relation.clone(), database.clone());
                    on_profile(&workspace, &profile, cx, |workspace, cx| {
                        workspace.open_diagram(database, schema, Some(relation), window, cx);
                    });
                },
            ),
        );
    }
    if target.takes_imports(kind) {
        let (workspace, profile, database) =
            (workspace.clone(), row.profile.clone(), row.database.clone());
        menu = menu.item(
            PopupMenuItem::new(crate::i18n::t("menu.import_rows")).on_click(
                move |_, window, cx| {
                    let (schema, relation) = import_names.clone();
                    let database = database.clone();
                    on_profile(&workspace, &profile, cx, |workspace, cx| {
                        workspace.import_rows_into(database, schema, relation, window, cx);
                    });
                },
            ),
        );
    }
    // An export names no database, so only the connection's own are offered.
    if elsewhere.is_none() {
        menu = menu.item(PopupMenuItem::submenu(
            crate::i18n::t("diagram_view.export"),
            exports,
        ));
    }
    let menu = relation_copies(target, &schema, &relation, kind)
        .into_iter()
        .fold(menu, |menu, group| {
            group
                .into_iter()
                .fold(menu.separator(), |menu, (label, text)| match text {
                    Some(text) => menu.item(copy(label, text)),
                    None => {
                        let (workspace, profile, database, names) = (
                            workspace.clone(),
                            row.profile.clone(),
                            row.database.clone(),
                            ddl_names.clone(),
                        );
                        let (show_workspace, show_node) = (workspace.clone(), node.clone());
                        let (grants_workspace, grants_node) = (workspace.clone(), node.clone());
                        menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let (schema, relation) = names.clone();
                            let database = database.clone();
                            on_profile(&workspace, &profile, cx, |workspace, cx| {
                                workspace.copy_ddl(database, schema, relation, kind, cx);
                            });
                        }))
                        .item(PopupMenuItem::new(NodeAction::ShowDdl.label()).on_click(
                            move |_, window, cx| {
                                let node = show_node.clone();
                                _ = show_workspace.update(cx, |workspace, cx| {
                                    workspace.run_node_action(
                                        &node,
                                        NodeAction::ShowDdl,
                                        window,
                                        cx,
                                    )
                                });
                            },
                        ))
                        .when(target.lists_roles(), |menu| {
                            menu.item(PopupMenuItem::new(NodeAction::ShowGrants.label()).on_click(
                                move |_, window, cx| {
                                    let node = grants_node.clone();
                                    _ = grants_workspace.update(cx, |workspace, cx| {
                                        workspace.run_node_action(
                                            &node,
                                            NodeAction::ShowGrants,
                                            window,
                                            cx,
                                        )
                                    });
                                },
                            ))
                        })
                    }
                })
        });
    let menu = with_shortcuts(menu, window, cx);
    if elsewhere.is_none() && kind == crate::db::RelationKind::Table && target.copies_table() {
        node_items(
            menu.separator(),
            &node,
            vec![NodeAction::DuplicateTable, NodeAction::CopyTableTo],
            workspace,
        )
    } else {
        menu
    }
}

/// Whether `id` is a row [`shortcut_row_menu`] draws the menu of: a saved
/// query, a folder, the Pinned group, or a pin whose object is gone or the
/// connection's filter hides.
pub(super) fn is_shortcut_row(id: &str, shortcut: Option<&Shortcut>) -> bool {
    matches!(
        shortcut,
        Some(
            Shortcut::Folder(_)
                | Shortcut::Member { missing: true, .. }
                | Shortcut::Member { hidden: true, .. }
        )
    ) || id == PINNED_GROUP
        || saved_query(id)
            .or_else(|| shortcut.and_then(Shortcut::query))
            .is_some()
}

/// The menu of a row [`is_shortcut_row`] says is one, in either tree, acting
/// on `profile`. `renames` is whether the tree draws the field a Rename…
/// types into, which the connections tree does not.
// The row, what it is among the shortcuts, the shortcuts, the connection and
// the workspace are each a different thing, as for `shortcut_menu`.
#[allow(clippy::too_many_arguments)]
pub(super) fn shortcut_row_menu(
    menu: PopupMenu,
    id: gpui::SharedString,
    shortcut: Option<&Shortcut>,
    shortcuts: &Shortcuts,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
    renames: bool,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let held_in = match shortcut {
        Some(Shortcut::Member { folder, .. }) => folder.clone(),
        _ => None,
    };
    match shortcut {
        Some(Shortcut::Folder(name)) => {
            let pinned = shortcuts.pinned(&Pin::Folder(name.clone()));
            return folder_menu(menu, name, id, pinned, profile, workspace, renames);
        }
        Some(Shortcut::Member {
            member,
            missing: true,
            ..
        })
        | Some(Shortcut::Member {
            member,
            hidden: true,
            ..
        }) => {
            return removal_items(menu, member, held_in, shortcuts, profile, workspace);
        }
        _ => {}
    }
    if id.as_ref() == PINNED_GROUP {
        let (workspace, profile) = (workspace.clone(), profile.to_string());
        return menu.item(
            PopupMenuItem::new(crate::i18n::t("forms.new_folder")).on_click(
                move |_, window, cx| {
                    on_profile(&workspace, &profile, cx, |workspace, cx| {
                        workspace.new_folder(None, window, cx);
                    });
                },
            ),
        );
    }
    let query = saved_query(&id)
        .or_else(|| shortcut.and_then(Shortcut::query))
        .map(str::to_string);
    let Some(name) = query else {
        return menu;
    };
    let menu = saved_query_menu(menu, &name, id, profile, workspace, renames);
    shortcut_menu(
        menu,
        Member::Query(name),
        held_in,
        shortcuts,
        profile,
        workspace,
        window,
        cx,
    )
}

/// What the Files group's rows of `profile` stand for, by row id, read once
/// per frame for the tree's row closure.
#[derive(Clone, Default)]
pub(super) struct ListedFiles {
    pub(super) paths: HashMap<String, PathBuf>,
    pub(super) open: HashSet<String>,
    /// Gone at the last look, and not open in a tab, which keeps its text.
    pub(super) missing: HashSet<String>,
}

impl ListedFiles {
    pub(super) fn of(profile: &Profile) -> Self {
        let open: HashSet<String> = profile
            .session
            .queries
            .iter()
            .filter_map(|tab| Some(explorer::file_row(&tab.file.as_ref()?.path)))
            .collect();
        let missing = profile
            .missing_files
            .iter()
            .map(|path| explorer::file_row(path))
            .filter(|row| !open.contains(row))
            .collect();
        Self {
            paths: profile
                .listed_files()
                .into_iter()
                .map(|path| (explorer::file_row(&path), path))
                .collect(),
            open,
            missing,
        }
    }
}

/// What revealing a file is called where it is revealed.
#[cfg(target_os = "macos")]
const REVEAL: &str = "forms.reveal_mac";
#[cfg(target_os = "windows")]
const REVEAL: &str = "forms.reveal_windows";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const REVEAL: &str = "forms.reveal_other";

/// What a listed file's row offers, in either tree. Remove from List leaves
/// the file where it is: deleting one is the file manager's job.
pub(super) fn file_row_menu(
    menu: PopupMenu,
    path: &Path,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenu {
    let item =
        |label: &'static str,
         act: fn(&mut Workspace, PathBuf, &mut Window, &mut Context<Workspace>)| {
            let (workspace, profile, path) =
                (workspace.clone(), profile.to_string(), path.to_path_buf());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                on_profile(&workspace, &profile, cx, |workspace, cx| {
                    act(workspace, path.clone(), window, cx)
                });
            })
        };
    menu.item(item(
        crate::i18n::t("palette.verb.open"),
        |workspace, path, window, cx| workspace.open_listed_file(path, window, cx),
    ))
    .item(item(crate::i18n::t(REVEAL), |_, path, _, cx| {
        cx.reveal_path(&path)
    }))
    .separator()
    .item(item(
        crate::i18n::t("forms.remove_from_list"),
        |workspace, path, _, cx| workspace.forget_recent_file(&path, cx),
    ))
}

/// What the Files group's own row offers, in either tree: the order of its
/// rows, which is every connection's.
pub(super) fn files_group_menu(
    menu: PopupMenu,
    current: FilesOrder,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenu {
    FilesOrder::ALL.into_iter().fold(menu, |menu, order| {
        let workspace = workspace.clone();
        menu.item(
            PopupMenuItem::new(order.label())
                .checked(order == current)
                .on_click(move |_, _, cx| {
                    _ = workspace.update(cx, |workspace, cx| workspace.set_files_order(order, cx));
                }),
        )
    })
}

/// What a saved query's row offers on a right click: what its tab offers, for
/// a query that may have no tab open.
fn saved_query_menu(
    menu: PopupMenu,
    name: &str,
    row: gpui::SharedString,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
    renames: bool,
) -> PopupMenu {
    let action =
        |label: &'static str,
         act: fn(&mut Workspace, String, &mut Window, &mut Context<Workspace>)| {
            let (workspace, profile) = (workspace.clone(), profile.to_string());
            let name = name.to_string();
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                on_profile(&workspace, &profile, cx, |workspace, cx| {
                    act(workspace, name.clone(), window, cx)
                });
            })
        };
    let menu = menu.item(action(
        crate::i18n::t("palette.verb.open"),
        |workspace, name, window, cx| workspace.open_saved_query(name, window, cx),
    ));
    let menu = match renames {
        true => menu.item({
            let workspace = workspace.clone();
            let name = name.to_string();
            PopupMenuItem::new(crate::i18n::t("palette.rename_2")).on_click(move |_, window, cx| {
                _ = workspace.update(cx, |workspace, cx| {
                    workspace.start_query_rename(name.clone(), row.clone(), window, cx)
                });
            })
        }),
        false => menu,
    };
    menu.separator().item(action(
        crate::i18n::t("forms.delete_2"),
        |workspace, name, _, cx| workspace.ask_delete_saved_query(name, cx),
    ))
}

/// What a folder's row offers.
fn folder_menu(
    menu: PopupMenu,
    name: &str,
    row: gpui::SharedString,
    pinned: bool,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
    renames: bool,
) -> PopupMenu {
    let menu = match renames {
        true => {
            let (workspace, name) = (workspace.clone(), name.to_string());
            menu.item(
                PopupMenuItem::new(crate::i18n::t("palette.rename_2")).on_click(
                    move |_, window, cx| {
                        _ = workspace.update(cx, |workspace, cx| {
                            workspace.start_rename(name.clone(), true, row.clone(), window, cx)
                        });
                    },
                ),
            )
        }
        false => menu,
    };
    let (delete, folder) = ((workspace.clone(), profile.to_string()), name.to_string());
    menu.item(pin_item(
        pinned,
        Pin::Folder(name.to_string()),
        profile,
        workspace,
    ))
    .separator()
    .item(
        PopupMenuItem::new(crate::i18n::t("forms.delete_2")).on_click(move |_, _, cx| {
            let (workspace, profile) = &delete;
            on_profile(workspace, profile, cx, |workspace, cx| {
                workspace.ask_delete_folder(folder.clone(), cx)
            });
        }),
    )
}

/// What every object's and saved query's row offers for folders and pins,
/// wherever the row is drawn: "Add to Folder" with a check on each folder it
/// is in, which toggles, and Pin or Unpin.
// The member's identity, where it is held, the shortcuts it joins and the
// connection and workspace an item acts on are each a different thing, and a
// struct for them would be a type its two callers fill and nothing else reads.
#[allow(clippy::too_many_arguments)]
fn shortcut_menu(
    menu: PopupMenu,
    member: Member,
    held_in: Option<String>,
    shortcuts: &Shortcuts,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let mut folders: Vec<(String, bool)> = shortcuts
        .folders
        .iter()
        .map(|folder| (folder.name.clone(), shortcuts.holds(&folder.name, &member)))
        .collect();
    folders.sort_by_cached_key(|(name, _)| name.to_lowercase());
    let (submenu_workspace, submenu_member) = (workspace.clone(), member.clone());
    let submenu_profile = profile.to_string();
    // Built here rather than through `PopupMenu::submenu`, as "Export" is.
    let submenu = PopupMenu::build(window, cx, move |submenu, _, _| {
        let toggle = |name: &String, held: bool| {
            let (workspace, member, name, profile) = (
                submenu_workspace.clone(),
                submenu_member.clone(),
                name.clone(),
                submenu_profile.clone(),
            );
            PopupMenuItem::new(name.clone())
                .checked(held)
                .on_click(move |_, _, cx| {
                    on_profile(&workspace, &profile, cx, |workspace, cx| {
                        workspace.toggle_in_folder(name.clone(), member.clone(), cx)
                    });
                })
        };
        let submenu = folders.iter().fold(submenu, |submenu, (name, held)| {
            submenu.item(toggle(name, *held))
        });
        let submenu = match folders.is_empty() {
            true => submenu,
            false => submenu.separator(),
        };
        submenu.item(
            PopupMenuItem::new(crate::i18n::t("forms.new_folder")).on_click(
                move |_, window, cx| {
                    _ = submenu_workspace.update(cx, |workspace, cx| {
                        if workspace.make_front(&submenu_profile, cx) {
                            workspace.new_folder(Some(submenu_member.clone()), window, cx)
                        }
                    });
                },
            ),
        )
    });
    let pin = Pin::Member(member.clone());
    let menu = menu
        .separator()
        .item(PopupMenuItem::submenu(
            crate::i18n::t("forms.add_to_folder"),
            submenu,
        ))
        .item(pin_item(shortcuts.pinned(&pin), pin, profile, workspace));
    match held_in {
        Some(folder) => menu.item(remove_item(folder, member, profile, workspace)),
        None => menu,
    }
}

/// Folders and pins, greyed while the database an object is in is not known:
/// a shortcut made without it would open the same name in any database.
fn unknown_database_items(menu: PopupMenu) -> PopupMenu {
    menu.separator()
        .item(PopupMenuItem::new(crate::i18n::t("forms.add_to_folder")).disabled(true))
        .item(PopupMenuItem::new(crate::i18n::t("sidebar.pin")).disabled(true))
        .label(crate::i18n::t("forms.the_database_is_not_known_yet"))
}

/// All a missing member's row offers: taking it out of where it is listed.
fn removal_items(
    menu: PopupMenu,
    member: &Member,
    held_in: Option<String>,
    shortcuts: &Shortcuts,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenu {
    let pin = Pin::Member(member.clone());
    let menu = match held_in {
        Some(folder) => menu.item(remove_item(folder, member.clone(), profile, workspace)),
        None => menu,
    };
    match shortcuts.pinned(&pin) {
        true => menu.item(pin_item(true, pin, profile, workspace)),
        false => menu,
    }
}

/// A row in a folder or the Pinned group, or the group itself, taking a
/// dragged shortcut: a folder's row and the group's light up, and a member's
/// draws the line between its neighbours where the drop would go.
fn drop_target(
    row: ListItem,
    id: gpui::SharedString,
    shortcut: Option<Shortcut>,
    workspace: &gpui::WeakEntity<Workspace>,
    t: Theme,
) -> ListItem {
    let land = {
        let id = id.clone();
        std::rc::Rc::new(move |dragged: &Pin, after: bool| {
            landing(&id, shortcut.as_ref(), dragged, after)
        })
    };
    let (moved, dropped) = (workspace.clone(), workspace.clone());
    row.can_drop({
        let land = land.clone();
        move |dragged, _, _| {
            dragged
                .downcast_ref::<DragShortcut>()
                .is_some_and(|dragged| land(&dragged.pin, false).is_some())
        }
    })
    .drag_over::<DragShortcut>({
        let land = land.clone();
        move |style, dragged, _, _| match land(&dragged.pin, false) {
            Some(Landing::Folder(_) | Landing::Pinned) => style.bg(t.element_active),
            _ => style,
        }
    })
    // Every row hears every move, so each says only whether it is the one
    // under the pointer.
    .on_drag_move::<DragShortcut>({
        let (land, row) = (land.clone(), id.clone());
        move |event, _, cx| {
            let (position, bounds) = (event.event.position, event.bounds);
            let after = position.y > bounds.center().y;
            let beside = bounds.contains(&position)
                && matches!(
                    land(&event.drag(cx).pin, after),
                    Some(Landing::Beside { .. })
                );
            _ = moved.update(cx, |workspace, cx| {
                workspace.hover_drop(&row, beside.then_some(after), cx)
            });
        }
    })
    .on_drop(move |dragged: &DragShortcut, _, cx| {
        _ = dropped.update(cx, |workspace, cx| {
            let after = workspace
                .explorer_drop
                .as_ref()
                .is_some_and(|(row, after)| *row == id && *after);
            if let Some(landing) = land(&dragged.pin, after) {
                workspace.drop_shortcut(dragged, landing, cx);
            }
        });
    })
}

fn pin_item(
    pinned: bool,
    pin: Pin,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenuItem {
    let (workspace, profile) = (workspace.clone(), profile.to_string());
    PopupMenuItem::new(if pinned {
        crate::i18n::t("comparison.unpin")
    } else {
        crate::i18n::t("sidebar.pin")
    })
    .on_click(move |_, _, cx| {
        on_profile(&workspace, &profile, cx, |workspace, cx| {
            workspace.toggle_pin(pin.clone(), cx)
        });
    })
}

fn remove_item(
    folder: String,
    member: Member,
    profile: &str,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenuItem {
    let (workspace, profile) = (workspace.clone(), profile.to_string());
    PopupMenuItem::new(crate::i18n::t("forms.remove_from_folder")).on_click(move |_, _, cx| {
        on_profile(&workspace, &profile, cx, |workspace, cx| {
            workspace.toggle_in_folder(folder.clone(), member.clone(), cx)
        });
    })
}

/// The items a node's `actions` make, each running through
/// [`Workspace::run_node_action`] on the node the menu was built for.
pub(super) fn node_items(
    menu: PopupMenu,
    node: &SelectedNode,
    actions: Vec<NodeAction>,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenu {
    actions.into_iter().fold(menu, |menu, action| {
        let (workspace, node) = (workspace.clone(), node.clone());
        menu.item(PopupMenuItem::new(action.label()).on_click({
            let action = action.clone();
            move |_, window, cx| {
                let (node, action) = (node.clone(), action.clone());
                _ = workspace.update(cx, |workspace, cx| {
                    workspace.run_node_action(&node, action, window, cx)
                });
            }
        }))
    })
}

/// The menu of a selection of several rows: how many, then what applies to
/// all of them.
pub(super) fn selection_menu(
    menu: PopupMenu,
    header: String,
    actions: Vec<SelectionAction>,
    workspace: &gpui::WeakEntity<Workspace>,
) -> PopupMenu {
    actions.into_iter().fold(
        menu.item(PopupMenuItem::label(header)).separator(),
        |menu, action| {
            let workspace = workspace.clone();
            menu.item(
                PopupMenuItem::new(action.label()).on_click(move |_, window, cx| {
                    _ = workspace.update(cx, |workspace, cx| {
                        workspace.run_selection_action(action, window, cx)
                    });
                }),
            )
        },
    )
}

/// Run `act` with the connection `profile` in front. A row of another
/// connection in the connections tree acts for that connection: the gate, the
/// mode and the shortcuts an item meets are its own, never the front one's.
fn on_profile(
    workspace: &gpui::WeakEntity<Workspace>,
    profile: &str,
    cx: &mut App,
    act: impl FnOnce(&mut Workspace, &mut Context<Workspace>),
) {
    _ = workspace.update(cx, |workspace, cx| {
        if workspace.make_front(profile, cx) {
            act(workspace, cx)
        }
    });
}

/// A saved query's name as a field, laid over the label it replaces. The
/// label stays, unseen, to hold the row's height: the tree's rows are all as
/// tall as its first, and a field taller than a label would push nothing but
/// spill over its neighbours. A refusal floats under the field for the same
/// reason.
fn rename_field(
    label: StyledText,
    input: &Entity<InputState>,
    error: Option<String>,
    t: Theme,
) -> gpui::Div {
    let field = div()
        .relative()
        .w_full()
        .h(px(layout::chrome(layout::CONTROL_HEIGHT_INLINE)))
        .flex()
        .items_center()
        .rounded(px(layout::RADIUS_CONTROL))
        .border_1()
        .border_color(if error.is_some() { t.danger } else { t.accent })
        .bg(t.bg)
        .child(
            Input::new(input)
                .appearance(false)
                .h_full()
                .px(px(layout::SPACE_XS))
                .py_0()
                .text_size(px(layout::chrome(layout::TEXT_MD))),
        )
        .children(error.map(|message| {
            div()
                .absolute()
                .top_full()
                .left_0()
                .mt(px(2.))
                .child(gpui::deferred(
                    gpui::anchored()
                        .snap_to_window_with_margin(px(layout::SPACE_SM))
                        .child(raised_card(
                            div()
                                .max_w(px(layout::SIDEBAR_DEFAULT_WIDTH))
                                .px(px(layout::SPACE_SM))
                                .py(px(layout::SPACE_XS))
                                .rounded(px(layout::RADIUS_CONTROL))
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.danger)
                                .child(message),
                            t,
                        )),
                ))
        }));
    div()
        .flex_1()
        .min_w_0()
        .relative()
        .child(div().invisible().whitespace_nowrap().child(label))
        .child(
            // Out by the field's own inset, so the name does not move as the
            // row turns into it.
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(-(layout::SPACE_XS + 1.)))
                .right_0()
                .flex()
                .items_center()
                .child(field),
        )
}

fn note(t: Theme, text: &'static str) -> AnyElement {
    div()
        .px(px(layout::SPACE_SM))
        .py(px(layout::SPACE_XS))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text_muted)
        .child(text)
        .into_any_element()
}

/// A row in the welcome surface's list of projects.
pub(super) fn welcome_row(id: impl Into<gpui::ElementId>, t: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(layout::chrome(30.)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .hover(|style| style.bg(t.element_hover))
}

pub(super) fn name_field(input: &Entity<InputState>) -> AnyElement {
    div()
        .px(px(layout::SPACE_XS))
        .py(px(layout::SPACE_XS))
        .child(gpui_component::Sizable::small(Input::new(input)))
        .into_any_element()
}

/// One step of the titlebar's path. The project, the connection, its database
/// and its schema all look and hover alike, so the path reads as one thing.
/// `keep_end` cuts a label that does not fit at its start: a nested project's
/// own name is the last part of it.
fn crumb(
    id: &'static str,
    t: Theme,
    marker: Option<AnyElement>,
    label: impl Into<gpui::SharedString>,
    placeholder: bool,
    keep_end: bool,
    max_width: f32,
) -> Button {
    let label = label.into();
    ui::control(id, Tone::Quiet, Control::Compact)
        .debug_selector(move || id.into())
        .accessibility_label(label.clone())
        .flex_shrink_0()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .h(px(layout::chrome(layout::CONTROL_HEIGHT_COMPACT)))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text)
        .font_weight(FontWeight::MEDIUM)
        .children(marker)
        .child(
            div()
                .max_w(px(max_width))
                .overflow_hidden()
                .text_ellipsis()
                .when(keep_end, |label| label.text_ellipsis_start())
                .whitespace_nowrap()
                .when(placeholder, |label| label.italic())
                .child(label),
        )
        .child(row_icon(t, icon::CHEVRON_DOWN))
}

fn crumb_separator(t: Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .text_color(t.text_faint)
        .child("/")
        .into_any_element()
}

/// A field of the connection form: its label, then whatever takes the rest of
/// the row. The label focuses the field, as a form's label does.
fn field_row(
    id: &'static str,
    label: &'static str,
    input: &Entity<InputState>,
    control: impl IntoElement,
    t: Theme,
) -> gpui::Div {
    nested_field_row(0., id, label, input, control, t)
}

/// [`field_row`] with its label stepped in by `indent`, for a field that
/// belongs to the switch above it. The field itself stays in line with the
/// others.
fn nested_field_row(
    indent: f32,
    id: &'static str,
    label: &'static str,
    input: &Entity<InputState>,
    control: impl IntoElement,
    t: Theme,
) -> gpui::Div {
    let target = input.clone();
    div()
        .flex()
        .items_center()
        .min_h(px(layout::chrome(layout::FORM_ROW_HEIGHT)))
        .px(px(layout::SPACE_LG))
        .child(
            div()
                .id(id)
                .debug_selector(move || id.into())
                .flex_shrink_0()
                .w(px(layout::FORM_LABEL_WIDTH))
                .pl(px(indent))
                .text_color(t.text_muted)
                .child(label)
                .on_click(move |_, window, cx| target.focus_handle(cx).focus(window, cx)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .child(control),
        )
}

/// A small boxed field for a number of seconds, its unit after it.
fn seconds_field(input: &Entity<InputState>, t: Theme) -> gpui::Div {
    number_field(input, "s", t)
}

/// A small boxed field for a whole number of `unit`, the unit after it.
fn number_field(input: &Entity<InputState>, unit: &'static str, t: Theme) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .w(px(layout::chrome(layout::FORM_TIMEOUT_WIDTH)))
        .h(px(Control::Compact.height()))
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .border_1()
        .border_color(t.border)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(gpui_component::Sizable::small(bare(input))),
        )
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_faint)
                .child(unit),
        )
}

/// A field with nothing around it: the row it sits in is the box.
fn bare(input: &Entity<InputState>) -> Input {
    Input::new(input).appearance(false).p_0()
}

/// The path fields the form is drawing, each with a [`browse_button`].
fn shown_file_fields<'a>(form: &'a ConnectionForm, cx: &App) -> Vec<&'a Entity<InputState>> {
    let fields = form.target().fields();
    match fields {
        Fields::Warehouse => Vec::new(),
        Fields::File if form.ssh_file() => Vec::new(),
        Fields::File => vec![&form.path],
        Fields::Account => vec![&form.private_key],
        Fields::Server | Fields::ConnectionString => {
            let mut shown = Vec::new();
            if fields == Fields::Server && form.shows_root_certificate(cx) {
                shown.push(&form.root_certificate);
            }
            if fields == Fields::Server && form.shows_client_certificate() {
                shown.extend([&form.client_certificate, &form.client_key]);
            }
            if form.active_transport() == Transport::Ssh {
                shown.push(&form.ssh_identity_file);
            }
            if form.active_transport() == Transport::Ssm && form.ssm_advanced {
                shown.extend([&form.ssm_aws_cli, &form.ssm_plugin]);
            }
            if form.active_transport() == Transport::Kubernetes && form.k8s_advanced {
                shown.extend([&form.k8s_kubeconfig, &form.k8s_kubectl]);
            }
            if form.active_transport() == Transport::CloudSql && form.cloud_sql_advanced {
                shown.extend([
                    &form.cloud_sql_proxy,
                    &form.cloud_sql_gcloud,
                    &form.cloud_sql_credentials,
                ]);
            }
            shown
        }
    }
}

/// A secret's field, masked. On an edit whose profile has one saved and
/// nothing typed over it, it ends in a button that marks the saved one to be
/// removed on save, and back: the way to remove a secret the field never
/// shows.
fn secret_field(
    form: &crate::connection_form::ConnectionForm,
    field: SecretField,
    t: Theme,
    cx: &Context<Workspace>,
) -> Input {
    let input = bare(form.secret_input(field)).mask_toggle();
    if !form.offers_removal(field, cx) {
        return input;
    }
    let id = match field {
        SecretField::Password => "remove-password",
        SecretField::SshPassphrase => "remove-ssh-passphrase",
        SecretField::SshPassword => "remove-ssh-password",
        SecretField::ProxyPassword => "remove-proxy-password",
    };
    let (icon, tooltip) = if form.is_removing(field) {
        (icon::RESET, crate::i18n::t("forms.keep_the_saved_one"))
    } else {
        (icon::DELETE, crate::i18n::t("forms.remove_the_saved_one"))
    };
    input.suffix(
        icon_button(id, icon, Tone::Quiet, Control::Compact, t)
            .tooltip(tooltip)
            .on_click(cx.listener(move |workspace, _, window, cx| {
                if let Some(form) = &mut workspace.form {
                    form.toggle_removing(field, window, cx);
                }
                cx.notify();
            })),
    )
}

fn browse_button(
    id: &'static str,
    input: &Entity<InputState>,
    t: Theme,
    cx: &Context<Workspace>,
) -> gpui_component::button::Button {
    let input = input.clone();
    icon_button(id, icon::BROWSE, Tone::Quiet, Control::Compact, t)
        .ml(px(layout::SPACE_SM))
        .tooltip(crate::i18n::t("forms.choose_a_file"))
        .on_click(cx.listener(move |workspace, _, window, cx| {
            workspace.browse_into(input.clone(), window, cx);
        }))
}

/// A port after its host, behind a hairline and the colon that joins the two
/// in a URL.
fn port_field(input: &Entity<InputState>, t: Theme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .w(px(layout::FORM_PORT_WIDTH))
        .ml(px(layout::SPACE_SM))
        .pl(px(layout::SPACE_SM))
        .border_l_1()
        .border_color(t.border)
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(div().text_color(t.text_faint).child(":"))
        .child(div().flex_1().min_w_0().child(bare(input)))
}

const TUNNEL_REVEAL_MS: u64 = 220;
const TUNNEL_REVEAL_PX: f32 = 4.;

/// The tunnel rows, settling in once as the tunnel is switched on. Keyed by the
/// row, so it plays each time they mount and never again while they stay.
fn revealed(row: gpui::Div, section: &'static str, index: usize, animate: bool) -> AnyElement {
    if !animate {
        return row.into_any_element();
    }
    row.relative()
        .with_animation(
            (section, index),
            Animation::new(Duration::from_millis(TUNNEL_REVEAL_MS)).with_easing(ease_out_quint()),
            |row, delta| row.opacity(delta).top(px(-TUNNEL_REVEAL_PX * (1. - delta))),
        )
        .into_any_element()
}

/// Whether the sidebar draws its tree: with a catalog that lists something,
/// and while the catalog is away too, so a connection that is down or still
/// loading has its files, saved queries, folders and pins within reach.
pub(super) fn explorer_drawn(profile: &Profile) -> bool {
    matches!(&profile.catalog, CatalogState::Loaded(catalog, _) if !catalog.schemas.is_empty())
        || !profile.session.saved_queries.is_empty()
        || !profile.listed_files().is_empty()
        || profile.shortcuts != Shortcuts::default()
}

/// What the form's footer says beside Test: a Help command's notice while it
/// lasts, then the form's error, then the last test.
fn footer_status(
    notice: Option<&(Status, String)>,
    error: Option<&String>,
    test: Option<&ConnectionTest>,
) -> Option<(Status, String)> {
    if let Some((status, message)) = notice {
        return Some((*status, message.clone()));
    }
    match (error, test) {
        (Some(error), _) => Some((Status::Failed, error.clone())),
        (None, Some(ConnectionTest::Running(_, _))) => Some((
            Status::Connecting,
            crate::i18n::t("forms.testing_connection").to_string(),
        )),
        (None, Some(ConnectionTest::Passed(reported))) => Some((
            Status::Connected,
            reported.as_ref().map_or_else(
                || crate::i18n::t("forms.connection_succeeded").to_string(),
                Reported::sentence,
            ),
        )),
        (None, Some(ConnectionTest::Failed(message))) => Some((Status::Failed, message.clone())),
        (None, None) => None,
    }
}

/// What a dialog button does when pressed.
type DialogAnswer = fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

/// The button the ring starts on when `dialog` goes up, counted from the right:
/// Cancel for the one that ends the user's transaction and the one that widens
/// what an agent may reach, the primary for every other.
fn first_choice(dialog: Option<&str>) -> usize {
    match dialog {
        // Cancel, so an `enter` held or repeated from the palette row or click
        // that raised it cancels rather than grants.
        Some("agent-visibility" | "agent-writes-auto") => 1,
        // Commit and Roll back cannot be undone, so an `enter` held or
        // repeated from the click that raised it opens nothing it should not.
        Some("end-transaction") => 2,
        // Quitting rolls the transaction back.
        Some("quit") => 1,
        _ => 0,
    }
}

pub(super) fn agent_code(text: &str, language: &'static str, cx: &App) -> gpui::Div {
    let body = div()
        .min_w_0()
        .font_family(fonts(cx).editor.clone())
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .line_height(gpui::relative(1.55))
        .whitespace_nowrap();
    if text.len() <= 8192 && text.lines().count() <= 128 {
        let lines = ui::example_lines(
            text,
            language,
            &cx.theme().highlight_theme,
            approval_marker(*theme(cx)),
        );
        body.children(lines.into_iter().enumerate().map(|(i, (line, runs))| {
            div()
                .min_h(px(layout::chrome(layout::TEXT_SM) * 1.55))
                .child(
                    crate::selectable::SelectableStyledText::new(("line", i), line.into(), runs)
                        .document_order(i as u64),
                )
        }))
    } else {
        body.child(ui::visible(text).display)
    }
}

/// How a `[U+XXXX]` marker in the approval's statement is drawn: DBDelve's own,
/// on the accent so it cannot pass for the statement's text, in the ink every
/// other label on the accent wears.
fn approval_marker(t: Theme) -> gpui::HighlightStyle {
    gpui::HighlightStyle {
        color: Some(t.on_accent.into()),
        background_color: Some(t.accent.into()),
        ..Default::default()
    }
}

/// The ink of Approve's label: the faint one until it arms, so the one redraw
/// the arm causes is a change the person can see, and the quiet tone's once it
/// has. A change of state, never a countdown (D-09).
fn approve_ink(t: Theme, armed: bool) -> theme::color::Srgb {
    if armed {
        Tone::Quiet.ink(t)
    } else {
        t.text_faint
    }
}

/// Whether a click is one Approve answers: a single mouse click that is not the
/// one that brought the window forward. Refused, each for its own reason:
/// - a double click, whose second press may land on a button that appeared
///   under the pointer after the first;
/// - the activating click, which was aimed at the window and not at Approve;
/// - a key, which must never approve (the button is not a tab stop, and
///   `enter` on the dialog is Deny);
/// - a touch, which has no place on a desktop dialog.
fn approves(event: &gpui::ClickEvent) -> bool {
    matches!(event, gpui::ClickEvent::Mouse(_)) && event.click_count() == 1 && !event.first_focus()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_wears_the_ink_drawn_on_the_accent() {
        for theme in theme::Theme::built_in() {
            let t = theme.for_popup();
            let marker = approval_marker(t);
            assert_eq!(marker.color, Some(t.on_accent.into()));
            assert_eq!(marker.background_color, Some(t.accent.into()));
        }
    }

    #[test]
    fn approve_is_drawn_dimmer_until_it_arms_on_every_theme() {
        for theme in theme::Theme::built_in() {
            let t = theme.for_popup();
            assert_eq!(approve_ink(t, true), Tone::Quiet.ink(t));
            assert_ne!(approve_ink(t, false), approve_ink(t, true));
        }
    }

    #[test]
    fn approve_takes_only_a_single_ordinary_mouse_click() {
        use gpui::{ClickEvent, MouseClickEvent, MouseDownEvent, MouseUpEvent};

        let mouse = |count, first_mouse| {
            ClickEvent::Mouse(MouseClickEvent {
                down: MouseDownEvent {
                    click_count: count,
                    first_mouse,
                    ..Default::default()
                },
                up: MouseUpEvent {
                    click_count: count,
                    ..Default::default()
                },
            })
        };
        assert!(approves(&mouse(1, false)), "a plain click");
        assert!(!approves(&mouse(2, false)), "a double click");
        assert!(!approves(&mouse(1, true)), "the click that woke the window");
        assert!(
            !approves(&ClickEvent::Keyboard(Default::default())),
            "a key"
        );
        assert!(!approves(&ClickEvent::Touch(Default::default())), "a touch");
    }

    #[test]
    fn a_help_notice_covers_the_form_status_without_replacing_it() {
        let error = "password authentication failed".to_string();
        let notice = (Status::Idle, "Diagnostics copied.".to_string());
        assert_eq!(
            footer_status(Some(&notice), Some(&error), None),
            Some(notice.clone())
        );
        assert_eq!(
            footer_status(None, Some(&error), None),
            Some((Status::Failed, error))
        );
        let failed = ConnectionTest::Failed("timed out".into());
        assert_eq!(
            footer_status(Some(&notice), None, Some(&failed)),
            Some(notice)
        );
        assert_eq!(
            footer_status(None, None, Some(&failed)),
            Some((Status::Failed, "timed out".into()))
        );
    }

    #[test]
    fn a_tunnels_reason_keeps_its_own_line_in_the_footer() {
        // The shape `proxy::Tunnel::explain` and `ssh::Tunnel::explain` build.
        let message = "Connection reset by peer (os error 54)\n\
                       The HTTP proxy 127.0.0.1:58888 refused the username and password (401).";
        let failed = ConnectionTest::Failed(message.into());
        assert_eq!(
            footer_status(None, None, Some(&failed)),
            Some((Status::Failed, message.into()))
        );
    }
}
