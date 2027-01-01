//! The titlebar's searchable pickers. Only the input and keyboard position
//! outlive a render, so a catalog refresh keeps the filter and shows new rows.

use super::*;
use gpui::{UniformListScrollHandle, uniform_list};
use gpui_component::{Sizable, button::Button, input::Input, popover::Popover};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Crumb {
    Project,
    Connection,
    Database,
    Schema,
}

pub(crate) struct CrumbPicker {
    kind: Crumb,
    profile: String,
    input: Entity<InputState>,
    fuzzy: std::cell::RefCell<Fuzzy>,
    selected: usize,
    scroll: UniformListScrollHandle,
    _events: Subscription,
}

impl Crumb {
    pub(crate) fn picker(
        self,
        button: Button,
        w: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Popover {
        let placeholder = match self {
            Self::Project => crate::i18n::t("palette.crumb.search_projects"),
            Self::Connection => crate::i18n::t("palette.crumb.search_connections"),
            Self::Database => crate::i18n::t("palette.crumb.search_databases"),
            Self::Schema => crate::i18n::t("palette.crumb.search_schemas"),
        };
        let active = w
            .crumb_picker
            .as_ref()
            .filter(|p| p.kind == self && p.current(w));
        Popover::new(placeholder)
            .trigger(button)
            .anchor(gpui::Anchor::TopLeft)
            .open(active.is_some())
            .on_open_change(cx.listener(move |w, open: &bool, window, cx| {
                if *open {
                    let Some(profile) = w.profile() else { return };
                    let id = profile.id.clone();
                    let fetch = self == Self::Database && profile.databases.names.is_empty();
                    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                    let events =
                        cx.subscribe_in(&input, window, |w, _, event, window, cx| match event {
                            InputEvent::Change => {
                                let Some(picker) = &mut w.crumb_picker else {
                                    return;
                                };
                                picker.selected = 0;
                                picker.scroll.scroll_to_item(0, ScrollStrategy::Top);
                                cx.notify();
                            }
                            InputEvent::PressEnter { .. } => {
                                if let Some(picker) = &w.crumb_picker
                                    && let Some(item) = picker.selected_item(w, cx)
                                {
                                    CrumbPicker::choose(w, item.command, window, cx);
                                }
                            }
                            _ => {}
                        });
                    input.focus_handle(cx).focus(window, cx);
                    w.crumb_picker = Some(CrumbPicker {
                        kind: self,
                        profile: id,
                        input,
                        fuzzy: Default::default(),
                        selected: 0,
                        scroll: UniformListScrollHandle::new(),
                        _events: events,
                    });
                    if fetch {
                        self.refresh(w, window, cx);
                    }
                } else if w.crumb_picker.as_ref().is_some_and(|p| p.kind == self) {
                    w.crumb_picker = None;
                }
                cx.notify();
            }))
            .when_some(active, |popover, picker| {
                popover.child(picker.render(w, cx))
            })
    }

    fn refresh(self, w: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        match self {
            Self::Database => w.request_databases(false, window, cx),
            Self::Schema => w.refresh_schema(cx),
            Self::Connection | Self::Project => {}
        }
    }
}

impl CrumbPicker {
    fn current(&self, w: &Workspace) -> bool {
        w.profile().is_some_and(|p| p.id == self.profile) && w.pending_import.is_none()
    }

