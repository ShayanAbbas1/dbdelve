use crate::{
    Workspace,
    db::{
        Target,
        structure_sql::{Change, Invalid, Table},
    },
    explorer::ObjectKind,
    i18n::t,
    session::{ObjectTab, StructureState},
    theme::{fonts, theme},
    ui::{Control, Tone, button},
    views::copy_to_clipboard,
};
use gpui::{
    App, AppContext, ClipboardItem, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, Window, div, px,
};
use gpui_component::{
    Disableable, WindowExt,
    button::Button,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu, PopupMenuItem},
};

pub(crate) fn edit_button(
    profile: &str,
    tab: &ObjectTab,
    target: Target,
    state: &StructureState,
    cx: &mut Context<Workspace>,
) -> Option<Button> {
    let (Some(ObjectKind::Relation(kind)), StructureState::Loaded(_)) = (tab.kind, state) else {
        return None;
    };
    if !target.drafts_structure(kind) {
        return None;
    }
    let id = tab.id;
    let profile = profile.to_owned();
    Some(
        button(
            "edit-structure",
            t("structure_editor.title"),
            Tone::Quiet,
            Control::Compact,
            *theme(cx),
        )
        .debug_selector(|| "edit-structure".into())
        .on_click(cx.listener(move |workspace, _, window, cx| {
            let Some(tab) = workspace
                .profiles
                .iter()
                .find(|p| p.id == profile)
                .and_then(|p| p.session.objects.iter().find(|tab| tab.id == id))
            else {
                return;
            };
            if let crate::session::ObjectBody::Structure {
                structure: StructureState::Loaded(data),
                ..
            } = &tab.body
            {
                open(Table::new(&tab.schema, &tab.name, data), window, cx);
            }
        })),
    )
}

pub(crate) fn open(table: Table, window: &mut Window, cx: &mut App) {
    let draft = cx.new(|cx| Draft {
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        table,
        rows: vec![],
        copied: false,
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(t("structure_editor.title"))
            .width(px(850.))
            .overlay_closable(false)
            .on_ok(|_, _, _| false)
            .child(draft.clone())
    });
}

struct Draft {
    focus: FocusHandle,
    scroll: ScrollHandle,
    table: Table,
    rows: Vec<Row>,
    copied: bool,
}

struct Row {
    op: Change,
    selected: String,
    name: Option<Entity<InputState>>,
    value: Option<Entity<InputState>>,
    reference: Option<Entity<InputState>>,
}

impl Row {
    fn picker(&self, ix: usize, table: &Table, cx: &Context<Draft>) -> impl IntoElement + use<> {
        let theme = *theme(cx);
        let table = table.clone();
        let op = self.op;
        let draft = cx.weak_entity();
        let label = if self.selected.is_empty() {
            self.op.prompt().to_owned()
        } else {
            self.selected.clone()
        };
        button(("column", ix), label, Tone::Quiet, Control::Standard, theme).dropdown_menu(
            move |menu, _, _| {
                table
                    .choices(op)
                    .into_iter()
                    .fold(menu.scrollable(true), |menu, name| {
                        let draft = draft.clone();
                        let name = name.to_owned();
                        menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, _, cx| {
                            let _ = draft.update(cx, |draft, cx| {
                                draft.rows[ix].selected.clone_from(&name);
                                draft.copied = false;
                                cx.notify();
                            });
                        }))
                    })
            },
        )
    }
}

impl Change {
    fn prompt(self) -> &'static str {
        match self {
            Self::DropIndex => t("structure_editor.choose_index"),
            Self::DropUnique | Self::DropForeign => t("structure_editor.choose_constraint"),
            _ => t("structure_editor.column"),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Add => t("structure_editor.add"),
            Self::Rename => t("structure_editor.rename"),
            Self::Type => t("structure_editor.type"),
            Self::SetNotNull => t("structure_editor.not_null"),
            Self::DropNotNull => t("structure_editor.nullable"),
            Self::SetDefault => t("structure_editor.default"),
            Self::DropDefault => t("structure_editor.drop_default"),
            Self::Index => t("structure_editor.index"),
            Self::DropIndex => t("structure_editor.dropindex"),
            Self::Unique => t("structure_editor.unique"),
            Self::DropUnique => t("structure_editor.dropunique"),
            Self::Foreign => t("structure_editor.foreign"),
            Self::DropForeign => t("structure_editor.dropforeign"),
            Self::Drop => t("structure_editor.drop"),
        }
    }
}

impl Draft {
    fn add(&mut self, op: Change, window: &mut Window, cx: &mut Context<Self>) {
        let mut field = |hint: &'static str| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            cx.subscribe(&input, |draft, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    draft.copied = false;
                    cx.notify();
                }
            })
            .detach();
            input
        };
        self.copied = false;
        self.rows.push(Row {
            op,
            selected: String::new(),
            name: match op {
                Change::Add => Some(field(t("structure_editor.name"))),
                Change::Index => Some(field(t("structure_editor.index_name"))),
                Change::Unique | Change::Foreign => {
                    Some(field(t("structure_editor.constraint_name")))
                }
                _ => None,
            },
            reference: (op == Change::Foreign).then(|| field(t("structure_editor.references"))),
            value: match op {
                Change::Add | Change::Type => Some(field(t("structure_editor.data_type"))),
                Change::Index | Change::Unique | Change::Foreign => {
                    Some(field(t("structure_editor.columns")))
                }
                Change::Rename => Some(field(t("structure_editor.new_name"))),
                Change::SetDefault => Some(field(t("structure_editor.expression"))),
                _ => None,
            },
        });
        self.scroll.scroll_to_bottom();
        cx.notify();
    }
}

