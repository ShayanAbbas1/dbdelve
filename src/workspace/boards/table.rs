//! Paging stays local to one dataset, even when reads differ in size.
use super::*;

pub(super) enum Axis {
    Row,
    Column,
}

pub(super) fn caption(axis: Axis, page: std::ops::Range<usize>, total: usize) -> String {
    let total = group_thousands(total as u64);
    let first = group_thousands((page.start + 1) as u64);
    let key = match (axis, page.len()) {
        (Axis::Row, 0) => return crate::i18n::t("boards.table.empty_rows").into(),
        (Axis::Column, 0) => return crate::i18n::t("boards.table.empty_columns").into(),
        (Axis::Row, 1) => "boards.table.one_row",
        (Axis::Column, 1) => "boards.table.one_column",
        (Axis::Row, _) => "boards.table.rows_range",
        (Axis::Column, _) => "boards.table.columns_range",
    };
    crate::i18n::tf(
        key,
        &[
            ("first", &first),
            ("last", &group_thousands(page.end as u64)),
            ("total", &total),
        ],
    )
}

impl Projection {
    // Bound the number of mounted cells even for a 512-column result.
    // A new page gets its own scroll context, starting at its first column.
    pub(super) fn column_range(&self) -> std::ops::Range<usize> {
        let start = self.column_page * TABLE_COLUMNS;
        start..(start + TABLE_COLUMNS).min(self.data.columns.len())
    }

    pub(super) fn table(
        &self,
        dataset: usize,
        input: Option<&Rc<()>>,
        id: usize,
        t: Theme,
        cx: &Context<Workspace>,
    ) -> gpui::Div {
        let data = &self.data;
        let columns = self.column_range();
        let mut body = div()
            .id(format!("board-table-{id}-{}", self.column_page))
            .overflow_x_scroll()
            .w_full();
        let start = self.page * PAGE;
        let end = (start + PAGE).min(self.rows.len());
        for index in std::iter::once(None).chain(self.rows[start..end].iter().copied().map(Some)) {
            let mut row = div()
                .flex()
                .items_center()
                .min_w(px(140. * columns.len() as f32))
                .h(px(layout::chrome(30.)))
                .when(index.is_none(), |d| {
                    d.bg(t.panel_glass())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text_muted)
                })
                .when(index.is_some(), |d| {
                    d.border_b_1()
                        .border_color(t.border)
                        .hover(|d| d.bg(t.element_hover))
                });
            for j in columns.clone() {
                let text = match index {
                    None => data.columns[j].name.as_str(),
                    Some(i) => data.rows[i].get(j).unwrap_or("NULL"),
                };
                row = row.child(
                    line(short(text))
                        .flex_1()
                        .px(px(8.))
                        .when(index.is_none(), |header| {
                            header.debug_selector(move || format!("board-column-{id}-{j}"))
                        }),
                );
            }
            body = body.child(row);
        }
        let mut footer = strip().flex_wrap();
        if data.columns.len() > TABLE_COLUMNS {
            footer = footer.child(
                line(caption(Axis::Column, columns.clone(), data.columns.len()))
                    .text_color(t.text_muted),
            );
            for (name, path, tip, disabled, page) in [
                (
                    "prev-columns",
                    icon::CHEVRON_LEFT,
                    crate::i18n::t("boards.table.previous_columns"),
                    columns.start == 0,
                    self.column_page.saturating_sub(1),
                ),
                (
                    "next-columns",
                    icon::CHEVRON_RIGHT,
                    crate::i18n::t("boards.table.next_columns"),
                    columns.end == data.columns.len(),
                    self.column_page + 1,
                ),
            ] {
                let generation = input.cloned();
                footer = footer.child(
                    icon_button((name, id), path, Tone::Quiet, Control::Compact, t)
                        .debug_selector(move || format!("board-{name}-{id}"))
                        .tooltip(tip)
                        .accessibility_label(tip)
                        .disabled(disabled || input.is_none())
                        .on_click(cx.listener(move |w, _, window, cx| {
                            if generation
                                .as_ref()
                                .is_some_and(|g| w.accepts_board_input(g))
                            {
                                w.board_action(Action::Columns(dataset, page), window, cx);
                            }
                        })),
                );
            }
        }
        div().flex().flex_col().gap(px(8.)).child(body).child(
            footer
                .child(div().flex_1())
                .child(
                    line(caption(Axis::Row, start..end, self.rows.len())).text_color(t.text_muted),
                )
                .child(
                    icon_button(
                        ("prev", id),
                        icon::CHEVRON_LEFT,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(crate::i18n::t("boards.table.previous_rows"))
                    .disabled(start == 0 || input.is_none())
                    .on_click(cx.listener({
                        let generation = input.cloned();
                        let page = self.page.saturating_sub(1);
                        move |w, _, window, cx| {
                            if generation
                                .as_ref()
                                .is_some_and(|g| w.accepts_board_input(g))
                            {
                                w.board_action(Action::Rows(dataset, page), window, cx);
                            }
                        }
                    })),
                )
                .child(
                    icon_button(
                        ("next", id),
                        icon::CHEVRON_RIGHT,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(crate::i18n::t("boards.table.next_rows"))
                    .disabled(end >= self.rows.len() || input.is_none())
                    .on_click(cx.listener({
                        let generation = input.cloned();
                        let page = self.page + 1;
                        move |w, _, window, cx| {
                            if generation
                                .as_ref()
                                .is_some_and(|g| w.accepts_board_input(g))
                            {
                                w.board_action(Action::Rows(dataset, page), window, cx);
                            }
                        }
                    })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Axis, caption};

    #[test]
    fn dashboard_pager_names_single_items_and_empty_results() {
        assert_eq!(caption(Axis::Row, 0..0, 0), "0 rows");
        assert_eq!(caption(Axis::Row, 0..1, 1), "Row 1 of 1");
        assert_eq!(caption(Axis::Column, 12..13, 13), "Column 13 of 13");
        assert_eq!(caption(Axis::Row, 6..12, 123_457), "Rows 7–12 of 123,457");
    }
}