    fn items(&self, w: &Workspace, query: &Query) -> Vec<Item> {
        let (Some(index), Some(profile)) = (w.active, w.profile()) else {
            return vec![];
        };
        let items = match self.kind {
            Crumb::Project => {
                let mut items = Vec::new();
                let group = w.current_group();
                let mut current = None;
                for (at, project) in w.projects.iter().enumerate() {
                    let active = group == Some(project.name.as_str());
                    let member = if active {
                        current = Some(at);
                        Some(index)
                    } else {
                        project
                            .connections
                            .iter()
                            .find_map(|id| w.profiles.iter().position(|p| &p.id == id))
                    };
                    let command = member.map_or_else(
                        || Command::NewConnectionIn(Some(project.name.clone())),
                        Command::SwitchProfile,
                    );
                    items.push(
                        Item::new(project.name.clone(), icon::PROJECT, command).hint(if active {
                            crate::i18n::t("palette.language.current")
                        } else {
                            ""
                        }),
                    );
                }
                if let Some(at) = current {
                    items.extend([
                        Item::new(
                            crate::i18n::t("palette.crumb.new_connection"),
                            icon::PLUS,
                            Command::NewConnection,
                        ),
                        Item::new(
                            crate::i18n::t("palette.crumb.rename_project"),
                            icon::RENAME,
                            Command::NameProject(Some(at)),
                        ),
                        Item::new(
                            crate::i18n::t("palette.crumb.delete_project"),
                            icon::DELETE,
                            Command::Confirm(Target::Project(at)),
                        ),
                    ]);
                }
                items
            }
            Crumb::Connection => {
                let mut items = w
                    .current_group_members()
                    .into_iter()
                    .map(|i| {
                        let member = &w.profiles[i];
                        Item::new(
                            member.name.clone(),
                            member.config.target().logo(),
                            Command::SwitchProfile(i),
                        )
                        .hint(if i == index { "current" } else { "" })
                    })
                    .collect::<Vec<_>>();
                items.push(Item::new(
                    crate::i18n::t("palette.crumb.edit_connection"),
                    icon::RENAME,
                    Command::EditConnection(index),
                ));
                items.push(Item::new(
                    crate::i18n::t("palette.crumb.new_connection"),
                    icon::PLUS,
                    Command::NewConnection,
                ));
                items
            }
            Crumb::Database => database_items(profile),
            Crumb::Schema => schema_items(profile, SchemaPick::Activate),
        };
        if query.is_empty() {
            return items;
        }
        self.fuzzy
            .borrow_mut()
            .rank(query, items, |item| &item.label, |_| &[])
            .into_iter()
            .map(|(item, _)| item)
            .collect()
    }

    fn choose(
        w: &mut Workspace,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if w.crumb_picker.take().is_some_and(|p| p.current(w)) {
            w.refocus_front();
            w.run_command(command, window, cx);
        }
        cx.notify();
    }

    // A refresh can shorten the list between keystrokes.
    fn selection(&self, count: usize) -> usize {
        self.selected.min(count.saturating_sub(1))
    }

    fn selected_item(&self, w: &Workspace, cx: &App) -> Option<Item> {
        let query = Query::new(&self.input.read(cx).value());
        let items = self.items(w, &query);
        let selected = self.selection(items.len());
        items.into_iter().nth(selected)
    }