impl Render for Draft {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *theme(cx);
        let draft = cx.weak_entity();
        let add = button(
            "add-change",
            t("structure_editor.change"),
            Tone::Quiet,
            Control::Standard,
            theme,
        )
        .debug_selector(|| "add-change".into())
        .dropdown_menu(move |menu, _, _| {
            [
                Change::Add,
                Change::Rename,
                Change::Type,
                Change::SetNotNull,
                Change::DropNotNull,
                Change::SetDefault,
                Change::DropDefault,
                Change::Drop,
                Change::Index,
                Change::DropIndex,
                Change::Unique,
                Change::DropUnique,
                Change::Foreign,
                Change::DropForeign,
            ]
            .into_iter()
            .fold(menu.scrollable(true), |menu, op| {
                let draft = draft.clone();
                menu.item(
                    PopupMenuItem::new(op.label()).on_click(move |_, window, cx| {
                        let _ = draft.update(cx, |draft, cx| draft.add(op, window, cx));
                    }),
                )
            })
        });
        let mut table = self.table.clone();
        let mut statements = vec![];
        let mut rows = div()
            .id("changes")
            .track_scroll(&self.scroll)
            .max_h(px(230.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2();
        for (ix, row) in self.rows.iter().enumerate() {
            let mut line = div()
                .flex()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .child(div().w(px(176.)).child(row.op.label()));
            let name = if let Some(input) = &row.name {
                line = line.child(
                    div()
                        .debug_selector(|| format!("structure-name-{ix}"))
                        .flex_1()
                        .child(Input::new(input)),
                );
                input.read(cx).value().to_string()
            } else {
                line = line.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .child(row.picker(ix, &table, cx)),
                );
                row.selected.clone()
            };
            let value = if let Some(input) = &row.value {
                line = line.child(
                    div()
                        .debug_selector(|| format!("structure-value-{ix}"))
                        .flex_1()
                        .child(Input::new(input)),
                );
                input.read(cx).value().to_string()
            } else {
                String::new()
            };
            let reference = if let Some(input) = &row.reference {
                line = line.child(
                    div()
                        .debug_selector(|| format!("structure-reference-{ix}"))
                        .flex_1()
                        .child(Input::new(input)),
                );
                input.read(cx).value().to_string()
            } else {
                String::new()
            };
            line = line.child(
                button(
                    ("remove", ix),
                    t("palette.verb.remove"),
                    Tone::Quiet,
                    Control::Compact,
                    theme,
                )
                .on_click(cx.listener(move |draft, _, window, cx| {
                    draft.focus.focus(window, cx);
                    draft.rows.remove(ix);
                    draft.copied = false;
                    cx.notify();
                })),
            );
            rows = rows.child(line);
            match row.op.statement(&mut table, &name, &value, &reference) {
                Ok(sql) => statements.push(sql),
                Err(error) => {
                    rows = rows.child(div().text_sm().text_color(theme.danger).child(match error {
                        Invalid::Columns => t("structure_editor.invalid_columns"),
                        Invalid::Object => row.op.prompt(),
                        Invalid::ObjectName => t("structure_editor.invalid_object"),
                        Invalid::Reference => t("structure_editor.invalid_reference"),
                        Invalid::Name => t("structure_editor.invalid_name"),
                        Invalid::Column => t("structure_editor.column"),
                        Invalid::Type => t("structure_editor.invalid_type"),
                        Invalid::Default => t("structure_editor.invalid_default"),
                    }))
                }
            }
        }
        let ready = !statements.is_empty() && statements.len() == self.rows.len();
        let script = statements.join("\n");
        div()
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .font_family(fonts(cx).grid.clone())
                    .child(self.table.qualified.clone()),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.text_muted)
                    .child(t("structure_editor.hint")),
            )
            .child(rows)
            .child(div().flex().child(add))
            .child(
                div()
                    .id("sql-preview")
                    .overflow_y_scroll()
                    .h(px(150.))
                    .p_2()
                    .bg(theme.element_active)
                    .font_family(fonts(cx).grid.clone())
                    .text_sm()
                    .child(script.clone()),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .opacity(if ready { 1. } else { 0.45 })
                    .child(
                        button(
                            "copy-structure",
                            if self.copied {
                                t("structure_editor.copied")
                            } else {
                                t("structure_editor.copy")
                            },
                            Tone::Primary,
                            Control::Standard,
                            theme,
                        )
                        .debug_selector(|| "copy-structure".into())
                        .disabled(!ready)
                        .on_click(cx.listener(move |draft, _, _, cx| {
                            if ready {
                                copy_to_clipboard(ClipboardItem::new_string(script.clone()), cx);
                                draft.copied = true;
                                cx.notify();
                            }
                        })),
                    ),
            )
    }
}
