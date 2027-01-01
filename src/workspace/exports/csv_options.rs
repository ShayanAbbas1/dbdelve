//! The CSV Options dialog: how every CSV and TSV file is written from now on,
//! with the front result's first rows shown as the file would begin.

use gpui::SharedString;
use gpui_component::checkbox::Checkbox;

use super::*;
use crate::workspace::import_dialog::delimiter_name;

/// The delimiters offered by name; anything else is typed into Custom.
const PRESETS: [char; 4] = [',', ';', '\t', '|'];

// ponytail: five rows, cloned when the dialog opens, so every keystroke
// re-renders them through the writer on the frame thread for nothing
// measurable. A preview that scrolled the whole result would have to stream
// it off the frame thread instead.
const SAMPLE_ROWS: usize = 5;

const CUSTOM_DELIMITER_WIDTH: f32 = 44.0;

pub(crate) fn no_rows() -> &'static str {
    crate::i18n::t("csv_options.no_rows")
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DelimiterPick {
    Preset(char),
    Custom,
}

pub(crate) struct CsvOptionsDialog {
    pub(crate) delimiter: DelimiterPick,
    /// The Custom delimiter, as typed.
    pub(crate) delimiter_input: Entity<InputState>,
    /// Whether a NULL is written as the text typed rather than as nothing.
    pub(crate) null_custom: bool,
    pub(crate) null_input: Entity<InputState>,
    pub(crate) header: bool,
    pub(crate) quote: Quoting,
    pub(crate) line_end: LineEnd,
    /// The options the dialog opened on. Apply stores only what differs from
    /// them, over whatever another window has saved since.
    opened: Delimited,
    /// The front result's columns and first rows, taken as the dialog opened.
    sample: QueryResult,
    /// The sample as the options last written valid render it, shown while
    /// the ones typed since are not.
    last_preview: Option<String>,
}

/// What the preview box shows.
#[derive(Debug, PartialEq)]
pub(crate) struct Preview {
    /// The sample as the file would begin, a line per record; `None` when
    /// there is nothing to show.
    pub(crate) text: Option<String>,
    /// Whether it is the last valid rendering, kept while the options typed
    /// since are not valid.
    pub(crate) stale: bool,
}

impl CsvOptionsDialog {
    pub(crate) fn new(
        options: &Delimited,
        sample: QueryResult,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let mut dialog = Self {
            delimiter: DelimiterPick::Preset(','),
            delimiter_input: cx.new(|cx| InputState::new(window, cx)),
            null_custom: false,
            null_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::i18n::t("exports.csv_options.e_g_null_or_n"))
            }),
            header: true,
            quote: Quoting::default(),
            line_end: LineEnd::default(),
            opened: options.clone(),
            sample,
            last_preview: None,
        };
        dialog.show(options, window, cx);
        dialog.keep_preview(cx);
        dialog
    }

    /// Set every control to `options`.
    fn show(&mut self, options: &Delimited, window: &mut Window, cx: &mut App) {
        self.delimiter = match PRESETS.contains(&options.delimiter) {
            true => DelimiterPick::Preset(options.delimiter),
            false => DelimiterPick::Custom,
        };
        let custom = match self.delimiter {
            DelimiterPick::Custom => options.delimiter.to_string(),
            DelimiterPick::Preset(_) => String::new(),
        };
        self.delimiter_input
            .update(cx, |input, cx| input.set_value(custom, window, cx));
        self.null_custom = !options.null.is_empty();
        let null = options.null.clone();
        self.null_input
            .update(cx, |input, cx| input.set_value(null, window, cx));
        self.header = options.header;
        self.quote = options.quote;
        self.line_end = options.line_end;
    }

    /// The options as the controls hold them, or why Apply is disabled.
    pub(crate) fn draft(&self, cx: &App) -> Result<Delimited, &'static str> {
        let delimiter = match self.delimiter {
            DelimiterPick::Preset(delimiter) => delimiter,
            DelimiterPick::Custom => {
                let typed = self.delimiter_input.read(cx).value();
                let mut chars = typed.chars();
                match (chars.next(), chars.next()) {
                    (Some(delimiter), None) => delimiter,
                    _ => {
                        return Err(crate::i18n::t(
                            "exports.csv_options.type_exactly_one_character",
                        ));
                    }
                }
            }
        };
        let null = match self.null_custom {
            true => self.null_input.read(cx).value().to_string(),
            false => String::new(),
        };
        let draft = Delimited {
            delimiter,
            header: self.header,
            null,
            quote: self.quote,
            line_end: self.line_end,
        };
        draft.check()?;
        Ok(draft)
    }

    /// Remember the preview of the options as they stand, if they are valid.
    fn keep_preview(&mut self, cx: &App) {
        if let Ok(draft) = self.draft(cx) {
            self.last_preview = rendered(&self.sample, &draft);
        }
    }

    pub(crate) fn preview(&self, cx: &App) -> Preview {
        match self.draft(cx) {
            Ok(draft) => Preview {
                text: rendered(&self.sample, &draft),
                stale: false,
            },
            Err(_) => Preview {
                text: self.last_preview.clone(),
                stale: true,
            },
        }
    }
}

