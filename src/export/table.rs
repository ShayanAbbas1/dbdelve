//! The three text tables an export writes: Markdown, and the Unicode and
//! ASCII boxes. The clipboard builds one whole, padded, and refuses past
//! [`COPIED_ROWS_TEXT_LIMIT`]; a file streams Markdown unpadded and spools the
//! boxes through a temporary file, so neither holds the result.

use std::fmt::{self, Write};

use unicode_width::UnicodeWidthStr;

use super::{COPIED_ROWS_TEXT_LIMIT, ExportFormat};
use crate::db::{Column, Engine, MISSING, Row};

impl ExportFormat {
    /// Whether each column is numeric, which aligns it right.
    pub(super) fn numeric_columns(engine: Engine, columns: &[Column]) -> Vec<bool> {
        columns
            .iter()
            .map(|column| {
                column
                    .data_type
                    .as_deref()
                    .is_some_and(|kind| engine.is_numeric_type(kind))
            })
            .collect()
    }

    /// Measure escaped display widths before padding, so Unicode cells align
    /// without truncating values. Engine type metadata determines numeric alignment.
    pub(super) fn table(
        self,
        engine: Engine,
        columns: &[Column],
        rows: &[Row],
        cell_types: &[Vec<&str>],
    ) -> Result<String, fmt::Error> {
        if columns.is_empty() {
            return Ok(String::new());
        }
        let numeric = Self::numeric_columns(engine, columns);
        let mut widths = Vec::with_capacity(columns.len());
        for (ix, column) in columns.iter().enumerate() {
            let header = self.cell(&column.name)?;
            let minimum = if self == Self::Markdown {
                if numeric[ix] { 4 } else { 3 }
            } else {
                0
            };
            widths.push(UnicodeWidthStr::width(header.as_str()).max(minimum));
        }
        // Every escaped cell lands in the output whole, so their sum is a floor
        // on its size: past the limit, the rest of the result is not worth
        // escaping only to be refused.
        let mut floor = 0usize;
        for row_ix in 0..rows.len() {
            for (col_ix, width) in widths.iter_mut().enumerate() {
                let cell = self.cell(shown(rows, cell_types, row_ix, col_ix))?;
                floor += cell.len();
                if floor > COPIED_ROWS_TEXT_LIMIT {
                    return Err(fmt::Error);
                }
                *width = (*width).max(UnicodeWidthStr::width(cell.as_str()));
            }
        }

        let mut out = TableText::default();
        if self != Self::Markdown {
            self.border(&mut out, &widths, false, false)?;
            out.write_char('\n')?;
        }
        self.line(
            &mut out,
            &widths,
            &numeric,
            true,
            columns.iter().map(|c| c.name.as_str()),
        )?;
        out.write_char('\n')?;
        if self == Self::Markdown {
            out.write_char('|')?;
            for (width, numeric) in widths.iter().zip(&numeric) {
                out.write_char(' ')?;
                out.repeat('-', width - usize::from(*numeric))?;
                if *numeric {
                    out.write_char(':')?;
                }
                out.write_str(" |")?;
            }
        } else {
            self.border(&mut out, &widths, true, false)?;
        }
        for row_ix in 0..rows.len() {
            out.write_char('\n')?;
            self.line(
                &mut out,
                &widths,
                &numeric,
                false,
                (0..widths.len()).map(|col_ix| shown(rows, cell_types, row_ix, col_ix)),
            )?;
        }
        if self != Self::Markdown {
            out.write_char('\n')?;
            self.border(&mut out, &widths, false, true)?;
        }
        Ok(out.text)
    }

