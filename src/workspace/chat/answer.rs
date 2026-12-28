//! A fenced SQL example is a copy target, never an editor or a Run action.

use super::*;
use gpui_component::ActiveTheme;

// Only a complete, standalone fence gets a Copy SQL action. Leave unfinished
// output and other languages verbatim, including any nested SQL examples.
fn next_sql(text: &str) -> Option<(&str, &str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    while let Some(line) = lines.next() {
        let start = offset;
        offset += line.len();
        let Some(language) = line.trim_end().strip_prefix("```") else {
            continue;
        };
        let body = offset;
        for line in lines.by_ref() {
            let end = offset;
            offset += line.len();
            if line.trim_end() == "```" {
                if language.trim().eq_ignore_ascii_case("sql") && end > body {
                    let code = &text[body..end];
                    let code = code
                        .strip_suffix("\r\n")
                        .or_else(|| code.strip_suffix('\n'))
                        .unwrap_or(code);
                    return Some((&text[..start], code, &text[offset..]));
                }
                break;
            }
        }
    }
    None
}

pub(super) fn render(
    mut entry: gpui::Div,
    index: usize,
    mut answer: &str,
    t: Theme,
    cx: &App,
) -> gpui::Div {
    // Bound the number of separate interactive elements a reply can create.
    for block in 0..16 {
        let Some((before, sql, rest)) = next_sql(answer) else {
            break;
        };
        if !before.trim().is_empty() {
            entry = entry.child(before.trim().to_owned());
        }
        let text = sql.to_owned();
        let mut body = div()
            .id(format!("chat-sql-{index}-{block}"))
            .min_w_0()
            .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
            .overflow_scroll()
            .font_family(fonts(cx).editor.clone())
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .whitespace_normal();
        if sql.len() <= 8192 && sql.lines().count() <= 128 {
            let lines = ui::code_lines_visible(
                sql,
                db::Syntax::Sql,
                &cx.theme().highlight_theme,
                forms::approval_marker(t),
            );
            body = body.children(lines.into_iter().map(|line| div().child(line)));
        } else {
            body = body.child(ui::visible(sql).display);
        }
        entry = entry.child(
            div()
                .min_w_0()
                .bg(t.data_glass())
                .rounded(px(layout::RADIUS_PANEL))
                .p(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pb(px(layout::SPACE_XS))
                        .text_color(t.text_muted)
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child("SQL")
                        .child(
                            icon_button(
                                format!("copy-chat-sql-{index}-{block}"),
                                icon::COPY,
                                Tone::Quiet,
                                Control::Inline,
                                t,
                            )
                            .debug_selector(move || format!("copy-chat-sql-{index}-{block}"))
                            .accessibility_label("Copy SQL")
                            .tooltip("Copy SQL")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
                            }),
                        ),
                )
                .child(body),
        );
        answer = rest;
    }
    entry.when(!answer.trim().is_empty(), |entry| {
        entry.child(answer.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_sql_blocks_are_copied_without_touching_the_statement() {
        let first =
            "Before\n```SQL\r\n  SELECT 'π```'; -- retain  \r\n```\r\nAfter\n```sql\nSELECT 2\n```";
        let (before, sql, rest) = next_sql(first).unwrap();
        assert_eq!(before, "Before\n");
        assert_eq!(sql, "  SELECT 'π```'; -- retain  ");
        assert_eq!(next_sql(rest), Some(("After\n", "SELECT 2", "")));
        for plain in [
            "```sql\nSELECT 1",
            "Use ```sql here",
            "```dbdelve-dashboard\n```sql\nSELECT 1\n```",
        ] {
            assert!(next_sql(plain).is_none());
        }
    }
}