    fn step(w: &mut Workspace, count: usize, delta: isize, cx: &mut Context<Workspace>) {
        if let Some(picker) = &mut w.crumb_picker
            && count > 0
        {
            picker.selected =
                (picker.selection(count) as isize + delta).rem_euclid(count as isize) as usize;
            picker
                .scroll
                .scroll_to_item(picker.selected, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn render(&self, w: &Workspace, cx: &mut Context<Workspace>) -> impl IntoElement + use<> {
        let t = popup_theme(cx);
        let query = Query::new(&self.input.read(cx).value());
        let items = self.items(w, &query);
        let count = items.len();
        let kind = self.kind;
        let height = px(Control::Standard.height());
        let selected = self.selection(count);
        let field = div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(row_icon(t, icon::SEARCH))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.input).small().appearance(false)),
            )
            .when(matches!(kind, Crumb::Database | Crumb::Schema), |bar| {
                let label = if kind == Crumb::Database {
                    crate::i18n::t("palette.crumb.refresh_databases")
                } else {
                    crate::i18n::t("sidebar.refresh")
                };
                bar.child(
                    icon_button(
                        "crumb-refresh",
                        icon::REFRESH,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .debug_selector(|| "crumb-refresh".into())
                    .accessibility_label(label)
                    .tooltip(label)
                    .on_click(cx.listener(move |w, _, window, cx| {
                        if let Some(picker) = &w.crumb_picker {
                            picker.input.focus_handle(cx).focus(window, cx);
                            kind.refresh(w, window, cx);
                        }
                    })),
                )
            });
        div()
            .key_context("Palette")
            .flex()
            .flex_col()
            .w(px(layout::chrome(layout::SIDEBAR_DEFAULT_WIDTH)))
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text)
            .on_action(cx.listener(move |w, _: &PaletteNext, _, cx| Self::step(w, count, 1, cx)))
            .on_action(
                cx.listener(move |w, _: &PalettePrevious, _, cx| Self::step(w, count, -1, cx)),
            )
            .child(field)
            .child(div().my(px(layout::SPACE_XS)).h(px(1.)).bg(t.border))
            .when(count == 0, |list| {
                let message = match (kind, w.profile()) {
                    (Crumb::Connection | Crumb::Project, _) => {
                        crate::i18n::t("palette.crumb.no_matches")
                    }
                    (_, Some(profile)) if profile.connection().is_none() => {
                        crate::i18n::t("palette.crumb.connection_not_open")
                    }
                    (Crumb::Schema, Some(profile))
                        if matches!(profile.catalog, CatalogState::Loading) =>
                    {
                        crate::i18n::t("palette.crumb.loading_schemas")
                    }
                    _ if !self.input.read(cx).value().trim().is_empty() => {
                        crate::i18n::t("palette.crumb.no_matches")
                    }
                    (Crumb::Database, _) => crate::i18n::t("palette.crumb.no_databases_listed"),
                    (Crumb::Schema, _) => crate::i18n::t("palette.crumb.no_schemas_listed"),
                };
                list.child(div().text_color(t.text_muted).child(message))
            })
            .when(count > 0, |list| {
                list.child(
                    uniform_list(
                        "crumb-results",
                        count,
                        cx.processor(move |w, range: Range<usize>, _, cx| {
                            let Some(picker) = &w.crumb_picker else {
                                return Vec::new();
                            };
                            let mut fuzzy = picker.fuzzy.borrow_mut();
                            range
                                .map(|i| {
                                    let item = &items[i];
                                    let ranges = fuzzy.highlights(&query, &item.label);
                                    Self::row(i, item, &ranges, i == selected, t, cx)
                                })
                                .collect()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .h(height * count.min(8) as f32),
                )
            })
    }

    fn row(
        i: usize,
        item: &Item,
        ranges: &[Range<usize>],
        selected: bool,
        t: Theme,
        cx: &mut Context<Workspace>,
    ) -> impl IntoElement + use<> {
        let label = item.label.clone();
        let command = item.command.clone();
        let current = matches!(item.hint.as_ref(), "current" | "active");
        div()
            .id(("crumb-choice", i))
            .role(gpui::Role::ListBoxOption)
            .aria_label(item.label.clone())
            .aria_selected(current)
            .debug_selector(move || format!("crumb-choice-{label}"))
            .w_full()
            .h(px(Control::Standard.height()))
            .px(px(layout::SPACE_SM))
            .rounded(px(layout::RADIUS_CONTROL))
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .cursor_pointer()
            .when(selected, |row| row.bg(t.element_hover))
            .hover(|row| row.bg(t.element_hover))
            .child(row_icon_tinted(
                t,
                item.icon,
                (item.icon == icon::DELETE).then_some(ConnectionColor::Red),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(highlighted(item.label.clone(), ranges, t)),
            )
            .when(current, |row| row.child(row_icon(t, icon::CHECK)))
            .on_click(
                cx.listener(move |w, _, window, cx| Self::choose(w, command.clone(), window, cx)),
            )
    }
}