    /// Write one padded row of raw values.
    fn line<'a>(
        self,
        out: &mut TableText,
        widths: &[usize],
        numeric: &[bool],
        header: bool,
        cells: impl Iterator<Item = &'a str>,
    ) -> fmt::Result {
        let escaped = cells
            .map(|value| self.cell(value))
            .collect::<Result<Vec<_>, _>>()?;
        self.escaped_line(
            out,
            widths,
            numeric,
            header,
            escaped.iter().map(String::as_str),
        )
    }

    /// Write one padded row of cells that are already escaped, keeping headers
    /// left-aligned even in numeric columns.
    pub(super) fn escaped_line<'a>(
        self,
        out: &mut TableText,
        widths: &[usize],
        numeric: &[bool],
        header: bool,
        cells: impl Iterator<Item = &'a str>,
    ) -> fmt::Result {
        let edge = if self == Self::UnicodeTable {
            '│'
        } else {
            '|'
        };
        out.write_char(edge)?;
        for ((cell, width), numeric) in cells.zip(widths).zip(numeric) {
            let padding = width - UnicodeWidthStr::width(cell).min(*width);
            out.write_char(' ')?;
            if *numeric && !header {
                out.repeat(' ', padding)?;
            }
            out.write_str(cell)?;
            if !numeric || header {
                out.repeat(' ', padding)?;
            }
            out.write_char(' ')?;
            out.write_char(edge)?;
        }
        Ok(())
    }

    /// One row of an unpadded Markdown table, of cells already escaped.
    pub(super) fn unpadded_line<'a>(cells: impl Iterator<Item = &'a str>) -> String {
        let mut line = String::from("|");
        for cell in cells {
            line.push(' ');
            line.push_str(cell);
            line.push_str(" |");
        }
        line
    }

    /// The rule under an unpadded Markdown table's header.
    pub(super) fn unpadded_rule(numeric: &[bool]) -> String {
        let mut line = String::from("|");
        for numeric in numeric {
            line.push_str(if *numeric { " ---: |" } else { " --- |" });
        }
        line
    }

    pub(super) fn border(
        self,
        out: &mut TableText,
        widths: &[usize],
        middle: bool,
        bottom: bool,
    ) -> fmt::Result {
        let (left, join, right, rule) = match self {
            Self::UnicodeTable if middle => ('├', '┼', '┤', '─'),
            Self::UnicodeTable if bottom => ('└', '┴', '┘', '─'),
            Self::UnicodeTable => ('┌', '┬', '┐', '─'),
            _ => ('+', '+', '+', '-'),
        };
        out.write_char(left)?;
        for (ix, width) in widths.iter().enumerate() {
            out.repeat(rule, width + 2)?;
            out.write_char(if ix + 1 == widths.len() { right } else { join })?;
        }
        Ok(())
    }

    /// Escape markup and controls so each value stays in one physical table row.
    /// Normalize CRLF as one break and distinguish literal backslashes from escapes.
    pub(super) fn cell(self, value: &str) -> Result<String, fmt::Error> {
        self.cell_within(value, COPIED_ROWS_TEXT_LIMIT)
    }

    /// [`Self::cell`] under a limit of `limit` bytes: a file has none.
    pub(super) fn cell_within(self, value: &str, limit: usize) -> Result<String, fmt::Error> {
        let markdown = self == Self::Markdown;
        let mut out = TableText::within(limit);
        let mut chars = value.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' | '\n' => {
                    if ch == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.write_str(if markdown { "<br>" } else { "\\n" })?;
                }
                '\t' => out.write_str(if markdown { "\\\\t" } else { "\\t" })?,
                '\\' => out.write_str("\\\\")?,
                '&' if markdown => out.write_str("&amp;")?,
                '<' if markdown => out.write_str("&lt;")?,
                '>' if markdown => out.write_str("&gt;")?,
                '|' | '`' | '*' | '_' | '[' | ']' | '~' if markdown => {
                    out.write_char('\\')?;
                    out.write_char(ch)?;
                }
                ch if ch.is_control()
                    || matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
                {
                    if markdown {
                        out.write_char('\\')?;
                    }
                    write!(out, "\\u{{{:x}}}", ch as u32)?;
                }
                ch => out.write_char(ch)?,
            }
        }
        Ok(out.text)
    }
}

/// A document's absent field shows blank, as the grid paints it, rather than
/// as a NULL it does not hold.
pub(super) fn shown<'a>(
    rows: &'a [Row],
    cell_types: &[Vec<&str>],
    row_ix: usize,
    col_ix: usize,
) -> &'a str {
    if cell_types.get(row_ix).and_then(|types| types.get(col_ix)) == Some(&MISSING) {
        return "";
    }
    rows[row_ix].get(col_ix).unwrap_or("NULL")
}

/// Text that refuses to grow past a limit: the clipboard's, for a copy that
/// carries the rows beside it, or none at all for a file.
pub(super) struct TableText {
    pub(super) text: String,
    limit: usize,
}

impl Default for TableText {
    fn default() -> Self {
        Self::within(COPIED_ROWS_TEXT_LIMIT)
    }
}

