//! Markdown is presentation only. The turn owns the original message for
//! copying, retries and the separate dashboard and chart proposal checks.

use super::*;
use gpui::{HighlightStyle, StyleRefinement, rems};
use gpui_base::text::{
    MarkdownExtensions, MarkdownNode, MarkdownParseContext, TextView, TextViewStyle,
    markdown_ast::Node,
};
use gpui_component::{clipboard::Clipboard, highlighter::Language, scroll::ScrollableElement};

struct Example {
    label: String,
    language: &'static str,
    complete: bool,
}

fn language(tag: &str, body: &str) -> (String, &'static str) {
    let tag = tag.to_ascii_lowercase();
    let (label, grammar) = match tag.as_str() {
        "sql" => ("SQL", Language::Sql),
        "postgres" | "postgresql" | "pgsql" => ("PostgreSQL", Language::Sql),
        "mysql" => ("MySQL", Language::Sql),
        "sqlite" => ("SQLite", Language::Sql),
        "json" | "jsonc" => ("JSON", Language::Json),
        "js" | "javascript" => ("JavaScript", Language::JavaScript),
        "mongo" | "mongosh" | "mongodb" => ("MongoDB", Language::JavaScript),
        "bash" | "sh" | "shell" | "zsh" => ("Shell", Language::Bash),
        "redis" | "redis-cli" => ("Redis", Language::Bash),
        "luau" => return ("Luau".into(), ui::luau_grammar()),
        "lua" => return ("Lua".into(), ui::luau_grammar()),
        "dbdelve-dashboard" => {
            let layout = body
                .strip_prefix("result_id:")
                .and_then(|s| s.split_once('\n'))
                .map_or(body, |(_, layout)| layout);
            return (
                crate::i18n::t("chat.answer.dashboard").into(),
                ui::dashboard_grammar(layout.chars()),
            );
        }
        "dbdelve-chart" => (crate::i18n::t("session.chart"), Language::Json),
        "py" | "python" => ("Python", Language::from_str("python")),
        "text" | "plaintext" | "plain" => (crate::i18n::t("export.format.text"), Language::Plain),
        _ if !tag.is_empty()
            && tag.len() <= 32
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_+-#.".contains(&b)) =>
        {
            return (tag, Language::Plain.name());
        }
        _ => (crate::i18n::t("chat.answer.code"), Language::Plain),
    };
    (label.into(), grammar.name())
}

// CommonMark also produces a Code node at the end of a partial stream.
// Only offer Copy once the matching closing fence has arrived.
fn closed(source: &str, body: &str) -> bool {
    let Some((before, last)) = source.rsplit_once('\n') else {
        return false;
    };
    let Some(delimiter @ ('`' | '~')) = source.chars().next() else {
        return false;
    };
    let width = before.chars().take_while(|c| *c == delimiter).count();
    let last = last.trim_start_matches([' ', '\t', '>']).trim_end();
    // A fence-like line can be part of the code (extra indentation,
    // for example). In that case the parser includes it in the body.
    width >= 3
        && last.len() >= width
        && last.chars().all(|c| c == delimiter)
        && before.split('\n').count() == body.split('\n').count() + 1
}

fn example(node: &Node, context: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
    let Node::Code(code) = node else {
        return None;
    };
    let source = context.node_source(node)?;
    let (label, language) = language(code.lang.as_deref().unwrap_or_default(), &code.value);
    let example = Example {
        label,
        language,
        complete: !code.value.is_empty() && closed(source, &code.value),
    };
    Some(
        MarkdownNode::new("example", example)
            .text(code.value.clone())
            .markdown(source.to_owned()),
    )
}