/// The first [`SAMPLE_ROWS`] rows of `result`, with its columns.
fn sample_of(result: &QueryResult) -> QueryResult {
    QueryResult {
        columns: result.columns.clone(),
        rows: result.rows.iter().take(SAMPLE_ROWS).cloned().collect(),
        cell_types: result
            .cell_types
            .iter()
            .take(SAMPLE_ROWS)
            .cloned()
            .collect(),
        ..QueryResult::default()
    }
}

/// `sample` as a file written with `options` begins, through the file's own
/// writer, a line per record with its tabs and line breaks drawn: `→` for a
/// tab, `↵` for LF, `␍` for CR, so CRLF ends a line in `␍↵`. One writer
/// writes the whole sample, as it would the file, and each record's bytes are
/// cut from its output as they land, so a line break inside a quoted value is
/// drawn inside its record's line rather than starting another, and what the
/// file quotes for its position (its first value) is quoted here alike.
/// `None` when no line would be written.
fn rendered(sample: &QueryResult, options: &Delimited) -> Option<String> {
    if sample.columns.is_empty() {
        return None;
    }
    let drawn = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .chars()
            .map(|c| match c {
                '\t' => '→',
                '\r' => '␍',
                '\n' => '↵',
                other => other,
            })
            .collect::<String>()
    };
    // A delimited file is spelled the same whatever the engine.
    let mut writer = ExportFormat::Csv
        .writer(
            Vec::new(),
            Engine::default(),
            &InsertTarget::default(),
            &sample.columns,
            // As the file's writer is made, before it is given the options.
            true,
        )
        .ok()?
        // As the file's writer does: a row it refuses is not drawn.
        .refusing_nul()
        .delimited(options.clone());
    let mut lines = Vec::new();
    // No rows yet: the header alone, where the options ask for one.
    writer.rows(&[], &[]).ok()?;
    let mut start = writer.get_ref().len();
    if start > 0 {
        lines.push(drawn(writer.get_ref()));
    }
    for (index, row) in sample.rows.iter().enumerate() {
        let cell_types = sample.cell_types.get(index..=index).unwrap_or_default();
        // The export stops at a value the format cannot hold, and so does
        // the preview of it.
        if writer.rows(std::slice::from_ref(row), cell_types).is_err() {
            break;
        }
        let out = writer.get_ref();
        lines.push(drawn(&out[start..]));
        start = out.len();
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `draft` over `saved`: each option the dialog changed from the ones it
/// `opened` on, and the saved one for each it left alone, so options another
/// window applied while the dialog was open are kept where this one did not
/// touch them. With nothing saved since, that is the draft.
fn merged(opened: &Delimited, draft: Delimited, saved: &Delimited) -> Delimited {
    Delimited {
        delimiter: match draft.delimiter == opened.delimiter {
            true => saved.delimiter,
            false => draft.delimiter,
        },
        header: match draft.header == opened.header {
            true => saved.header,
            false => draft.header,
        },
        null: match draft.null == opened.null {
            true => saved.null.clone(),
            false => draft.null,
        },
        quote: match draft.quote == opened.quote {
            true => saved.quote,
            false => draft.quote,
        },
        line_end: match draft.line_end == opened.line_end {
            true => saved.line_end,
            false => draft.line_end,
        },
    }
}

fn delimiter_label(pick: &DelimiterPick) -> SharedString {
    match pick {
        DelimiterPick::Preset(delimiter) => {
            let name = delimiter_name(*delimiter);
            let mut chars = name.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()).into(),
                None => name.into(),
            }
        }
        DelimiterPick::Custom => crate::i18n::t("row_limit.custom").into(),
    }
}