impl TableText {
    pub(super) fn within(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
        }
    }

    pub(super) fn unbounded() -> Self {
        Self::within(usize::MAX)
    }

    /// Reject padding that would exceed the UTF-8 byte limit before allocating it.
    pub(super) fn repeat(&mut self, ch: char, count: usize) -> fmt::Result {
        if count > (self.limit - self.text.len()) / ch.len_utf8() {
            return Err(fmt::Error);
        }
        self.text.extend(std::iter::repeat_n(ch, count));
        Ok(())
    }
}

impl Write for TableText {
    /// Append text only when the complete slice fits, leaving output intact on error.
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > self.limit - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Column, QueryResult, rows};
    use crate::export::InsertTarget;

    trait Clip {
        fn render_clip(self, engine: Engine, result: &QueryResult) -> Result<String, String>;
    }

    impl Clip for ExportFormat {
        fn render_clip(self, engine: Engine, result: &QueryResult) -> Result<String, String> {
            self.render(engine, &InsertTarget::default(), result)
        }
    }

    const TABLES: [ExportFormat; 3] = [
        ExportFormat::Markdown,
        ExportFormat::UnicodeTable,
        ExportFormat::AsciiTable,
    ];

    fn sample() -> QueryResult {
        QueryResult {
            columns: vec![
                Column {
                    name: "n".into(),
                    data_type: Some("numeric".into()),
                },
                Column {
                    name: "text".into(),
                    data_type: Some("text".into()),
                },
            ],
            rows: rows(vec![
                vec![Some("-1.5".into()), Some("00123".into())],
                vec![None, Some(String::new())],
                vec![Some("7".into()), Some("NULL".into())],
            ]),
            ..QueryResult::default()
        }
    }

    #[test]
    fn table_formats_preserve_headers_values_and_numeric_alignment() {
        let result = sample();
        for (format, expected) in [
            (
                ExportFormat::Markdown,
                concat!(
                    "| n    | text  |\n",
                    "| ---: | ----- |\n",
                    "| -1.5 | 00123 |\n",
                    "| NULL |       |\n",
                    "|    7 | NULL  |"
                ),
            ),
            (
                ExportFormat::AsciiTable,
                concat!(
                    "+------+-------+\n",
                    "| n    | text  |\n",
                    "+------+-------+\n",
                    "| -1.5 | 00123 |\n",
                    "| NULL |       |\n",
                    "|    7 | NULL  |\n",
                    "+------+-------+"
                ),
            ),
            (
                ExportFormat::UnicodeTable,
                concat!(
                    "┌──────┬───────┐\n",
                    "│ n    │ text  │\n",
                    "├──────┼───────┤\n",
                    "│ -1.5 │ 00123 │\n",
                    "│ NULL │       │\n",
                    "│    7 │ NULL  │\n",
                    "└──────┴───────┘"
                ),
            ),
        ] {
            assert_eq!(
                format.render_clip(Engine::Postgres, &result).unwrap(),
                expected
            );
        }
        for (format, delimiter) in [(ExportFormat::Tsv, '\t'), (ExportFormat::Csv, ',')] {
            let writer = format.writer(
                Vec::new(),
                Engine::Postgres,
                &InsertTarget::default(),
                &result.columns,
                true,
            );
            let mut writer = writer.unwrap();
            writer.rows(&result.rows, &result.cell_types).unwrap();
            let file = String::from_utf8(writer.finish().unwrap()).unwrap();
            assert!(file.starts_with(&format!("n{delimiter}text\n")));
            assert_eq!(format.render_clip(Engine::Postgres, &result).unwrap(), file);
        }
    }

    #[test]
    fn escaping_keeps_markup_and_control_characters_inside_one_physical_line() {
        let value = "|\\<b>&*x*_`[a]~\r\nnext\rtab\t\0\u{1b}\u{2028}\u{202e}";
        assert_eq!(
            ExportFormat::Markdown.cell(value).unwrap(),
            "\\|\\\\&lt;b&gt;&amp;\\*x\\*\\_\\`\\[a\\]\\~<br>next<br>tab\\\\t\\\\u{0}\\\\u{1b}\\\\u{2028}\\\\u{202e}"
        );
        for format in [ExportFormat::AsciiTable, ExportFormat::UnicodeTable] {
            assert_eq!(
                format.cell(value).unwrap(),
                "|\\\\<b>&*x*_`[a]~\\nnext\\ntab\\t\\u{0}\\u{1b}\\u{2028}\\u{202e}"
            );
        }
        let mut result = sample();
        result.columns[1].name = value.into();
        result.rows = rows(vec![vec![Some("2".into()), Some(value.into())]]);
        for format in TABLES {
            let text = format.render_clip(Engine::Postgres, &result).unwrap();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(
                lines.len(),
                if format == ExportFormat::Markdown {
                    3
                } else {
                    5
                }
            );
            let width = UnicodeWidthStr::width(lines[0]);
            assert!(
                lines
                    .iter()
                    .all(|line| UnicodeWidthStr::width(*line) == width)
            );
        }
    }

    #[test]
    fn an_absent_field_is_blank_where_a_null_says_null() {
        let mut result = sample();
        result.rows = rows(vec![vec![None, None], vec![None, Some("x".into())]]);
        result.cell_types = vec![vec!["null", MISSING], vec![MISSING, "string"]];
        assert_eq!(
            ExportFormat::AsciiTable
                .render_clip(Engine::MongoDb, &result)
                .unwrap(),
            "+------+------+\n| n    | text |\n+------+------+\n| NULL |      |\n|      | x    |\n+------+------+"
        );
    }

    #[test]
    fn padding_uses_display_width_for_cjk_emoji_and_combining_marks() {
        let mut result = sample();
        result.rows = rows(vec![
            vec![Some("1".into()), Some("漢字".into())],
            vec![Some("2".into()), Some("👩‍💻".into())],
            vec![Some("3".into()), Some("e\u{301}".into())],
        ]);
        assert_eq!(
            ExportFormat::AsciiTable
                .render_clip(Engine::Postgres, &result)
                .unwrap(),
            "+---+------+\n| n | text |\n+---+------+\n| 1 | 漢字 |\n| 2 | 👩‍💻   |\n| 3 | e\u{301}    |\n+---+------+"
        );
    }

    #[test]
    fn empty_and_duplicate_headers_keep_their_positions_even_without_rows() {
        let mut result = sample();
        result.columns[0].name.clear();
        result.columns[1].name.clear();
        result.rows.clear();
        assert_eq!(
            ExportFormat::AsciiTable
                .render_clip(Engine::Postgres, &result)
                .unwrap(),
            "+--+--+\n|  |  |\n+--+--+\n+--+--+"
        );
        assert_eq!(
            ExportFormat::Markdown
                .render_clip(Engine::Postgres, &result)
                .unwrap(),
            "|      |     |\n| ---: | --- |"
        );
        for format in TABLES {
            assert_eq!(
                format
                    .render_clip(Engine::Postgres, &QueryResult::default())
                    .unwrap(),
                ""
            );
        }
    }

    #[test]
    fn table_output_accepts_exactly_sixteen_mib_and_refuses_one_more_byte() {
        let width = (COPIED_ROWS_TEXT_LIMIT - 24) / 5;
        let mut value = "x".repeat(width);
        value.push('\u{301}'); // Two UTF-8 bytes without another display cell.
        let mut result = QueryResult {
            columns: vec![Column {
                name: "h".into(),
                data_type: None,
            }],
            rows: rows(vec![vec![Some(value.clone())]]),
            ..QueryResult::default()
        };
        let text = ExportFormat::AsciiTable
            .render_clip(Engine::Postgres, &result)
            .unwrap();
        assert_eq!(text.len(), COPIED_ROWS_TEXT_LIMIT);
        assert!(text.contains(&value), "long values must not be truncated");
        let mut out = TableText::default();
        out.write_str(&text).unwrap();
        assert!(out.write_char('x').is_err());
        assert_eq!(out.text.len(), COPIED_ROWS_TEXT_LIMIT);
        result.columns[0].name = "é".into();
        result.rows = rows(vec![vec![Some(value)]]);
        assert!(
            ExportFormat::AsciiTable
                .render_clip(Engine::Postgres, &result)
                .is_err()
        );
        result.rows = rows(vec![vec![Some("&".repeat(COPIED_ROWS_TEXT_LIMIT / 5 + 1))]]);
        assert!(
            ExportFormat::Markdown
                .render_clip(Engine::Postgres, &result)
                .is_err()
        );
        assert!(
            ExportFormat::UnicodeTable
                .render_clip(Engine::Postgres, &result)
                .is_err()
        );
    }
}