fn code_block(id: &str, node: &MarkdownNode, cx: &App) -> gpui::Div {
    let example = node.data::<Example>().unwrap();
    let start = node.source_range().unwrap().start;
    let t = *theme(cx);
    let text = node.as_text();
    let body = forms::agent_code(text, example.language, cx)
        // Keep the last line above the scrollbar, even for a single long query.
        .pb(px(layout::SPACE_MD))
        .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
        .overflow_scrollbar()
        .id(format!("{id}-code-{start}"));
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(Control::Inline.height()))
        .mb(px(layout::SPACE_SM))
        .text_color(t.text_muted)
        .text_size(px(layout::chrome(layout::TEXT_SM)))
        .font_weight(FontWeight::MEDIUM)
        .child(div().min_w_0().truncate().child(example.label.clone()))
        .when(example.complete, |row| {
            let snippet = node.clone();
            let selector = format!("copy-{id}-{start}");
            let label = if example.language == Language::Sql.name() {
                crate::i18n::t("chat.answer.copy_sql")
            } else {
                crate::i18n::t("chat.answer.copy_code")
            };
            row.child(
                div()
                    .flex_shrink_0()
                    .debug_selector({
                        let selector = selector.clone();
                        move || selector.clone()
                    })
                    .child(
                        Clipboard::new(selector)
                            .value_fn(move |_, _| snippet.as_text().to_owned().into())
                            .tooltip(label)
                            .accessibility_label(label),
                    ),
            )
        });
    div()
        .min_w_0()
        .w_full()
        .bg(t.data_glass())
        .border_1()
        .border_color(t.border)
        .rounded(px(layout::RADIUS_PANEL))
        .px(px(layout::SPACE_MD))
        .pt(px(layout::SPACE_SM))
        .child(header)
        .child(body)
}

fn extensions(id: String) -> MarkdownExtensions {
    MarkdownExtensions::default()
        .block_parser(example)
        .block_renderer("example", move |node, _, cx| code_block(&id, node, cx))
}

fn style(t: Theme, cx: &App) -> TextViewStyle {
    let mut table = StyleRefinement::default().rounded(px(layout::RADIUS_CONTROL));
    table.overflow.x = Some(gpui::Overflow::Scroll);
    TextViewStyle::from_theme(&gpui_base::Theme::global(cx))
        .with_table(table)
        .with_foreground(t.text.into())
        .with_muted_foreground(t.text_muted.into())
        .with_link(t.accent.into())
        .with_border(t.border.into())
        .with_paragraph_gap(rems(0.55))
        .with_heading(|level| {
            let size = if level <= 2 {
                layout::TEXT_LG
            } else {
                layout::TEXT_MD
            };
            StyleRefinement::default()
                .text_size(px(layout::chrome(size)))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .with_inline_code(HighlightStyle {
            background_color: Some(t.element_active.into()),
            color: Some(t.text.into()),
            ..Default::default()
        })
        .with_table_head(
            StyleRefinement::default()
                .bg(t.element_active)
                .text_color(t.text),
        )
        .with_table_cell(
            StyleRefinement::default()
                .px(px(layout::SPACE_SM))
                .py(px(layout::SPACE_XS)),
        )
}

// Keep pathological amounts of Markdown from mounting an unbounded number
// of interactive elements. Preserve the rest as literal text.
fn rich_prefix(text: &str) -> (&str, &str) {
    let mut fences = 0;
    let mut bytes = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim_start_matches([' ', '\t', '>']);
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fences += 1;
        }
        if fences > 32 || i >= 1024 || line.len() - trimmed.len() > 128 {
            break;
        }
        bytes += line.len();
    }
    text.split_at(bytes)
}

