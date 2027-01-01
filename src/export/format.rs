//! The one format a result leaves the grid in: the selector's choice, which
//! the clipboard, Ctrl+C, the context menu, the command palette and a file
//! export all spell through [`ExportFormat`].

use std::{
    io::{self, Write},
    path::Path,
};

use serde::Deserialize;

use super::{COPIED_ROWS_TEXT_LIMIT, InsertTarget, Writer, rendered_with};
use crate::db::{Column, Engine, QueryResult, Row, Syntax};
use crate::redis_cmd::edit as redis;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportFormat {
    /// CSV's quoting with a tab between fields: what a spreadsheet splits into
    /// cells on paste, which is why it is the default.
    #[default]
    Tsv,
    Csv,
    Json,
    /// The engine's own insert form: `INSERT`s, `insertOne` or `insertMany`,
    /// or the command that adds a row to a Redis key.
    Inserts,
    Markdown,
    UnicodeTable,
    AsciiTable,
    /// A table a mail or a document takes as a table on paste. A copy offers
    /// its markup as HTML and, to whatever takes only text, as text.
    Html,
    /// Every value on one line, as the engine spells a literal, for a
    /// `WHERE ... IN (...)`.
    OneRow,
}

/// Why a copy as a table is refused, when it would not fit the clipboard.
const TABLE_TOO_LARGE: &str = "Table output exceeds 16 MiB. Copy as TSV/CSV or export to a file.";

/// A copied HTML table, failing the write that takes it past
/// [`COPIED_ROWS_TEXT_LIMIT`]: a result that large is refused, and the rest of
/// it is not worth rendering only to be thrown away.
struct Capped(Vec<u8>);

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len() + bytes.len() > COPIED_ROWS_TEXT_LIMIT {
            return Err(io::Error::other(TABLE_TOO_LARGE));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ExportFormat {
    pub const ALL: [Self; 9] = [
        Self::Tsv,
        Self::Csv,
        Self::Json,
        Self::Inserts,
        Self::Markdown,
        Self::UnicodeTable,
        Self::AsciiTable,
        Self::Html,
        Self::OneRow,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Tsv => "TSV",
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::Inserts => "INSERTs",
            Self::Markdown => crate::i18n::t("export.format.markdown"),
            Self::UnicodeTable => crate::i18n::t("export.format.unicode_table"),
            Self::AsciiTable => crate::i18n::t("export.format.ascii_table"),
            Self::Html => "HTML",
            Self::OneRow => crate::i18n::t("export.format.one_row"),
        }
    }

    /// The extension a file of this format is suggested with.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Tsv => "tsv",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Inserts => "sql",
            Self::Markdown => "md",
            Self::Html => "html",
            Self::UnicodeTable | Self::AsciiTable | Self::OneRow => "txt",
        }
    }

    /// [`Self::extension`], spelled for `engine`: the inserts of MongoDB are
    /// shell statements and Redis's are commands.
    pub fn extension_on(self, engine: Engine) -> &'static str {
        match (self, engine.syntax()) {
            (Self::Inserts, Syntax::Mongo) => "js",
            (Self::Inserts, Syntax::Redis) => "redis",
            _ => self.extension(),
        }
    }

    /// The format of another known kind that `path`'s extension names, when
    /// it is not `self`'s own: the mismatch a file save warns about. An
    /// unknown or missing extension is nobody's.
    pub fn extension_conflict(self, engine: Engine, path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        if extension == self.extension_on(engine) {
            return None;
        }
        match extension.as_str() {
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            "json" => Some(Self::Json),
            "sql" | "js" | "redis" => Some(Self::Inserts),
            "md" => Some(Self::Markdown),
            "html" | "htm" => Some(Self::Html),
            _ => None,
        }
        .filter(|named| *named != self)
    }

    /// Whether the selector offers this format for a result read from
    /// `engine`. INSERTs need somewhere to insert into.
    pub fn offered_on(self, engine: Engine, target: &InsertTarget) -> bool {
        match self {
            Self::Inserts => target.takes_inserts(engine),
            _ => true,
        }
    }

    /// What a result is written as when the tab has selected `self`: the
    /// selection itself, or TSV for INSERTs where there is nowhere to insert.
    pub fn effective(self, engine: Engine, target: &InsertTarget) -> Self {
        match self.offered_on(engine, target) {
            true => self,
            false => Self::Tsv,
        }
    }

    /// Whether the first line of the text names the columns, given whether
    /// the caller asked for a header where the format has the choice.
    pub fn has_header(self, header: bool) -> bool {
        match self {
            Self::Tsv | Self::Csv => header,
            Self::OneRow => false,
            _ => true,
        }
    }

    /// The writer of this format, streaming. `header` is the choice of a TSV
    /// or CSV file to name its columns; the other formats ignore it.
    pub fn writer<W: Write>(
        self,
        out: W,
        engine: Engine,
        target: &InsertTarget,
        columns: &[Column],
        header: bool,
    ) -> io::Result<Writer<W>> {
        Writer::of(out, self, engine, target, columns, header)
    }

    /// `result` as text, under a header. The entry point a JSON view calls
    /// with the rows it holds. The tables are padded and refused past 16 MiB,
    /// as they must be to ride the clipboard; a file streams them instead.
    pub fn render(
        self,
        engine: Engine,
        target: &InsertTarget,
        result: &QueryResult,
    ) -> Result<String, String> {
        self.render_rows(
            engine,
            target,
            &result.columns,
            &result.rows,
            &result.cell_types,
            true,
        )
    }

    /// [`Self::render`] over some of a result's rows, under all of its
    /// columns: a copied row carries the header an exported file would, unless
    /// `header` says it does not. `cell_types` is [`QueryResult::cell_types`]
    /// for those rows.
    pub fn render_rows(
        self,
        engine: Engine,
        target: &InsertTarget,
        columns: &[Column],
        rows: &[Row],
        cell_types: &[Vec<&str>],
        header: bool,
    ) -> Result<String, String> {
        match self.effective(engine, target) {
            Self::Markdown | Self::UnicodeTable | Self::AsciiTable => self
                .table(engine, columns, rows, cell_types)
                .map_err(|_| TABLE_TOO_LARGE.to_string()),
            // A table too, and refused past the same size: a file streams it.
            Self::Html => self
                .writer(Capped(Vec::new()), engine, target, columns, header)
                .and_then(|mut writer| {
                    writer.rows(rows, cell_types)?;
                    writer.finish()
                })
                .map(|Capped(bytes)| {
                    String::from_utf8(bytes).expect("every piece written is a str")
                })
                .map_err(|error| error.to_string()),
            format => rendered_with(
                format.writer(Vec::new(), engine, target, columns, header),
                rows,
                cell_types,
            ),
        }
    }
}