impl Workspace {
    /// The dialog over the options in force, previewing the result in front.
    pub(crate) fn open_csv_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sample = self
            .profile()
            .and_then(|profile| profile.session.active_results())
            .map(|results| sample_of(results.read(cx).delegate().result()))
            .unwrap_or_default();
        self.adopt_saved_csv_export();
        let dialog = CsvOptionsDialog::new(&self.settings.csv_export, sample, window, cx);
        // Enter in either field is Apply, as a form's default button is: the
        // dialog's ring passes over a form with fields of its own.
        for input in [&dialog.delimiter_input, &dialog.null_input] {
            cx.subscribe(input, |workspace, _, event: &InputEvent, cx| match event {
                InputEvent::Change => workspace.edit_csv_options(|_, _| {}, cx),
                InputEvent::PressEnter { .. } => workspace.apply_csv_options(cx),
                InputEvent::Focus | InputEvent::Blur => {}
            })
            .detach();
        }
        self.csv_options = Some(dialog);
        cx.notify();
    }

    /// Take on the CSV options `profiles.toml` holds now, which another
    /// window may have applied since this one read them, so the dialog opens
    /// on them and an export writes with what a restart would restore. Ones
    /// this window applied and no save has written yet stand, and a file that
    /// cannot be read leaves the ones in force.
    pub(crate) fn adopt_saved_csv_export(&mut self) {
        if self.csv_export_choice.is_some() {
            return;
        }
        let Some(saved) = store::peek_profiles(&self.plugins) else {
            return;
        };
        let stored = saved
            .settings
            .as_ref()
            .and_then(|settings| settings.csv_export.as_ref());
        self.settings.csv_export = read_csv_export(stored).0;
    }

    fn edit_csv_options(
        &mut self,
        edit: impl FnOnce(&mut CsvOptionsDialog, &mut App),
        cx: &mut Context<Self>,
    ) {
        if let Some(dialog) = &mut self.csv_options {
            edit(dialog, cx);
            dialog.keep_preview(cx);
            cx.notify();
        }
    }

    /// Store the options and close, when they are valid. Nothing is exported:
    /// the next Export to file writes with them. Options the file could not
    /// take are not put in force either: the dialog stays open with them,
    /// and the next export writes what the next launch would restore.
    ///
    /// What is stored is the draft over the options the file holds as it is
    /// written, read under the save's lock: another window may have applied
    /// its own since the dialog opened, and those stand wherever this one
    /// left an option alone. A mix that would write a file Import Rows cannot
    /// read back is refused, with the dialog left open.
    pub(crate) fn apply_csv_options(&mut self, cx: &mut Context<Self>) {
        let Some((opened, Ok(draft))) = self
            .csv_options
            .as_ref()
            .map(|dialog| (dialog.opened.clone(), dialog.draft(cx)))
        else {
            return;
        };
        // A session that saves nothing, to leave a profiles.toml it could not
        // take in whole as it is, answers every save as done: the options
        // would not outlive it, and so are not put in force.
        if self.store_unreadable {
            self.note(
                crate::i18n::t("exports.csv_options.the_csv_options_were_not_applied_this").into(),
                cx,
            );
            cx.notify();
            return;
        }
        // The options in force once the file's are taken on, which is what
        // stays in force if nothing is stored.
        let mut saved = None;
        let stored = self.remember_profiles_after(
            |workspace, _| {
                let held = saved.insert(workspace.settings.csv_export.clone());
                let options = merged(&opened, draft, held);
                options.check().map_err(|_| {
                    crate::i18n::t("exports.csv_options.the_csv_options_were_not_applied_they")
                        .to_string()
                })?;
                workspace.csv_export_choice = Some(options.clone());
                workspace.settings.csv_export = options;
                Ok(())
            },
            cx,
        );
        match stored {
            Ok(()) => self.csv_options = None,
            Err(message) => {
                self.csv_export_choice = None;
                if let Some(saved) = saved {
                    self.settings.csv_export = saved;
                }
                self.note(message, cx);
            }
        }
        cx.notify();
    }

    /// Close without storing, keeping the options in force.
    pub(crate) fn close_csv_options(&mut self, cx: &mut Context<Self>) -> bool {
        let closed = self.csv_options.take().is_some();
        if closed {
            cx.notify();
        }
        closed
    }

    pub(crate) fn render_csv_options(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = popup_theme(cx);
        let open = self.csv_options.as_ref()?;
        let draft = open.draft(cx);
        let preview = open.preview(cx);
        let code = fonts(cx).editor.clone();
        let muted = |text: &'static str| {
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(text)
        };

        let custom_delimiter = open.delimiter == DelimiterPick::Custom;
        let delimiter = div()
            .flex()
            .gap(px(layout::SPACE_XS))
            .child(div().flex_1().min_w_0().child(Self::dropdown(
                "csv-options-delimiter",
                open.delimiter,
                vec![
                    PRESETS.map(DelimiterPick::Preset).to_vec(),
                    vec![DelimiterPick::Custom],
                ],
                delimiter_label,
                |_| None,
                |workspace, pick, _, cx| {
                    workspace.edit_csv_options(|dialog, _| dialog.delimiter = pick, cx);
                },
                cx,
            )))
            .children(custom_delimiter.then(|| {
                div()
                    .w(px(CUSTOM_DELIMITER_WIDTH))
                    .child(Input::new(&open.delimiter_input).w_full())
            }));
        let null = div()
            .flex()
            .gap(px(layout::SPACE_XS))
            .child(div().flex_1().min_w_0().child(Self::dropdown(
                "csv-options-null",
                open.null_custom,
                vec![vec![false, true]],
                |custom| match custom {
                    false => crate::i18n::t("exports.csv_options.empty_field").into(),
                    true => crate::i18n::t("exports.csv_options.custom_text").into(),
                },
                |_| None,
                |workspace, custom, _, cx| {
                    workspace.edit_csv_options(|dialog, _| dialog.null_custom = custom, cx);
                },
                cx,
            )))
            .children(open.null_custom.then(|| {
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&open.null_input).w_full())
            }));
        let quote = Self::dropdown(
            "csv-options-quote",
            open.quote,
            vec![vec![Quoting::AsNeeded, Quoting::All]],
            |quote| match quote {
                Quoting::AsNeeded => crate::i18n::t("exports.csv_options.as_needed").into(),
                Quoting::All => crate::i18n::t("exports.csv_options.all_fields").into(),
            },
            |_| None,
            |workspace, quote, _, cx| {
                workspace.edit_csv_options(|dialog, _| dialog.quote = quote, cx);
            },
            cx,
        );
        let line_end = Self::dropdown(
            "csv-options-line-end",
            open.line_end,
            vec![vec![LineEnd::Lf, LineEnd::CrLf]],
            |line_end| match line_end {
                LineEnd::Lf => crate::i18n::t("exports.csv_options.lf_macos_linux").into(),
                LineEnd::CrLf => crate::i18n::t("exports.csv_options.crlf_windows").into(),
            },
            |_| None,
            |workspace, line_end, _, cx| {
                workspace.edit_csv_options(|dialog, _| dialog.line_end = line_end, cx);
            },
            cx,
        );
        let header = Checkbox::new("csv-options-header")
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .font_weight(FontWeight::MEDIUM)
            .label(crate::i18n::t("exports.csv_options.include_column_names"))
            .checked(open.header)
            .on_click(cx.listener(|workspace, on: &bool, _, cx| {
                let on = *on;
                workspace.edit_csv_options(|dialog, _| dialog.header = on, cx);
            }));
        let pair = |left: AnyElement, right: AnyElement| {
            div()
                .flex()
                .gap(px(layout::SPACE_MD))
                .child(div().flex_1().min_w_0().child(left))
                .child(div().flex_1().min_w_0().child(right))
        };
        let lines: Vec<String> = match &preview.text {
            Some(text) => text.lines().map(str::to_string).collect(),
            None => vec![no_rows().to_string()],
        };
        let valid = draft.is_ok();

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
                        .debug_selector(|| "csv-options-dialog".into())
                        // Three buttons and a preview line do not fit the
                        // standard card.
                        .w(px(layout::EXPORT_CHOICE_DIALOG_WIDTH))
                        .child(section_label(
                            t,
                            crate::i18n::t("exports.csv_options.csv_options"),
                        ))
                        .child(pair(
                            self.labelled_field(
                                crate::i18n::t("exports.csv_options.delimiter"),
                                delimiter,
                                cx,
                            )
                            .into_any_element(),
                            self.labelled_field(
                                crate::i18n::t("exports.csv_options.null_values"),
                                null,
                                cx,
                            )
                            .into_any_element(),
                        ))
                        .child(pair(
                            self.labelled_field(
                                crate::i18n::t("exports.csv_options.quoting"),
                                quote,
                                cx,
                            )
                            .into_any_element(),
                            self.labelled_field(
                                crate::i18n::t("exports.csv_options.line_endings"),
                                line_end,
                                cx,
                            )
                            .into_any_element(),
                        ))
                        .child(header)
                        .children(draft.err().map(|reason| muted(reason).text_color(t.danger)))
                        .child(
                            self.labelled_field(
                                match preview.stale {
                                    true => {
                                        crate::i18n::t("exports.csv_options.preview_out_of_date")
                                    }
                                    false => crate::i18n::t("exports.csv_options.preview"),
                                },
                                div()
                                    .id("csv-options-preview")
                                    .max_h(px(layout::DIALOG_TEXT_MAX_HEIGHT))
                                    .overflow_scroll()
                                    .p(px(layout::SPACE_SM))
                                    .rounded(px(layout::RADIUS_CONTROL))
                                    .bg(t.surface)
                                    .font_family(code)
                                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                                    .text_color(match preview.stale || preview.text.is_none() {
                                        true => t.text_muted,
                                        false => t.text,
                                    })
                                    .children(
                                        lines
                                            .into_iter()
                                            .map(|line| div().whitespace_nowrap().child(line)),
                                    ),
                                cx,
                            ),
                        )
                        .child(muted(crate::i18n::t(
                            "exports.csv_options.applies_to_csv_and_tsv_files_tsv",
                        )))
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .gap(px(layout::SPACE_SM))
                                .child(
                                    button(
                                        "csv-options-reset",
                                        crate::i18n::t("exports.csv_options.reset_to_defaults"),
                                        Tone::Quiet,
                                        Control::Standard,
                                        t,
                                    )
                                    .on_click(cx.listener(
                                        |workspace, _, window, cx| {
                                            // Shown, not stored: Apply stores.
                                            workspace.edit_csv_options(
                                                |dialog, cx| {
                                                    dialog.show(&Delimited::default(), window, cx)
                                                },
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(layout::SPACE_SM))
                                        .child(
                                            button(
                                                "csv-options-cancel",
                                                crate::i18n::t("menu.cancel"),
                                                Tone::Quiet,
                                                Control::Standard,
                                                t,
                                            )
                                            .on_click(
                                                cx.listener(|workspace, _, _, cx| {
                                                    workspace.close_csv_options(cx);
                                                }),
                                            ),
                                        )
                                        // Quiet while disabled, as Export is
                                        // in the schema export.
                                        .child(
                                            button(
                                                "csv-options-apply",
                                                crate::i18n::t("chat.history.apply"),
                                                if valid { Tone::Primary } else { Tone::Quiet },
                                                Control::Standard,
                                                t,
                                            )
                                            .disabled(!valid)
                                            .on_click(
                                                cx.listener(|workspace, _, _, cx| {
                                                    workspace.apply_csv_options(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use gpui::{TestAppContext, VisualTestContext};
    use gpui_component::Root;

    use super::*;
    use crate::{keybindings, store, theme};

    fn result(rows: &[&[Option<&str>]]) -> QueryResult {
        QueryResult {
            columns: ["id", "note"]
                .map(|name| Column {
                    name: name.into(),
                    data_type: None,
                })
                .to_vec(),
            rows: rows
                .iter()
                .map(|cells| Row::new(cells.iter().copied()).unwrap())
                .collect(),
            ..QueryResult::default()
        }
    }

    #[test]
    fn the_preview_draws_tabs_and_line_ends_a_line_per_record() {
        let sample = result(&[&[Some("1"), Some("two\nlines")], &[Some("2"), None]]);
        assert_eq!(
            rendered(&sample, &Delimited::default()).as_deref(),
            Some("id,note↵\n1,\"two↵lines\"↵\n2,↵")
        );
        let tabbed = Delimited {
            delimiter: '\t',
            null: "NULL".into(),
            line_end: LineEnd::CrLf,
            ..Delimited::default()
        };
        assert_eq!(
            rendered(&sample, &tabbed).as_deref(),
            Some("id→note␍↵\n1→\"two↵lines\"␍↵\n2→NULL␍↵")
        );
    }

    #[test]
    fn with_no_rows_the_preview_is_the_header_and_with_no_columns_nothing() {
        assert_eq!(
            rendered(&QueryResult::default(), &Delimited::default()),
            None
        );
        let empty = result(&[]);
        assert_eq!(
            rendered(&empty, &Delimited::default()).as_deref(),
            Some("id,note↵")
        );
        let headless = Delimited {
            header: false,
            ..Delimited::default()
        };
        assert_eq!(rendered(&empty, &headless), None);
    }

    /// The preview is the file's first bytes: only a headerless file's first
    /// value is quoted for a leading U+FEFF, as the export quotes it.
    #[test]
    fn the_preview_quotes_a_byte_order_mark_only_where_the_file_does() {
        let sample = result(&[
            &[Some("\u{feff}1"), Some("a")],
            &[Some("\u{feff}2"), Some("b")],
        ]);
        assert_eq!(
            rendered(&sample, &Delimited::default()).as_deref(),
            Some("id,note↵\n\u{feff}1,a↵\n\u{feff}2,b↵")
        );
        let headless = Delimited {
            header: false,
            ..Delimited::default()
        };
        assert_eq!(
            rendered(&sample, &headless).as_deref(),
            Some("\"\u{feff}1\",a↵\n\u{feff}2,b↵")
        );
        // A column name there, under options of the user's own: the header is
        // where the file starts.
        let mut named = sample.clone();
        named.columns[0].name = "\u{feff}id".into();
        let semicolons = Delimited {
            delimiter: ';',
            ..Delimited::default()
        };
        assert_eq!(
            rendered(&named, &semicolons).as_deref(),
            Some("\"\u{feff}id\";note↵\n\u{feff}1;a↵\n\u{feff}2;b↵")
        );
        assert_eq!(
            rendered(&named, &Delimited::default()).as_deref(),
            Some("\u{feff}id,note↵\n\u{feff}1,a↵\n\u{feff}2,b↵")
        );
    }

    /// The file's writer refuses a NUL, which CSV cannot hold, and the export
    /// fails there: the preview stops with it rather than drawing the row.
    #[test]
    fn the_preview_stops_at_a_row_the_export_refuses() {
        let sample = result(&[
            &[Some("1"), Some("a")],
            &[Some("2"), Some("x\0y")],
            &[Some("3"), Some("c")],
        ]);
        assert_eq!(
            rendered(&sample, &Delimited::default()).as_deref(),
            Some("id,note↵\n1,a↵")
        );
    }

    #[test]
    fn the_preview_samples_only_the_first_five_rows() {
        let rows: Vec<[Option<&str>; 2]> = (0..7).map(|_| [Some("1"), Some("x")]).collect();
        let rows: Vec<&[Option<&str>]> = rows.iter().map(|row| &row[..]).collect();
        let sample = sample_of(&result(&rows));
        let text = rendered(&sample, &Delimited::default()).unwrap();
        // The header and five records.
        assert_eq!(text.lines().count(), 1 + SAMPLE_ROWS);
    }

    #[test]
    fn a_draft_is_merged_over_the_saved_options_field_by_field() {
        let opened = Delimited::default();
        let draft = Delimited {
            header: false,
            null: "NULL".into(),
            ..Delimited::default()
        };
        // Nothing saved since the dialog opened: the draft whole.
        assert_eq!(merged(&opened, draft.clone(), &opened), draft);
        // Saved since: theirs where the dialog left an option alone, and the
        // dialog's where both changed it.
        let saved = Delimited {
            delimiter: ';',
            header: true,
            null: "\\N".into(),
            quote: Quoting::All,
            line_end: LineEnd::CrLf,
        };
        assert_eq!(
            merged(&opened, draft, &saved),
            Delimited {
                delimiter: ';',
                header: false,
                null: "NULL".into(),
                quote: Quoting::All,
                line_end: LineEnd::CrLf,
            }
        );
        // Nothing changed in the dialog: what is saved stands.
        assert_eq!(merged(&opened, opened.clone(), &saved), saved);
    }

    fn set(input: &Entity<InputState>, text: &str, window: &mut Window, cx: &mut App) {
        let text = text.to_string();
        input.update(cx, |input, cx| input.set_value(text, window, cx));
    }

    #[gpui::test]
    fn a_draft_is_refused_with_the_reason_until_it_is_valid(cx: &mut TestAppContext) {
        cx.add_empty_window().update(|window, cx| {
            let mut dialog =
                CsvOptionsDialog::new(&Delimited::default(), QueryResult::default(), window, cx);
            assert_eq!(dialog.draft(cx), Ok(Delimited::default()));

            dialog.delimiter = DelimiterPick::Custom;
            assert_eq!(dialog.draft(cx), Err("Type exactly one character."));
            set(&dialog.delimiter_input, "ab", window, cx);
            assert_eq!(dialog.draft(cx), Err("Type exactly one character."));
            set(&dialog.delimiter_input, "\"", window, cx);
            assert_eq!(
                dialog.draft(cx),
                Err("The delimiter cannot be a double quote.")
            );
            set(&dialog.delimiter_input, "^", window, cx);
            assert_eq!(dialog.draft(cx).map(|draft| draft.delimiter), Ok('^'));

            dialog.null_custom = true;
            set(&dialog.null_input, "a^b", window, cx);
            assert_eq!(
                dialog.draft(cx),
                Err("The NULL text cannot contain the delimiter.")
            );
            set(&dialog.null_input, "NULL", window, cx);
            assert_eq!(
                dialog.draft(cx),
                Ok(Delimited {
                    delimiter: '^',
                    null: "NULL".into(),
                    ..Delimited::default()
                })
            );
            // Back to an empty field, whatever the text still holds.
            dialog.null_custom = false;
            assert_eq!(dialog.draft(cx).map(|draft| draft.null), Ok(String::new()));
        });
    }

    #[gpui::test]
    fn the_dialog_opens_on_the_options_in_force_and_resets_to_the_defaults(
        cx: &mut TestAppContext,
    ) {
        cx.add_empty_window().update(|window, cx| {
            let options = Delimited {
                delimiter: '^',
                header: false,
                null: "NULL".into(),
                quote: Quoting::All,
                line_end: LineEnd::CrLf,
            };
            let mut dialog = CsvOptionsDialog::new(&options, QueryResult::default(), window, cx);
            assert_eq!(dialog.delimiter, DelimiterPick::Custom);
            assert_eq!(dialog.draft(cx), Ok(options));
            dialog.show(&Delimited::default(), window, cx);
            assert_eq!(dialog.delimiter, DelimiterPick::Preset(','));
            assert_eq!(dialog.draft(cx), Ok(Delimited::default()));
        });
    }

    #[gpui::test]
    fn an_invalid_draft_keeps_the_last_valid_preview_marked_stale(cx: &mut TestAppContext) {
        cx.add_empty_window().update(|window, cx| {
            let sample = result(&[&[Some("1"), None]]);
            let mut dialog = CsvOptionsDialog::new(&Delimited::default(), sample, window, cx);
            dialog.delimiter = DelimiterPick::Preset(';');
            dialog.keep_preview(cx);
            let valid = Preview {
                text: Some("id;note↵\n1;↵".into()),
                stale: false,
            };
            assert_eq!(dialog.preview(cx), valid);

            dialog.delimiter = DelimiterPick::Custom;
            dialog.keep_preview(cx);
            assert_eq!(
                dialog.preview(cx),
                Preview {
                    stale: true,
                    ..valid
                }
            );

            set(&dialog.delimiter_input, "|", window, cx);
            dialog.keep_preview(cx);
            assert_eq!(
                dialog.preview(cx),
                Preview {
                    text: Some("id|note↵\n1|↵".into()),
                    stale: false,
                }
            );
        });
    }

    /// A `PG*` connection from the environment, as CI's live-test job sets,
    /// opens in front of the welcome surface these tests drive.
    fn environment_connection() -> bool {
        ["PGHOST", "PGPORT", "PGDATABASE", "PGUSER"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
    }

    /// The window as `main` opens it, on a profiles.toml with no connection.
    fn launch(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
        let directory = store::dbdelve_directory().unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("profiles.toml"),
            "[settings]\ncheck_for_updates = false\n",
        )
        .unwrap();
        cx.update(|cx| {
            cx.text_system()
                .add_fonts(
                    guic_gpui_assets::BUNDLED_FONTS
                        .iter()
                        .map(|font| Cow::Borrowed(*font))
                        .collect(),
                )
                .unwrap();
            gpui_component::init(cx);
            cx.set_global(Fonts::default());
            let theme = theme::starting_theme(theme::Appearance::of_system(cx.window_appearance()));
            theme.apply_to_components(cx);
            cx.set_global(theme);
            cx.bind_keys(keybindings::build_bindings(&Default::default()));
        });
        let mut workspace = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let entity = cx.new(|cx| Workspace::new(Vec::new(), Vec::new(), window, cx));
            workspace = Some(entity.clone());
            Root::new(entity, window, cx)
        });
        (workspace.unwrap(), cx)
    }

    fn quit(workspace: Entity<Workspace>, cx: &mut VisualTestContext) {
        drop(workspace);
        cx.cx.update(|cx| cx.shutdown());
        cx.cx.run_until_parked();
    }

    fn saved() -> String {
        std::fs::read_to_string(store::dbdelve_directory().unwrap().join("profiles.toml")).unwrap()
    }

    #[gpui::test]
    fn apply_stores_the_options_and_cancel_keeps_the_ones_in_force(cx: &mut TestAppContext) {
        if environment_connection() {
            return;
        }
        store::tests::with_home(|| {
            let (workspace, cx) = launch(cx);
            let open = |workspace: &Entity<Workspace>, cx: &mut VisualTestContext| {
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.open_csv_options(window, cx);
                });
                cx.run_until_parked();
            };

            open(&workspace, cx);
            workspace.update(cx, |workspace, cx| {
                assert!(workspace.render_csv_options(cx).is_some());
                workspace.edit_csv_options(
                    |dialog, _| dialog.delimiter = DelimiterPick::Preset(';'),
                    cx,
                );
                workspace.apply_csv_options(cx);
                assert!(workspace.csv_options.is_none());
                assert_eq!(
                    workspace.settings.csv_export,
                    Delimited {
                        delimiter: ';',
                        ..Delimited::default()
                    }
                );
            });
            assert!(saved().contains("[settings.csv_export]"), "{}", saved());

            // Invalid, Apply does nothing; Cancel then keeps what was applied.
            open(&workspace, cx);
            workspace.update(cx, |workspace, cx| {
                workspace
                    .edit_csv_options(|dialog, _| dialog.delimiter = DelimiterPick::Custom, cx);
                workspace.apply_csv_options(cx);
                assert!(workspace.csv_options.is_some());
                workspace.edit_csv_options(|dialog, _| dialog.quote = Quoting::All, cx);
                assert!(workspace.close_csv_options(cx));
                assert!(workspace.csv_options.is_none());
                assert_eq!(workspace.settings.csv_export.delimiter, ';');
                assert_eq!(workspace.settings.csv_export.quote, Quoting::AsNeeded);
            });

            // Enter applies and Escape cancels from the keyboard the dialog
            // takes as it goes up.
            open(&workspace, cx);
            workspace.update(cx, |workspace, cx| {
                workspace.edit_csv_options(|dialog, _| dialog.quote = Quoting::All, cx);
            });
            cx.simulate_keystrokes("escape");
            workspace.read_with(cx, |workspace, _| {
                assert!(workspace.csv_options.is_none());
                assert_eq!(workspace.settings.csv_export.quote, Quoting::AsNeeded);
            });
            open(&workspace, cx);
            workspace.update(cx, |workspace, cx| {
                workspace.edit_csv_options(|dialog, _| dialog.quote = Quoting::All, cx);
            });
            cx.simulate_keystrokes("enter");
            workspace.read_with(cx, |workspace, _| {
                assert!(workspace.csv_options.is_none());
                assert_eq!(workspace.settings.csv_export.quote, Quoting::All);
            });
            quit(workspace, cx);
        });
    }

    /// A save over a file that could not be read writes nothing, so Apply
    /// puts nothing in force over it and says why, with the dialog left open.
    #[gpui::test]
    fn apply_over_an_unreadable_file_keeps_the_dialog_and_the_options(cx: &mut TestAppContext) {
        if environment_connection() {
            return;
        }
        store::tests::with_home(|| {
            let (workspace, cx) = launch(cx);
            let before = saved();
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.store_unreadable = true;
                workspace.open_csv_options(window, cx);
            });
            workspace.update(cx, |workspace, cx| {
                workspace.edit_csv_options(|dialog, _| dialog.header = false, cx);
                workspace.apply_csv_options(cx);
                assert!(workspace.csv_options.is_some());
                assert_eq!(workspace.settings.csv_export, Delimited::default());
                assert_eq!(workspace.csv_export_choice, None);
                assert!(
                    workspace.welcome_notice.as_deref().is_some_and(
                        |notice| notice.starts_with("The CSV options were not applied")
                    )
                );
            });
            assert_eq!(saved(), before);
            quit(workspace, cx);
        });
    }
}