fn web_url(url: &str) -> Option<url::Url> {
    let url = url::Url::parse(url).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

pub(super) fn render(id: String, text: &str, t: Theme, cx: &App) -> gpui::Div {
    let (rich, rest) = rich_prefix(text);
    div()
        .min_w_0()
        .whitespace_normal()
        .when(!rich.trim().is_empty(), |el| {
            el.child(
                TextView::markdown(id.clone(), rich.to_owned())
                    .style(style(t, cx))
                    .markdown_extensions(extensions(id))
                    // Messages can contain query data. Never fetch embedded
                    // resources or pass file and application URLs to the OS.
                    .image_source(|_| {
                        gpui::ImageSource::Custom(Arc::new(|_, _| {
                            Some(Err(gpui::ImageCacheError::Asset(
                                crate::i18n::t("chat.answer.image_not_loaded").into(),
                            )))
                        }))
                    })
                    .on_link_click(|url, _, _, cx| {
                        if let Some(url) = web_url(url) {
                            cx.open_url(url.as_str());
                        }
                    })
                    .min_w_0()
                    .w_full(),
            )
        })
        .when(!rest.is_empty(), |el| el.child(ui::visible(rest).display))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_base::text::editor_host::{BlockNode, parse_markdown};

    fn parse(text: &str) -> Vec<BlockNode> {
        parse_markdown(text, Arc::new(extensions("test".into()))).unwrap()
    }

    #[test]
    fn reply_formats_prose_and_keeps_fenced_examples_in_order() {
        let blocks = parse(
            "## Revenue\n\n**Group** by `month`.\n\n- Paid\n- Pending\n\n\
             ```SQL\r\n  SELECT 'π```'; -- retain  \r\nSELECT 2;\r\n```\r\n\
             After\n~~~json\n{\"c\":\"*unchanged*\"}\n~~~",
        );
        let [
            BlockNode::Heading { level: 2, .. },
            BlockNode::Paragraph(text),
            BlockNode::List { children, .. },
            BlockNode::Custom { node: sql, .. },
            BlockNode::Paragraph(_),
            BlockNode::Custom { node: json, .. },
        ] = blocks.as_slice()
        else {
            panic!("lost Markdown structure: {blocks:?}")
        };
        let mut marks = text.children().iter().flat_map(|n| n.mark_runs());
        assert!(marks.clone().any(|(_, m)| m.bold));
        assert!(marks.any(|(_, m)| m.code));
        assert_eq!(children.len(), 2);
        assert!(sql.data::<Example>().unwrap().complete);
        assert_eq!(sql.data::<Example>().unwrap().language, "sql");
        assert_eq!(sql.as_text(), "  SELECT 'π```'; -- retain  \r\nSELECT 2;");
        assert!(json.data::<Example>().unwrap().complete);
        assert_eq!(json.data::<Example>().unwrap().language, "json");
        assert_eq!(json.as_text(), r#"{"c":"*unchanged*"}"#);
    }

    #[test]
    fn luau_and_dashboard_fences_pick_the_layout_grammar_without_changing_the_source() {
        for (tag, body, grammar) in [
            ("Luau", "local total: number = 42", "luau"),
            ("lua", "-- example\nreturn true", "luau"),
            ("dbdelve-dashboard", "  return dashboard {}", "luau"),
            ("dbdelve-dashboard", "  { \"cards\": [] }", "json"),
            ("dbdelve-dashboard", "result_id: abc\n  {}", "json"),
        ] {
            let blocks = parse(&format!("```{tag}\n{body}\n```"));
            let [BlockNode::Custom { node, .. }] = blocks.as_slice() else {
                panic!("missing code block for {tag}")
            };
            assert_eq!(node.data::<Example>().unwrap().language, grammar);
            assert_eq!(node.as_text(), body);
        }
    }

    #[test]
    fn only_a_finished_fence_offers_copy() {
        for (text, copy) in [
            ("```sql\nSELECT 1", false),
            ("```sql\nSELECT 1\n", false),
            ("```sql\nSELECT 1\n    ```", false),
            ("````sql\nSELECT 1\n```", false),
            ("````sql\nSELECT 1\n```\n````", true),
            ("```\nno label\n```", true),
            ("~~~c++\n  return 0;\n~~~~", true),
        ] {
            let blocks = parse(text);
            let [BlockNode::Custom { node, .. }] = blocks.as_slice() else {
                panic!("expected one code example")
            };
            assert_eq!(node.data::<Example>().unwrap().complete, copy, "{text}");
        }
        assert!(matches!(
            parse("Use ```sql here").as_slice(),
            [BlockNode::Paragraph(_)]
        ));
        let nested = parse("```dbdelve-dashboard\n```sql\nSELECT 1\n```");
        assert!(
            matches!(&nested[..], [BlockNode::Custom { node, .. }] if node.data::<Example>().unwrap().language != "sql")
        );
    }

    #[test]
    fn large_replies_keep_the_literal_remainder_and_links_stay_on_the_web() {
        let block = "```js\nπ\n```\n";
        let message = block.repeat(17);
        let (rich, rest) = rich_prefix(&message);
        assert_eq!(rich, block.repeat(16));
        assert_eq!(rest, block);
        assert!(web_url("https://sqlite.org/docs.html").is_some());
        for url in [
            "file:///tmp/private",
            "data:text/html,test",
            "dbdelve://open",
            "https://someone@host/",
        ] {
            assert!(web_url(url).is_none());
        }
    }
}