/// What "Copy Rows As" and its keybindings write: formats of their own that do
/// not follow the selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum FixedCopy {
    /// TSV without a header.
    Text,
    /// CSV without a header.
    Csv,
    CsvWithHeader,
    Json,
    InsertSql,
}

impl FixedCopy {
    pub const ALL: [FixedCopy; 5] = [
        FixedCopy::Text,
        FixedCopy::Csv,
        FixedCopy::CsvWithHeader,
        FixedCopy::Json,
        FixedCopy::InsertSql,
    ];

    /// Whether this shape means anything to rows read from `engine`. An
    /// `INSERT` only does to a server that reads SQL.
    pub fn offered_on(self, engine: Engine) -> bool {
        match self {
            FixedCopy::InsertSql => engine.syntax() == Syntax::Sql,
            _ => true,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FixedCopy::Text => crate::i18n::t("export.format.text"),
            FixedCopy::Csv => "CSV",
            FixedCopy::CsvWithHeader => crate::i18n::t("export.format.csv_with_header"),
            FixedCopy::Json => "JSON",
            FixedCopy::InsertSql => crate::i18n::t("export.format.insert_sql"),
        }
    }

    /// The format it writes, and whether under a header.
    pub fn format(self) -> (ExportFormat, bool) {
        match self {
            FixedCopy::Text => (ExportFormat::Tsv, false),
            FixedCopy::Csv => (ExportFormat::Csv, false),
            FixedCopy::CsvWithHeader => (ExportFormat::Csv, true),
            FixedCopy::Json => (ExportFormat::Json, true),
            FixedCopy::InsertSql => (ExportFormat::Inserts, true),
        }
    }
}

/// Which of a Redis key's types takes rows back in with `insert_row`.
pub(super) fn redis_takes_rows(schema: &str) -> bool {
    matches!(schema, redis::HASH | redis::LIST | redis::SET | redis::ZSET)
}
