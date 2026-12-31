//! Rendering query results for files and the clipboard.
//!
//! The format is one [`ExportFormat`], held by the query tab and chosen in its
//! selector. Every place a result leaves the grid -- the Export menu, Ctrl+C,
//! the context menu, the command palette, a file -- routes through it rather
//! than guessing again, so they are one code path and not one for each button.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde::Serialize;
use serde_json::value::RawValue;
use unicode_width::UnicodeWidthStr;

mod format;
mod html;
mod table;
pub use format::{ExportFormat, FixedCopy};
use table::TableText;

/// Past this much text, a copy carries its columns but not its rows: the rows
/// beside it are a second rendering of the same rows, built on the UI thread
/// and held on the clipboard twice over. A paste of it then reads the text,
/// which loses NULL against empty and each value's own type.
pub const COPIED_ROWS_TEXT_LIMIT: usize = 16 * 1024 * 1024;

use crate::db::{
    Column, ColumnDefinition, EditTarget, Engine, IdentityInsert, MISSING, Row, Syntax,
};

/// Keep a copied table's query queue small, including on SQL Server
/// where one INSERT can carry at most 1,000 rows.
pub(crate) const TABLE_COPY_BATCH: usize = 250;

/// Where a result's `INSERT`s write. With no relation they say `table_name`
/// and leave the naming to whoever runs them; with no columns they write each
/// result column under its own (possibly aliased) name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InsertTarget {
    /// Schema and table.
    pub relation: Option<(String, String)>,
    /// Each column of the result this was read from, by its own name, and its
    /// real source -- `None` for a computed one (`now() AS t`), which has
    /// nowhere to write back to.
    pub columns: Option<Vec<(String, Option<String>)>>,
    /// The table's columns its server works out for itself, by their real
    /// names: left out wherever the result holds them.
    pub computed: Vec<String>,
    /// The table's columns its server numbers, by their real names.
    pub numbered: Vec<String>,
    /// The table named alone, as the `CREATE` written before these `INSERT`s
    /// names it, so the file fills the tables it creates wherever it is run.
    pub unqualified: bool,
    /// Query tabs allocate a grid per statement. Batch the rows of a table
    /// copy while keeping clipboard and file exports one statement per row.
    pub batch: bool,
}

impl InsertTarget {
    /// Where the `columns` of a result read from `edit` write back to.
    pub fn read_from(edit: &EditTarget, columns: &[Column]) -> Self {
        let names = columns.iter().map(|column| column.name.clone());
        Self {
            relation: Some((edit.schema.clone(), edit.table.clone())),
            columns: Some(names.zip(edit.columns.iter().cloned()).collect()),
            ..Self::default()
        }
    }

    /// Whether a result of `engine` has somewhere to be inserted into: any SQL
    /// result, which falls back to `table_name`; a MongoDB result of one
    /// collection; a Redis result of a key of a type that takes rows.
    pub fn takes_inserts(&self, engine: Engine) -> bool {
        match engine.syntax() {
            Syntax::Sql => true,
            Syntax::Mongo => self.relation.is_some(),
            Syntax::Redis => self
                .relation
                .as_ref()
                .is_some_and(|(schema, _)| format::redis_takes_rows(schema)),
        }
    }

    /// This target, knowing what the server fills of the table of `columns`.
    pub fn knowing(self, engine: Engine, columns: &[ColumnDefinition]) -> Self {
        let spec = engine.spec();
        let names = |fills: &dyn Fn(&ColumnDefinition) -> bool| {
            let filled = columns.iter().filter(|column| fills(column));
            filled.map(|column| column.name.clone()).collect()
        };
        Self {
            computed: names(&|column| spec.computes(column)),
            numbered: names(&|column| spec.numbers(column)),
            ..self
        }
    }
}

/// The statement shape of one result, spelled once and filled per row.
struct Inserts {
    engine: Engine,
    opening: String,
    batch: bool,
    auto_increment: Option<usize>,
    /// The result columns that are written, by position.
    written: Vec<(usize, Column)>,
    /// The statements a file holds before its first row and after its last.
    around: Option<(String, String)>,
}

impl Inserts {
    fn new(engine: Engine, target: &InsertTarget, columns: &[Column]) -> Self {
        let into = target.relation.as_ref().map_or_else(
            || "table_name".to_string(),
            |(schema, table)| match target.unqualified {
                true => engine.quote_identifier(table),
                false => engine.qualified(schema, table),
            },
        );
        // A statement fetched again may have come back a different shape from
        // the result its target was read from, and a source named for the
        // wrong column would write values under it.
        let sources = target.columns.as_ref().filter(|sources| {
            sources.len() == columns.len()
                && sources
                    .iter()
                    .zip(columns)
                    .all(|((name, _), column)| *name == column.name)
        });
        // SQL Server clears the source of a column no `UPDATE` can set, and an
        // identity is one, so it goes by the name the result gave it. On the
        // others no source means no column of the table.
        let identity_named = |column: &Column| {
            target
                .numbered
                .iter()
                .find(|numbered| numbered.eq_ignore_ascii_case(&column.name))
                .filter(|_| engine.spec().sql.identity_insert == IdentityInsert::SessionSwitch)
                .map(String::as_str)
        };
        let written: Vec<(usize, &str, &Column)> = columns
            .iter()
            .enumerate()
            .filter_map(|(index, column)| match sources {
                Some(sources) => sources[index]
                    .1
                    .as_deref()
                    .or_else(|| identity_named(column))
                    .map(|name| (index, name, column)),
                None => Some((index, column.name.as_str(), column)),
            })
            .filter(|(_, name, _)| !target.computed.iter().any(|computed| computed == name))
            .collect();
        let numbered = written
            .iter()
            .any(|(_, name, _)| target.numbered.iter().any(|numbered| numbered == name));
        let names = written
            .iter()
            .map(|(_, name, _)| engine.quote_identifier(name))
            .collect::<Vec<_>>()
            .join(", ");
        let identity_insert = engine.spec().sql.identity_insert;
        let overriding = match (numbered, identity_insert) {
            (true, IdentityInsert::Overriding) => " OVERRIDING SYSTEM VALUE",
            _ => "",
        };
        let around = (numbered && identity_insert == IdentityInsert::SessionSwitch).then(|| {
            (
                format!("SET IDENTITY_INSERT {into} ON;\n"),
                format!("SET IDENTITY_INSERT {into} OFF;\n"),
            )
        });
        Self {
            engine,
            batch: target.batch,
            auto_increment: if target.batch && numbered && engine.renumbers_zero() {
                written
                    .iter()
                    .find(|(_, name, _)| target.numbered.iter().any(|n| n == name))
                    .map(|(index, _, _)| *index)
            } else {
                None
            },
            opening: format!("INSERT INTO {into} ({names}){overriding} VALUES ("),
            written: written
                .into_iter()
                .map(|(index, _, column)| (index, column.clone()))
                .collect(),
            around,
        }
    }

    fn values(&self, row: &Row) -> io::Result<String> {
        if self.auto_increment.and_then(|index| row.get(index)) == Some("0") {
            return Err(io::Error::other(
                "The destination could renumber a zero AUTO_INCREMENT key. Copy just the structure instead.",
            ));
        }
        for (index, column) in &self.written {
            if let (Some(value), Some(ty)) = (row.get(*index), column.data_type.as_deref()) {
                self.engine
                    .check_insert_value(value, ty)
                    .map_err(io::Error::other)?;
            }
        }
        let values = self
            .written
            .iter()
            .map(|(index, column)| {
                let value = row.get(*index);
                if self.batch
                    && let Some(literal) =
                        value.and_then(|text| self.engine.copy_text_literal(text))
                {
                    return literal;
                }
                insert_literal(self.engine, value, column, false)
            })
            .collect::<Vec<_>>()
            .join(", ");
        Ok(values)
    }
}

/// One value of an `INSERT … VALUES` row, as a copy as INSERTs
/// writes it: what the engine says of a value its driver rendered
/// ([`Engine::fetched_literal`]), a number bare, a fetched binary value in the
/// engine's own literal (`0xAB`, `x'AB'`) bare, and everything else through
/// [`Engine::quote_value`].
///
/// Binary is handled here rather than in `quote_value` because the two have
/// different callers to answer for: `quote_value` also spells a value typed
/// into a filter bar or an edit, free text that must stay a quoted string
/// unless it is `SqlServer`'s own hex shape (its one unquoted path in).
/// `insert_literal`'s value, by contrast, is never anything but what dbdelve
/// itself rendered (`mssql::render`, `mysql::render`, `sqlite::render`), so a
/// shape check alone is enough.
fn insert_literal(engine: Engine, cell: Option<&str>, column: &Column, one_line: bool) -> String {
    let data_type = column.data_type.as_deref();
    let fetched = cell
        .zip(data_type)
        .and_then(|(value, data_type)| engine.fetched_literal(value, data_type));
    if let Some(literal) = fetched {
        return literal;
    }
    match cell {
        None => "NULL".to_string(),
        Some(value)
            if data_type.is_some_and(|data_type| engine.is_numeric_type(data_type))
                && value.parse::<f64>().is_ok_and(f64::is_finite) =>
        {
            value.to_string()
        }
        Some(value)
            if data_type.is_some_and(|data_type| engine.is_binary_type(data_type))
                && is_bare_binary_literal(value) =>
        {
            value.to_string()
        }
        // Spelled out in either arm below: the grammar that cuts a file into
        // statements stops reading at a raw NUL, and a raw line break would
        // split a One-Row line.
        Some(value) if engine.spec().sql.backslash_escapes => {
            let literal = engine.quote_value(value, data_type).replace('\0', r"\0");
            match one_line {
                true => literal.replace('\n', r"\n").replace('\r', r"\r"),
                false => literal,
            }
        }
        Some(value) => engine
            .spec()
            .text_around_breaks(value, data_type, one_line)
            .unwrap_or_else(|| engine.quote_value(value, data_type)),
    }
}

/// Whether `value` is already a bare binary literal -- SQL Server and
/// MySQL's `0xAB`, SQLite's `x'AB'` -- and not the text either would be if
/// quoted as a string, which is what running the `INSERT` as text would
/// store.
fn is_bare_binary_literal(value: &str) -> bool {
    value
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("0x"))
        || (value
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x'"))
            && value.len() > 2
            && value.ends_with('\''))
}

/// Bumped whenever [`CopiedRows`] changes shape. A paste reads only the
/// version it knows, and falls back to the text for any other.
pub const COPIED_ROWS_VERSION: u32 = 2;

/// What a copy of rows carries on the clipboard beside its text, for a paste
/// back into DBDelve: the same rows as [`ExportFormat::Json`] writes them, which
/// Import Rows reads as it reads a JSON file. No shape of the text keeps a
/// NULL apart from both an empty string and the word `NULL`, and some carry
/// no column names at all. `types` is [`QueryResult::cell_types`], which a
/// paste into a collection reads each value back to its own type by.
///
/// Without `rows` it is a copy too large to carry them twice
/// ([`CopiedRows::columns_only`]), and `header` says whether the text names
/// its columns itself.
#[derive(Serialize)]
pub struct CopiedRows<'a> {
    dbdelve: u32,
    columns: Vec<CopiedColumn<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    header: Option<bool>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    types: &'a [Vec<&'a str>],
}

#[derive(Serialize)]
struct CopiedColumn<'a> {
    name: &'a str,
    #[serde(rename = "type")]
    data_type: Option<&'a str>,
}

impl<'a> CopiedRows<'a> {
    pub fn new(columns: &'a [Column], rows: &[Row], cell_types: &'a [Vec<&'a str>]) -> Self {
        let writer = Writer::with_shape(Vec::new(), Shape::json(columns, &COMPACT_JSON));
        let json = rendered(writer, rows, cell_types);
        Self {
            rows: Some(RawValue::from_string(json).expect("the JSON writer writes JSON")),
            types: cell_types,
            ..Self::columns_only(columns, true)
        }
    }

    pub fn columns_only(columns: &'a [Column], header: bool) -> Self {
        Self {
            dbdelve: COPIED_ROWS_VERSION,
            columns: columns
                .iter()
                .map(|column| CopiedColumn {
                    name: &column.name,
                    data_type: column.data_type.as_deref(),
                })
                .collect(),
            rows: None,
            header: (!header).then_some(false),
            types: &[],
        }
    }
}

#[cfg(test)]
pub(crate) fn render_delimited(delimiter: char, columns: &[Column], rows: &[Row]) -> String {
    let options = Delimited {
        delimiter,
        ..Delimited::default()
    };
    let writer = Writer::with_shape(Vec::new(), Shape::delimited(options, columns));
    rendered(writer, rows, &[])
}

fn rendered(writer: io::Result<Writer<Vec<u8>>>, rows: &[Row], cell_types: &[Vec<&str>]) -> String {
    let written = writer
        .and_then(|mut writer| {
            writer.rows(rows, cell_types)?;
            writer.finish()
        })
        .expect("writing to memory never fails");
    String::from_utf8(written).expect("every piece written is a str")
}

/// [`rendered`] for text a writer can refuse to write: a MongoDB document with
/// a field MongoDB would read as an operator, or a Redis row no command holds.
fn rendered_with(
    writer: io::Result<Writer<Vec<u8>>>,
    rows: &[Row],
    cell_types: &[Vec<&str>],
) -> Result<String, String> {
    let written = writer
        .and_then(|mut writer| {
            writer.rows(rows, cell_types)?;
            writer.finish()
        })
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8(written).expect("every piece written is a str"))
}

/// Copy Rows As Text: each value as read, a NULL as `NULL`, joined by tabs
/// and line breaks, with no quoting and no line break after the last row.
/// Not TSV: the `copy_rows_text` binding is a contract in users' keymaps, and
/// this is the text it has always copied.
pub fn text_rows(rows: &[Row]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.unwrap_or("NULL"))
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn csv_field(delimiter: char, value: &str) -> String {
    if value.contains(['"', delimiter, '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// How a CSV or TSV file is written: the user's CSV Options. The default is
/// what every delimited file was before there were options, byte for byte,
/// since scripts read those files. Only a file is written with them; the
/// clipboard keeps the defaults, which a paste into the grid reads back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delimited {
    pub delimiter: char,
    pub header: bool,
    /// What a NULL is written as. Empty is an empty field, which an empty
    /// string is told apart from by its quotes.
    pub null: String,
    pub quote: Quoting,
    pub line_end: LineEnd,
}

impl Default for Delimited {
    fn default() -> Self {
        Self {
            delimiter: ',',
            header: true,
            null: String::new(),
            quote: Quoting::AsNeeded,
            line_end: LineEnd::Lf,
        }
    }
}

impl Delimited {
    /// These options as `format` writes them: TSV is named for its tab, so it
    /// keeps it, and takes every other choice from the CSV options.
    pub fn for_format(&self, format: ExportFormat) -> Self {
        match format {
            ExportFormat::Tsv => Self {
                delimiter: '\t',
                ..self.clone()
            },
            _ => self.clone(),
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Why these options would write a file Import Rows cannot read back as
    /// it was written, if they would.
    pub fn check(&self) -> Result<(), &'static str> {
        match self.delimiter {
            '"' => return Err("The delimiter cannot be a double quote."),
            '\r' | '\n' | '\0' => return Err("The delimiter cannot be a line break or NUL."),
            // Import Rows drops one opening a file as a byte-order mark, and
            // a delimiter opens one whose first field is an empty NULL.
            '\u{feff}' => return Err("The delimiter cannot be a byte-order mark."),
            _ => {}
        }
        // A tab is refused whatever the delimiter: TSV writes these same
        // options with one.
        if self.null.contains(['"', '\t', '\r', '\n', '\0']) {
            return Err("The NULL text cannot contain quotes, tabs, line breaks or NUL.");
        }
        if self.null.contains(self.delimiter) {
            return Err("The NULL text cannot contain the delimiter.");
        }
        // Import Rows matches its NULL word trimmed.
        if self.null.trim() != self.null {
            return Err("The NULL text cannot start or end with a space.");
        }
        // Written bare, it can open the file, where the mark is dropped.
        if self.null.starts_with('\u{feff}') {
            return Err("The NULL text cannot start with a byte-order mark.");
        }
        Ok(())
    }
}

/// Which fields a delimited file puts in quotes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quoting {
    /// Those that would otherwise be misread.
    #[default]
    AsNeeded,
    /// Every field that holds a value. A NULL is still written bare, as
    /// nothing else tells it from the text it is spelled as.
    All,
}

impl Quoting {
    pub fn slug(self) -> &'static str {
        match self {
            Self::AsNeeded => "as-needed",
            Self::All => "all",
        }
    }
}

/// What ends each line of a delimited file. A line break inside a quoted
/// value is written as it is, whichever this is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnd {
    #[default]
    Lf,
    CrLf,
}

impl LineEnd {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Self::Lf => b"\n",
            Self::CrLf => b"\r\n",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::CrLf => "crlf",
        }
    }
}

/// A file written as its rows come: the header when it is made, each batch of
/// rows as it is handed over, and whatever closes the format at `finish`.
/// [`render`] is this over a `Vec`, so the file an export streams to disk and
/// the text a copy puts on the clipboard are one spelling.
///
/// JSON is spelled out by hand in `serde_json`'s pretty layout, one value at a
/// time, rather than built as a `Value` and printed whole: that would hold
/// every row twice over before the first byte left, and it puts each object's
/// keys out in column order with no map between to re-sort them.
/// `the_json_writer_matches_serde_jsons_own_pretty_print` is what holds the
/// two spellings together.
pub struct Writer<W: Write> {
    out: W,
    shape: Shape,
    written: usize,
    refuse_nul: bool,
}

enum Shape {
    /// The header is written with the first row, or at `finish` when there is
    /// none, rather than when the writer is made: a file export hands the
    /// user's options over after that, and they say whether there is one.
    Delimited {
        options: Delimited,
        names: Vec<String>,
        header_written: bool,
        /// A file whose first field is still to come, written with options
        /// 0.8.2 did not have. Import Rows strips a leading U+FEFF as a
        /// byte-order mark, so a first field that starts with one, a column
        /// name or with no header a value, is quoted to keep it. Only a file
        /// asks, and never one written as 0.8.2 wrote it: those bytes are
        /// kept, and a copy's text is never read back from a file.
        bare_start: bool,
    },
    /// Each column's key, already spelled as a JSON string, and the spacing
    /// between the pieces.
    Json(Vec<String>, &'static JsonLayout),
    Inserts(Inserts),
    MongoInserts {
        collection: String,
        names: Vec<String>,
    },
    RedisInserts {
        schema: String,
        key: String,
        names: Vec<String>,
    },
    OneRow {
        engine: Engine,
        columns: Vec<Column>,
    },
    /// A table with no padding: all a file can write without knowing every row
    /// before the first.
    Markdown {
        columns: usize,
    },
    /// A padded table, whose rows wait in a temporary file for their widths.
    Table(Box<TableSpool>),
    /// Whether each column is aligned right, and none for a result with no
    /// columns, which writes no table.
    Html(Option<Vec<bool>>),
}

struct JsonLayout {
    first_row: &'static [u8],
    next_row: &'static [u8],
    first_field: &'static [u8],
    next_field: &'static [u8],
    colon: &'static [u8],
    close_row: &'static [u8],
    close: &'static [u8],
    empty: &'static [u8],
}

const PRETTY_JSON: JsonLayout = JsonLayout {
    first_row: b"[\n  ",
    next_row: b",\n  ",
    first_field: b"{\n    ",
    next_field: b",\n    ",
    colon: b": ",
    close_row: b"\n  }",
    close: b"\n]\n",
    empty: b"[]\n",
};

const COMPACT_JSON: JsonLayout = JsonLayout {
    first_row: b"[",
    next_row: b",",
    first_field: b"{",
    next_field: b",",
    colon: b":",
    close_row: b"}",
    close: b"]",
    empty: b"[]",
};

impl Shape {
    fn delimited(options: Delimited, columns: &[Column]) -> Self {
        Shape::Delimited {
            options,
            names: columns.iter().map(|column| column.name.clone()).collect(),
            header_written: false,
            bare_start: false,
        }
    }

    fn json(columns: &[Column], layout: &'static JsonLayout) -> Self {
        Shape::Json(
            json_keys(columns)
                .iter()
                .map(|key| serde_json::to_string(key).expect("a string always serializes"))
                .collect(),
            layout,
        )
    }
}

/// The rows of a padded table, one line each of escaped cells between tabs
/// (an escaped cell holds neither a tab nor a line break), written to a file
/// of their own while the widest cell of each column is measured. The file is
/// removed whenever this is dropped: written, failed or cancelled.
struct TableSpool {
    format: ExportFormat,
    names: Vec<String>,
    numeric: Vec<bool>,
    widths: Vec<usize>,
    directory: Option<PathBuf>,
    file: Option<Spool>,
}

struct Spool {
    path: PathBuf,
    out: BufWriter<File>,
}

impl Drop for Spool {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.path);
    }
}

impl Spool {
    /// A new file in `directory` that nothing else writes.
    fn create(directory: &Path) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = directory.join(format!(
                ".dbdelve-{}-{}.table",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        out: BufWriter::new(file),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }
}

fn formatting(_: std::fmt::Error) -> io::Error {
    io::Error::other("a table line did not format")
}

impl TableSpool {
    fn new(format: ExportFormat, engine: Engine, columns: &[Column]) -> io::Result<Self> {
        let names = columns
            .iter()
            .map(|column| format.cell_within(&column.name, usize::MAX))
            .collect::<Result<Vec<_>, _>>()
            .map_err(formatting)?;
        Ok(Self {
            format,
            widths: names.iter().map(|name| name.width()).collect(),
            numeric: ExportFormat::numeric_columns(engine, columns),
            names,
            directory: None,
            file: None,
        })
    }

    fn rows(&mut self, rows: &[Row], cell_types: &[Vec<&str>]) -> io::Result<()> {
        if self.names.is_empty() {
            return Ok(());
        }
        for (row_ix, row) in rows.iter().enumerate() {
            let mut line = String::new();
            for (col_ix, width) in self.widths.iter_mut().enumerate() {
                let absent =
                    cell_types.get(row_ix).and_then(|types| types.get(col_ix)) == Some(&MISSING);
                let value = match absent {
                    true => "",
                    false => row.get(col_ix).unwrap_or("NULL"),
                };
                let cell = self
                    .format
                    .cell_within(value, usize::MAX)
                    .map_err(formatting)?;
                *width = (*width).max(cell.width());
                if col_ix > 0 {
                    line.push('\t');
                }
                line.push_str(&cell);
            }
            line.push('\n');
            if self.file.is_none() {
                let directory = self.directory.clone().unwrap_or_else(std::env::temp_dir);
                self.file = Some(Spool::create(&directory)?);
            }
            let file = self.file.as_mut().expect("made above");
            file.out.write_all(line.as_bytes())?;
        }
        Ok(())
    }

    /// The second pass: the table, padded to the widths the first measured.
    /// Asks `stop` before each spooled row, so a Cancel during this pass
    /// stops it rather than waiting for the rest of the table.
    fn finish(&mut self, out: &mut impl Write, stop: &dyn Fn() -> bool) -> io::Result<()> {
        if self.names.is_empty() {
            return Ok(());
        }
        let format = self.format;
        let (widths, numeric) = (&self.widths, &self.numeric);
        let mut line = TableText::unbounded();
        let put = |out: &mut dyn Write, line: &mut TableText| -> io::Result<()> {
            line.text.push('\n');
            out.write_all(line.text.as_bytes())?;
            line.text.clear();
            Ok(())
        };
        if format != ExportFormat::Markdown {
            format
                .border(&mut line, widths, false, false)
                .map_err(formatting)?;
            put(out, &mut line)?;
        }
        format
            .escaped_line(
                &mut line,
                widths,
                numeric,
                true,
                self.names.iter().map(String::as_str),
            )
            .map_err(formatting)?;
        put(out, &mut line)?;
        format
            .border(&mut line, widths, true, false)
            .map_err(formatting)?;
        put(out, &mut line)?;
        if let Some(mut file) = self.file.take() {
            file.out.flush()?;
            let reader = BufReader::new(File::open(&file.path)?);
            for text in reader.lines() {
                if stop() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let text = text?;
                format
                    .escaped_line(&mut line, widths, numeric, false, text.split('\t'))
                    .map_err(formatting)?;
                put(out, &mut line)?;
            }
        }
        format
            .border(&mut line, widths, false, true)
            .map_err(formatting)?;
        put(out, &mut line)
    }
}

impl<W: Write> Writer<W> {
    /// The writer of `format` for a result of `engine` with these `columns`.
    /// `format` is taken as it is: [`ExportFormat::effective`] is the caller's
    /// to ask first.
    fn of(
        out: W,
        format: ExportFormat,
        engine: Engine,
        target: &InsertTarget,
        columns: &[Column],
        header: bool,
    ) -> io::Result<Self> {
        let names = || columns.iter().map(|column| column.name.clone()).collect();
        let shape = match format {
            ExportFormat::Tsv | ExportFormat::Csv => Shape::delimited(
                Delimited {
                    header,
                    ..Delimited::default().for_format(format)
                },
                columns,
            ),
            ExportFormat::Json => Shape::json(columns, &PRETTY_JSON),
            ExportFormat::Inserts => match (engine.syntax(), &target.relation) {
                (Syntax::Mongo, relation) => Shape::MongoInserts {
                    collection: relation
                        .as_ref()
                        .map(|(_, table)| table.clone())
                        .unwrap_or_default(),
                    names: names(),
                },
                (Syntax::Redis, relation) => {
                    let (schema, key) = relation.clone().unwrap_or_default();
                    Shape::RedisInserts {
                        schema,
                        key,
                        names: names(),
                    }
                }
                (Syntax::Sql, _) => Shape::Inserts(Inserts::new(engine, target, columns)),
            },
            ExportFormat::OneRow => Shape::OneRow {
                engine,
                columns: columns.to_vec(),
            },
            ExportFormat::Markdown => Shape::Markdown {
                columns: columns.len(),
            },
            ExportFormat::UnicodeTable | ExportFormat::AsciiTable => {
                Shape::Table(Box::new(TableSpool::new(format, engine, columns)?))
            }
            ExportFormat::Html => Shape::Html(
                (!columns.is_empty()).then(|| ExportFormat::numeric_columns(engine, columns)),
            ),
        };
        let mut writer = Self::with_shape(out, shape)?;
        if let Shape::Html(Some(numeric)) = &writer.shape {
            let names = columns.iter().map(|column| column.name.as_str());
            html::header(&mut writer.out, names, numeric)?;
        }
        if format == ExportFormat::Markdown && !columns.is_empty() {
            let numeric = ExportFormat::numeric_columns(engine, columns);
            let header: Vec<String> = columns
                .iter()
                .map(|column| format.cell_within(&column.name, usize::MAX))
                .collect::<Result<_, _>>()
                .map_err(formatting)?;
            let line = ExportFormat::unpadded_line(header.iter().map(String::as_str));
            writeln!(writer.out, "{line}")?;
            writeln!(writer.out, "{}", ExportFormat::unpadded_rule(&numeric))?;
        }
        Ok(writer)
    }

    /// Where a padded table keeps its rows while their widths are measured:
    /// beside the file it will be written to, which is where space was found
    /// for it. Without this the system's own.
    pub fn spooling_in(mut self, directory: &Path) -> Self {
        if let Shape::Table(table) = &mut self.shape {
            table.directory = Some(directory.to_path_buf());
        }
        self
    }

    /// A TSV or CSV file refuses a value holding a NUL, which Import Rows
    /// reads as an encoding error even quoted. The clipboard takes it: what
    /// it is pasted into reads it as it is.
    pub fn refusing_nul(mut self) -> Self {
        self.refuse_nul = true;
        self
    }

    /// A CSV or TSV file written with the user's options, given before any
    /// row. Every other format is left as it is.
    pub fn delimited(mut self, options: Delimited) -> Self {
        if let Shape::Delimited {
            options: own,
            bare_start,
            ..
        } = &mut self.shape
        {
            *bare_start = options != *own;
            *own = options;
        }
        self
    }

    fn with_shape(out: W, shape: Shape) -> io::Result<Self> {
        Ok(Self {
            out,
            shape,
            written: 0,
            refuse_nul: false,
        })
    }

    /// `cell_types` is [`QueryResult::cell_types`] for these rows, and empty
    /// where every column is typed whole.
    pub fn rows(&mut self, rows: &[Row], cell_types: &[Vec<&str>]) -> io::Result<()> {
        let out = &mut self.out;
        let missing = |row_ix: usize, col_ix: usize| {
            cell_types
                .get(row_ix)
                .and_then(|types| types.get(col_ix))
                .is_some_and(|tag| *tag == MISSING)
        };
        match &mut self.shape {
            Shape::Delimited {
                options,
                names,
                header_written,
                bare_start,
            } => {
                if !*header_written {
                    write_header(out, options, names, bare_start)?;
                    *header_written = true;
                }
                for row in rows {
                    let first = std::mem::take(bare_start);
                    for (index, cell) in row.iter().enumerate() {
                        if index > 0 {
                            write_char(out, options.delimiter)?;
                        }
                        match cell {
                            // Postgres's own COPY CSV convention: NULL is
                            // nothing at all, an empty string is a quoted empty
                            // field. It is the only way the format can tell the
                            // two apart on the way back in, so an empty string
                            // is forced into quotes even though the general
                            // quoting rule would otherwise leave it bare.
                            None => out.write_all(options.null.as_bytes())?,
                            Some("") => out.write_all(b"\"\"")?,
                            Some(value) if self.refuse_nul && value.contains('\0') => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "CSV and TSV cannot round-trip a NUL character. Choose JSON or INSERTs to preserve the value.",
                                ));
                            }
                            Some(value) if first && index == 0 && value.starts_with('\u{feff}') => {
                                write_quoted(out, value)?
                            }
                            Some(value) => write_field(out, options, value)?,
                        }
                    }
                    out.write_all(options.line_end.bytes())?;
                }
            }
            // A document's missing field is left out of its object rather
            // than written as the `null` it does not hold.
            Shape::Json(keys, layout) => {
                for (row_ix, row) in rows.iter().enumerate() {
                    out.write_all(match self.written {
                        0 => layout.first_row,
                        _ => layout.next_row,
                    })?;
                    let mut fields = 0;
                    for (col_ix, (key, cell)) in keys.iter().zip(row.iter()).enumerate() {
                        if missing(row_ix, col_ix) {
                            continue;
                        }
                        out.write_all(match fields {
                            0 => layout.first_field,
                            _ => layout.next_field,
                        })?;
                        out.write_all(key.as_bytes())?;
                        out.write_all(layout.colon)?;
                        match cell {
                            None => out.write_all(b"null")?,
                            Some(value) => serde_json::to_writer(&mut *out, value)?,
                        }
                        fields += 1;
                    }
                    out.write_all(match fields {
                        0 => b"{}",
                        _ => layout.close_row,
                    })?;
                    self.written += 1;
                }
            }
            Shape::Inserts(inserts) => {
                for row in rows {
                    if let (0, Some((before, _))) = (self.written, &inserts.around) {
                        out.write_all(before.as_bytes())?;
                    }
                    if !inserts.batch || self.written.is_multiple_of(TABLE_COPY_BATCH) {
                        if inserts.batch && self.written > 0 {
                            out.write_all(b";\n")?;
                        }
                        out.write_all(inserts.opening.as_bytes())?;
                    } else {
                        out.write_all(b",\n(")?;
                    }
                    out.write_all(inserts.values(row)?.as_bytes())?;
                    out.write_all(if inserts.batch { b")" } else { b");\n" })?;
                    self.written += 1;
                }
            }
            // One call writes its rows as one `insertMany`, or one `insertOne`
            // for a lone row: a file fed in chunks holds a call to each.
            Shape::MongoInserts { collection, names } => {
                let batch: Vec<_> = rows
                    .iter()
                    .enumerate()
                    .map(|(row_ix, row)| {
                        let mut fields = Vec::with_capacity(names.len());
                        let mut types = Vec::with_capacity(names.len());
                        for (col_ix, name) in names.iter().enumerate() {
                            if missing(row_ix, col_ix) {
                                continue;
                            }
                            fields.push((name.as_str(), row.get(col_ix)));
                            types.push(
                                cell_types
                                    .get(row_ix)
                                    .and_then(|types| types.get(col_ix))
                                    .copied(),
                            );
                        }
                        (fields, types)
                    })
                    .collect();
                if !batch.is_empty() {
                    let text = crate::mql::insert_result_rows(collection, &batch)
                        .map_err(io::Error::other)?;
                    out.write_all(text.as_bytes())?;
                    out.write_all(b"\n")?;
                    self.written += batch.len();
                }
            }
            Shape::RedisInserts { schema, key, names } => {
                for (row_ix, row) in rows.iter().enumerate() {
                    let tags: Vec<(&str, &str)> = cell_types
                        .get(row_ix)
                        .map(|types| {
                            names
                                .iter()
                                .zip(types)
                                .map(|(name, tag)| (name.as_str(), *tag))
                                .collect()
                        })
                        .unwrap_or_default();
                    let fields: Vec<(&str, Option<&str>)> = names
                        .iter()
                        .enumerate()
                        // A list's index is wherever `RPUSH` puts the item.
                        .filter(|(_, name)| {
                            !(schema == crate::redis_cmd::edit::LIST && *name == "index")
                        })
                        .map(|(col_ix, name)| (name.as_str(), row.get(col_ix)))
                        .collect();
                    let command =
                        crate::redis_cmd::edit::insert_fetched_row(schema, key, &fields, &tags)
                            .map_err(io::Error::other)?;
                    out.write_all(command.as_bytes())?;
                    out.write_all(b"\n")?;
                    self.written += 1;
                }
            }
            Shape::OneRow { engine, columns } => {
                for (row_ix, row) in rows.iter().enumerate() {
                    for (col_ix, cell) in row.iter().enumerate() {
                        if missing(row_ix, col_ix) {
                            continue;
                        }
                        if self.written > 0 {
                            // Redis reads a comma after a closing quote as an
                            // error, and arguments are separated by spaces.
                            out.write_all(match engine.syntax() {
                                Syntax::Redis => b" ",
                                _ => b", ",
                            })?;
                        }
                        let literal = match engine.syntax() {
                            Syntax::Sql => match columns.get(col_ix) {
                                Some(column) => insert_literal(*engine, cell, column, true),
                                None => cell.map_or_else(
                                    || "NULL".to_string(),
                                    |value| engine.quote_value(value, None),
                                ),
                            },
                            Syntax::Mongo => cell.map_or_else(
                                || "null".to_string(),
                                |value| {
                                    let tag = cell_types
                                        .get(row_ix)
                                        .and_then(|types| types.get(col_ix))
                                        .copied();
                                    crate::mql::shell_literal(value, tag)
                                },
                            ),
                            // Redis's own quoting, so the list pastes into a
                            // command, and bytes the driver spelled stay so.
                            Syntax::Redis => cell.map_or_else(
                                || "NULL".to_string(),
                                |value| {
                                    let tag = cell_types
                                        .get(row_ix)
                                        .and_then(|types| types.get(col_ix))
                                        .copied()
                                        .unwrap_or_default();
                                    let name = columns
                                        .get(col_ix)
                                        .map_or("", |column| column.name.as_str());
                                    crate::redis_cmd::edit::fetched_word(
                                        &[(name, tag)],
                                        name,
                                        value,
                                    )
                                    .unwrap_or_else(|| crate::redis_cmd::double_quoted(value))
                                },
                            ),
                        };
                        out.write_all(literal.as_bytes())?;
                        self.written += 1;
                    }
                }
            }
            Shape::Markdown { columns } => {
                for (row_ix, row) in rows.iter().enumerate() {
                    let mut cells = Vec::with_capacity(*columns);
                    for col_ix in 0..*columns {
                        let value = match missing(row_ix, col_ix) {
                            true => "",
                            false => row.get(col_ix).unwrap_or("NULL"),
                        };
                        cells.push(
                            ExportFormat::Markdown
                                .cell_within(value, usize::MAX)
                                .map_err(formatting)?,
                        );
                    }
                    let line = ExportFormat::unpadded_line(cells.iter().map(String::as_str));
                    writeln!(out, "{line}")?;
                    self.written += 1;
                }
            }
            Shape::Table(table) => {
                table.rows(rows, cell_types)?;
                self.written += rows.len();
            }
            Shape::Html(None) => {}
            Shape::Html(Some(numeric)) => {
                for (row_ix, row) in rows.iter().enumerate() {
                    let cells = (0..numeric.len()).map(|col_ix| match missing(row_ix, col_ix) {
                        true => "",
                        false => row.get(col_ix).unwrap_or("NULL"),
                    });
                    html::row(out, "td", cells, numeric)?;
                    self.written += 1;
                }
            }
        }
        Ok(())
    }

    /// What has been written so far, for a caller that reads the output as
    /// it grows: the CSV Options preview splits one file into its records.
    pub(crate) fn get_ref(&self) -> &W {
        &self.out
    }

    pub fn finish(self) -> io::Result<W> {
        self.finish_unless(&|| false)
    }

    /// [`Self::finish`], ended early with [`io::ErrorKind::Interrupted`] once
    /// `stop` says so: a padded table's second pass rereads every row.
    pub fn finish_unless(mut self, stop: &dyn Fn() -> bool) -> io::Result<W> {
        match &mut self.shape {
            Shape::Json(_, layout) => self.out.write_all(match self.written {
                0 => layout.empty,
                _ => layout.close,
            })?,
            Shape::Inserts(inserts) if self.written > 0 => {
                if inserts.batch {
                    self.out.write_all(b";\n")?;
                }
                if let Some((_, after)) = &inserts.around {
                    self.out.write_all(after.as_bytes())?;
                }
            }
            Shape::Table(table) => table.finish(&mut self.out, stop)?,
            Shape::Delimited {
                options,
                names,
                header_written: false,
                bare_start,
            } => write_header(&mut self.out, options, names, bare_start)?,
            Shape::Html(Some(_)) => html::close(&mut self.out)?,
            _ => {}
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

fn write_char(out: &mut impl Write, value: char) -> io::Result<()> {
    out.write_all(value.encode_utf8(&mut [0; 4]).as_bytes())
}

/// The column names as the first line, where the options ask for them. They
/// are then where the file starts, and `bare_start` is spent on the first.
fn write_header(
    out: &mut impl Write,
    options: &Delimited,
    names: &[String],
    bare_start: &mut bool,
) -> io::Result<()> {
    if !options.header {
        return Ok(());
    }
    let first = std::mem::take(bare_start);
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            write_char(out, options.delimiter)?;
        }
        match first && index == 0 && name.starts_with('\u{feff}') {
            true => write_quoted(out, name)?,
            false => write_field(out, options, name)?,
        }
    }
    out.write_all(options.line_end.bytes())
}

/// [`csv_field`], written out rather than built, under the user's options.
/// Text that reads as the NULL word is quoted, since Import Rows reads only a
/// bare field as NULL, and matches the word trimmed.
fn write_field(out: &mut impl Write, options: &Delimited, value: &str) -> io::Result<()> {
    let quoted = options.quote == Quoting::All
        || value.contains(['"', options.delimiter, '\n', '\r'])
        || (!options.null.is_empty() && value.trim() == options.null);
    if !quoted {
        return out.write_all(value.as_bytes());
    }
    write_quoted(out, value)
}

/// `value` in quotes, each quote in it doubled.
fn write_quoted(out: &mut impl Write, value: &str) -> io::Result<()> {
    out.write_all(b"\"")?;
    for (index, part) in value.split('"').enumerate() {
        if index > 0 {
            out.write_all(b"\"\"")?;
        }
        out.write_all(part.as_bytes())?;
    }
    out.write_all(b"\"")
}

/// One JSON key per column, in column order. `SELECT * FROM a JOIN b` routinely
/// repeats a name (two `id` columns); a plain map would let the second silently
/// overwrite the first, so repeats are suffixed `_2`, `_3`, ... until unused.
///
/// Every real name is spoken for before the walk starts, and that is the whole
/// subtlety: minting `id_2` for a repeated `id` while a column genuinely called
/// `id_2` waits further down the list gives two columns keys that describe the
/// other one. Nothing is lost, so nothing is loud — the reader just gets the
/// wrong column. Skipping the taken name costs a set and leaves a gap in the
/// numbering, which is the honest outcome.
pub(crate) fn json_keys(columns: &[Column]) -> Vec<String> {
    let names: HashSet<&str> = columns.iter().map(|column| column.name.as_str()).collect();
    // The last underscore separates a generated key's name from its
    // number. Only another copy of that name could have minted the key.
    let mut suffixes = HashMap::new();
    let mut keys = Vec::with_capacity(columns.len());

    for column in columns {
        let name = column.name.as_str();
        let suffix = suffixes.entry(name).or_insert(0usize);
        loop {
            *suffix += 1;
            if *suffix == 1 {
                keys.push(column.name.clone());
                break;
            }
            let key = format!("{name}_{suffix}");
            if !names.contains(key.as_str()) {
                keys.push(key);
                break;
            }
        }
    }

    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{QueryResult, rows};
    use ExportFormat as Format;

    fn render(format: Format, result: &QueryResult) -> String {
        format
            .render(Engine::Postgres, &InsertTarget::default(), result)
            .unwrap()
    }

    fn render_rows(
        format: Format,
        columns: &[Column],
        rows: &[Row],
        cell_types: &[Vec<&str>],
    ) -> String {
        format
            .render_rows(
                Engine::Postgres,
                &InsertTarget::default(),
                columns,
                rows,
                cell_types,
                true,
            )
            .unwrap()
    }

    /// What "Copy Rows As" writes, as `kind` spells it for rows read from
    /// `edit`.
    fn render_rows_as(
        kind: FixedCopy,
        engine: Engine,
        edit: Option<&EditTarget>,
        result: &QueryResult,
    ) -> String {
        if kind == FixedCopy::Text {
            return text_rows(&result.rows);
        }
        let (format, header) = kind.format();
        let target = edit
            .map(|edit| InsertTarget::read_from(edit, &result.columns))
            .unwrap_or_default();
        format
            .render_rows(
                engine,
                &target,
                &result.columns,
                &result.rows,
                &result.cell_types,
                header,
            )
            .unwrap()
    }

    fn writer(
        format: Format,
        engine: Engine,
        target: &InsertTarget,
        columns: &[Column],
    ) -> Writer<Vec<u8>> {
        format
            .writer(Vec::new(), engine, target, columns, true)
            .unwrap()
    }

    fn column(name: &str) -> Column {
        Column {
            name: name.into(),
            data_type: None,
        }
    }

    fn edit_target(columns: &[&str]) -> EditTarget {
        EditTarget {
            schema: "public".into(),
            table: "notes".into(),
            columns: columns.iter().map(|name| Some(name.to_string())).collect(),
            keys: vec![0],
            ..Default::default()
        }
    }

    #[test]
    fn a_row_copies_in_each_of_its_shapes() {
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "id".into(),
                    data_type: Some("int4".into()),
                },
                Column {
                    name: "note".into(),
                    data_type: Some("text".into()),
                },
            ],
            rows: rows(vec![
                vec![Some("7".into()), Some("it's".into())],
                vec![Some("8".into()), None],
            ]),
            ..QueryResult::default()
        };
        let edit = edit_target(&["id", "note"]);
        let as_ = |kind| render_rows_as(kind, Engine::Postgres, Some(&edit), &result);

        assert_eq!(as_(FixedCopy::Text), "7\tit's\n8\tNULL");
        let awkward = QueryResult {
            rows: rows(vec![vec![Some("a\tb".into()), Some("\"q\"\nr".into())]]),
            ..result.clone()
        };
        assert_eq!(
            render_rows_as(FixedCopy::Text, Engine::Postgres, None, &awkward),
            "a\tb\t\"q\"\nr"
        );
        assert_eq!(as_(FixedCopy::Csv), "7,it's\n8,\n");
        assert_eq!(as_(FixedCopy::CsvWithHeader), "id,note\n7,it's\n8,\n");
        assert_eq!(
            as_(FixedCopy::InsertSql),
            "INSERT INTO \"public\".\"notes\" (\"id\", \"note\") VALUES (7, 'it''s');\n\
             INSERT INTO \"public\".\"notes\" (\"id\", \"note\") VALUES (8, NULL);\n"
        );
        assert!(
            render_rows_as(FixedCopy::InsertSql, Engine::Postgres, None, &result)
                .contains("INTO table_name ")
        );
    }

    #[test]
    fn insert_sql_names_each_columns_real_source_and_drops_a_computed_one() {
        // `SELECT id AS ident, now() AS t FROM accounts` -- `ident` has a real
        // column behind it, `t` does not, and the statement must write into
        // the first under its own name and leave the second out entirely
        // rather than into a column literally called "t".
        let result = QueryResult {
            columns: vec![
                Column {
                    name: "ident".into(),
                    data_type: Some("int4".into()),
                },
                column("t"),
            ],
            rows: rows(vec![vec![Some("7".into()), Some("2024-01-01".into())]]),
            ..QueryResult::default()
        };
        let edit = EditTarget {
            schema: "public".into(),
            table: "accounts".into(),
            columns: vec![Some("id".into()), None],
            keys: vec![0],
            ..Default::default()
        };

        assert_eq!(
            render_rows_as(FixedCopy::InsertSql, Engine::Postgres, Some(&edit), &result),
            "INSERT INTO \"public\".\"accounts\" (\"id\") VALUES (7);\n"
        );
    }

    #[test]
    fn insert_sql_writes_a_fetched_binary_value_as_its_engines_own_literal() {
        // MySQL renders a fetched blob as `0xABCD` and SQLite as `x'ABCD'`
        // (see `mysql::render`, `sqlite::render`); quoting either back as a
        // string is what makes the statement store ASCII text instead of
        // bytes. SQL Server's `0x…` already round-trips through `quote_value`.
        let result = QueryResult {
            columns: vec![Column {
                name: "data".into(),
                data_type: Some("blob".into()),
            }],
            rows: rows(vec![vec![Some("0xABCD".into())]]),
            ..QueryResult::default()
        };
        let edit = edit_target(&["data"]);

        assert_eq!(
            render_rows_as(FixedCopy::InsertSql, Engine::MySql, Some(&edit), &result),
            "INSERT INTO `public`.`notes` (`data`) VALUES (0xABCD);\n"
        );

        let result = QueryResult {
            columns: vec![Column {
                name: "data".into(),
                data_type: Some("blob".into()),
            }],
            rows: rows(vec![vec![Some("x'ABCD'".into())]]),
            ..QueryResult::default()
        };
        assert_eq!(
            render_rows_as(FixedCopy::InsertSql, Engine::Sqlite, Some(&edit), &result),
            "INSERT INTO \"public\".\"notes\" (\"data\") VALUES (x'ABCD');\n"
        );
    }

    #[test]
    fn a_literal_says_what_the_engines_driver_fetched() {
        let literal = |engine, value, data_type: &str| {
            let column = Column {
                name: "c".into(),
                data_type: Some(data_type.into()),
            };
            insert_literal(engine, Some(value), &column, false)
        };

        assert_eq!(literal(Engine::MySql, "0xA5", "bit"), "0xA5");
        assert_eq!(literal(Engine::MariaDb, "0x0001", "geometry"), "0x0001");
        assert_eq!(literal(Engine::MySql, "0x", "varbinary"), "x''");
        assert_eq!(literal(Engine::SqlServer, "0x", "varbinary"), "0x");
        assert_eq!(literal(Engine::MySql, "0xA5", "varchar"), "'0xA5'");
        assert_eq!(literal(Engine::DuckDb, "00ff", "blob"), "unhex('00ff')");
        assert_eq!(literal(Engine::DuckDb, "00ff", "varchar"), "'00ff'");
    }

    #[test]
    fn a_nul_is_escaped_where_the_engine_reads_escapes() {
        let column = Column {
            name: "c".into(),
            data_type: Some("char".into()),
        };
        assert_eq!(
            insert_literal(Engine::MySql, Some("a\0b\\0"), &column, false),
            r"'a\0b\\0'"
        );
    }

    #[test]
    fn a_comma_a_quote_and_a_newline_each_get_escaped() {
        let result = QueryResult {
            columns: vec![column("a")],
            rows: rows(vec![
                vec![Some("has,comma".into())],
                vec![Some("has\"quote".into())],
                vec![Some("has\nnewline".into())],
            ]),
            ..QueryResult::default()
        };

        let text = render(Format::Csv, &result);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[1], "\"has,comma\"");
        assert_eq!(lines[2], "\"has\"\"quote\"");
        assert_eq!(lines[3], "\"has");
        assert_eq!(lines[4], "newline\"");
    }

    #[test]
    fn null_is_an_empty_field_but_an_empty_string_is_quoted() {
        let result = QueryResult {
            columns: vec![column("a")],
            rows: rows(vec![vec![None], vec![Some(String::new())]]),
            ..QueryResult::default()
        };

        let text = render(Format::Csv, &result);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "\"\"");
    }

    #[test]
    fn a_column_name_needing_quotes_is_quoted_in_the_header() {
        let result = QueryResult {
            columns: vec![column("a,b")],
            ..QueryResult::default()
        };

        assert_eq!(render(Format::Csv, &result).lines().next(), Some("\"a,b\""));
    }

    #[test]
    fn an_empty_result_set_still_renders_a_header_and_no_panic() {
        let result = QueryResult {
            columns: vec![column("a"), column("b")],
            ..QueryResult::default()
        };

        assert_eq!(render(Format::Csv, &result), "a,b\n");
    }

    #[test]
    fn zero_columns_and_zero_rows_do_not_panic() {
        assert_eq!(render(Format::Csv, &QueryResult::default()), "\n");
    }

    #[test]
    fn json_renders_null_as_null_never_as_the_string_null() {
        let result = QueryResult {
            columns: vec![column("a")],
            rows: rows(vec![vec![None]]),
            ..QueryResult::default()
        };

        let text = render(Format::Json, &result);
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["a"], serde_json::Value::Null);
        assert!(!text.contains("\"NULL\""));
    }

    #[test]
    fn a_missing_field_is_left_out_of_the_json_and_a_null_is_kept() {
        let result = QueryResult {
            columns: vec![column("email"), column("phone")],
            rows: rows(vec![vec![None, None]]),
            cell_types: vec![vec![MISSING, "null"]],
            ..QueryResult::default()
        };
        let expected = serde_json::json!([{ "phone": null }]);
        for text in [
            render(Format::Json, &result),
            render_rows_as(FixedCopy::Json, Engine::MongoDb, None, &result),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed, expected, "{text}");
        }
    }

    fn inserts_file(target: &InsertTarget, result: &QueryResult) -> String {
        let mut writer = writer(Format::Inserts, Engine::Postgres, target, &result.columns);
        writer.rows(&result.rows, &[]).unwrap();
        String::from_utf8(writer.finish().unwrap()).unwrap()
    }

    #[test]
    fn review_escapes_are_independent_of_destination_sql_mode() {
        let target = InsertTarget {
            batch: true,
            ..InsertTarget::default()
        };
        for engine in [Engine::MySql, Engine::MariaDb] {
            let mut writer = writer(Format::Inserts, engine, &target, &[column("note")]);
            writer
                .rows(&rows(vec![vec![Some("a\\b\0李".into())]]), &[])
                .unwrap();
            let sql = String::from_utf8(writer.finish().unwrap()).unwrap();
            assert!(
                sql.contains("CONVERT(X'615C6200E69D8E' USING utf8mb4)"),
                "{sql}"
            );
        }
    }

    #[test]
    fn review_refuses_zero_auto_increment_keys() {
        let target = InsertTarget {
            numbered: vec!["id".into()],
            batch: true,
            ..InsertTarget::default()
        };
        for engine in [Engine::MySql, Engine::MariaDb] {
            let mut writer = writer(Format::Inserts, engine, &target, &[column("id")]);
            assert!(
                writer
                    .rows(&rows(vec![vec![Some("0".into())]]), &[])
                    .is_err()
            );
        }
    }

    #[test]
    fn review_batches_span_feed_boundaries_and_end_cleanly() {
        let target = InsertTarget {
            relation: Some(("public".into(), "notes".into())),
            batch: true,
            ..InsertTarget::default()
        };
        let mut writer = writer(
            Format::Inserts,
            Engine::Postgres,
            &target,
            &[column("note")],
        );
        let batch = rows(vec![vec![Some("it's".into())]; TABLE_COPY_BATCH + 1]);
        writer.rows(&batch[..1], &[]).unwrap();
        writer.rows(&batch[1..], &[]).unwrap();
        let text = String::from_utf8(writer.finish().unwrap()).unwrap();
        assert_eq!(text.matches("INSERT INTO").count(), 2);
        assert_eq!(text.matches("('it''s')").count(), TABLE_COPY_BATCH + 1);
        assert_eq!(text.matches(";\n").count(), 2);
        assert!(text.ends_with("('it''s');\n"));
    }

    #[test]
    fn a_file_of_inserts_holds_one_terminated_statement_a_row() {
        let result = QueryResult {
            columns: vec![column("id"), column("note")],
            rows: rows(vec![
                vec![Some("7".into()), Some("it's".into())],
                vec![Some("8".into()), None],
            ]),
            ..QueryResult::default()
        };
        let target = InsertTarget {
            relation: Some(("public".into(), "notes".into())),
            ..InsertTarget::default()
        };
        assert_eq!(
            inserts_file(&target, &result),
            "INSERT INTO \"public\".\"notes\" (\"id\", \"note\") VALUES ('7', 'it''s');\n\
             INSERT INTO \"public\".\"notes\" (\"id\", \"note\") VALUES ('8', NULL);\n"
        );
    }

    #[test]
    fn sources_that_no_longer_line_up_fall_back_to_the_columns_own_names() {
        let result = QueryResult {
            columns: vec![column("a"), column("b")],
            rows: rows(vec![vec![Some("1".into()), Some("2".into())]]),
            ..QueryResult::default()
        };
        let target = InsertTarget {
            columns: Some(vec![("only".into(), Some("only".into()))]),
            ..InsertTarget::default()
        };
        assert_eq!(
            inserts_file(&target, &result),
            "INSERT INTO table_name (\"a\", \"b\") VALUES ('1', '2');\n"
        );
    }

    fn file_of(engine: Engine, target: &InsertTarget, rows_written: &[Row]) -> String {
        let columns = [column("id"), column("note"), column("twice")];
        let mut writer = writer(Format::Inserts, engine, target, &columns);
        for row in rows_written {
            writer.rows(std::slice::from_ref(row), &[]).unwrap();
        }
        String::from_utf8(writer.finish().unwrap()).unwrap()
    }

    fn definition(name: &str, data_type: &str, default: &str) -> ColumnDefinition {
        ColumnDefinition {
            choices: Vec::new(),
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
            default: Some(default.into()),
            comment: None,
        }
    }

    fn sources(pairs: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        pairs
            .iter()
            .map(|(name, source)| (name.to_string(), source.map(str::to_string)))
            .collect()
    }

    fn numbered_target(engine: Engine, identity: &str, computed: &str) -> InsertTarget {
        InsertTarget {
            relation: Some(("s".into(), "t".into())),
            ..InsertTarget::default()
        }
        .knowing(
            engine,
            &[
                definition("id", "int", identity),
                definition("note", "text", ""),
                definition("twice", "int", computed),
            ],
        )
    }

    #[test]
    fn a_sql_server_file_switches_identity_insert_around_its_rows() {
        let target = numbered_target(Engine::SqlServer, "IDENTITY(1,1)", "AS ([id]*(2))");
        let two = rows(vec![
            vec![Some("3".into()), Some("a".into()), Some("6".into())],
            vec![Some("5".into()), None, Some("10".into())],
        ]);
        assert_eq!(
            file_of(Engine::SqlServer, &target, &two),
            "SET IDENTITY_INSERT \"s\".\"t\" ON;\n\
             INSERT INTO \"s\".\"t\" (\"id\", \"note\") VALUES (N'3', N'a');\n\
             INSERT INTO \"s\".\"t\" (\"id\", \"note\") VALUES (N'5', NULL);\n\
             SET IDENTITY_INSERT \"s\".\"t\" OFF;\n"
        );
        assert_eq!(file_of(Engine::SqlServer, &target, &[]), "");

        let plain = numbered_target(Engine::SqlServer, "", "");
        assert!(!file_of(Engine::SqlServer, &plain, &two).contains("IDENTITY_INSERT"));
    }

    #[test]
    fn a_rowversion_is_left_out_as_a_computed_column_is() {
        let target = InsertTarget::default()
            .knowing(Engine::SqlServer, &[definition("twice", "timestamp", "")]);
        assert_eq!(target.computed, ["twice"]);
        assert!(target.numbered.is_empty());
    }

    #[test]
    fn postgres_overrides_only_an_identity_it_writes_and_that_refuses_values() {
        let row = rows(vec![vec![Some("3".into()), None, Some("6".into())]]);
        let target = numbered_target(
            Engine::Postgres,
            "GENERATED ALWAYS AS IDENTITY",
            "GENERATED ALWAYS AS ((id * 2)) STORED",
        );
        assert_eq!(
            file_of(Engine::Postgres, &target, &row),
            "INSERT INTO \"s\".\"t\" (\"id\", \"note\") OVERRIDING SYSTEM VALUE \
             VALUES ('3', NULL);\n"
        );
        let by_default = numbered_target(Engine::Postgres, "GENERATED BY DEFAULT AS IDENTITY", "");
        assert_eq!(
            file_of(Engine::Postgres, &by_default, &row),
            "INSERT INTO \"s\".\"t\" (\"id\", \"note\", \"twice\") \
             VALUES ('3', NULL, '6');\n"
        );
        let elsewhere = InsertTarget {
            columns: Some(sources(&[
                ("id", None),
                ("note", Some("note")),
                ("twice", Some("twice")),
            ])),
            computed: vec!["twice".into()],
            numbered: vec!["id".into()],
            ..target
        };
        assert_eq!(
            file_of(Engine::Postgres, &elsewhere, &row),
            "INSERT INTO \"s\".\"t\" (\"note\") VALUES (NULL);\n"
        );
    }

    #[test]
    fn an_auto_increment_keeps_its_value_with_nothing_said_and_a_computed_column_goes() {
        let target = numbered_target(
            Engine::MySql,
            "AUTO_INCREMENT",
            "GENERATED ALWAYS AS (`id` * 2)",
        );
        let row = rows(vec![vec![Some("3".into()), None, Some("6".into())]]);
        assert_eq!(
            file_of(Engine::MySql, &target, &row),
            "INSERT INTO `s`.`t` (`id`, `note`) VALUES ('3', NULL);\n"
        );
    }

    #[test]
    fn sources_of_a_result_reordered_since_fall_back_to_the_columns_own_names() {
        let result = QueryResult {
            columns: vec![column("id"), column("b"), column("a")],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("beta".into()),
                Some("alpha".into()),
            ]]),
            ..QueryResult::default()
        };
        let target = InsertTarget {
            columns: Some(sources(&[
                ("id", Some("id")),
                ("a", Some("a")),
                ("b", Some("b")),
            ])),
            ..InsertTarget::default()
        };
        assert_eq!(
            inserts_file(&target, &result),
            "INSERT INTO table_name (\"id\", \"b\", \"a\") VALUES ('1', 'beta', 'alpha');\n"
        );
    }

    #[test]
    fn a_sql_server_identity_with_no_source_goes_by_its_own_name() {
        let result = QueryResult {
            columns: vec![column("code"), column("SEQ"), column("doubled")],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("7".into()),
                Some("2".into()),
            ]]),
            ..QueryResult::default()
        };
        let target = |engine, numbered: &str| {
            let names = result.columns.iter().map(|column| column.name.as_str());
            InsertTarget {
                relation: Some(("s".into(), "t".into())),
                columns: Some(sources(
                    &names
                        .map(|name| (name, (name == "code").then_some("code")))
                        .collect::<Vec<_>>(),
                )),
                ..InsertTarget::default()
            }
            .knowing(engine, &[definition("seq", "int", numbered)])
        };
        let file = |engine, numbered| {
            let mut writer = writer(
                Format::Inserts,
                engine,
                &target(engine, numbered),
                &result.columns,
            );
            writer.rows(&result.rows, &[]).unwrap();
            String::from_utf8(writer.finish().unwrap()).unwrap()
        };

        assert_eq!(
            file(Engine::SqlServer, "IDENTITY(1,1)"),
            "SET IDENTITY_INSERT \"s\".\"t\" ON;\n\
             INSERT INTO \"s\".\"t\" (\"code\", \"seq\") VALUES (N'1', N'7');\n\
             SET IDENTITY_INSERT \"s\".\"t\" OFF;\n"
        );
        assert_eq!(
            file(Engine::Postgres, "GENERATED ALWAYS AS IDENTITY"),
            "INSERT INTO \"s\".\"t\" (\"code\") VALUES ('1');\n"
        );
    }

    #[test]
    fn a_result_is_matched_to_its_table_by_the_source_of_each_column() {
        let target = InsertTarget {
            columns: Some(sources(&[
                ("id", Some("twice")),
                ("note", Some("note")),
                ("twice", Some("id")),
            ])),
            ..numbered_target(
                Engine::Postgres,
                "GENERATED ALWAYS AS IDENTITY",
                "GENERATED ALWAYS AS ((id * 2)) STORED",
            )
        };
        let row = rows(vec![vec![Some("6".into()), None, Some("3".into())]]);
        assert_eq!(
            file_of(Engine::Postgres, &target, &row),
            "INSERT INTO \"s\".\"t\" (\"note\", \"id\") OVERRIDING SYSTEM VALUE \
             VALUES (NULL, '3');\n"
        );
    }

    #[test]
    fn a_nul_in_text_is_pieced_together_where_a_literal_cannot_hold_one() {
        let spelled = |engine: Engine| engine.spec().text_around_breaks("a\0b", None, false);
        assert_eq!(
            spelled(Engine::SqlServer).as_deref(),
            Some("CAST(N'a' AS nvarchar(max)) + NCHAR(0) + N'b'")
        );
        assert_eq!(
            spelled(Engine::Sqlite).as_deref(),
            Some("'a' || char(0) || 'b'")
        );
        assert_eq!(
            spelled(Engine::DuckDb).as_deref(),
            Some("'a' || chr(0) || 'b'")
        );
        assert_eq!(spelled(Engine::Postgres), None);
        let postgres = Engine::Postgres.spec();
        assert_eq!(
            postgres.text_around_breaks("a\nb", None, true).as_deref(),
            Some("'a' || chr(10) || 'b'")
        );
        assert_eq!(postgres.text_around_breaks("a\nb", None, false), None);
        assert_eq!(
            Engine::Sqlite
                .spec()
                .text_around_breaks("plain", None, true),
            None
        );
    }

    #[test]
    fn a_line_break_in_text_stays_off_the_one_row_line() {
        let spelled = |engine: Engine| engine.spec().text_around_breaks("a\nb\r", None, true);
        assert_eq!(
            spelled(Engine::Sqlite).as_deref(),
            Some("'a' || char(10) || 'b' || char(13) || ''")
        );
        assert_eq!(
            spelled(Engine::SqlServer).as_deref(),
            Some("CAST(N'a' AS nvarchar(max)) + NCHAR(10) + N'b' + NCHAR(13) + N''")
        );
    }

    #[test]
    fn inserts_are_offered_where_there_is_somewhere_to_insert() {
        let none = InsertTarget::default();
        let table = InsertTarget {
            relation: Some(("main".into(), "t".into())),
            ..InsertTarget::default()
        };
        let key = |schema: &str| InsertTarget {
            relation: Some((schema.into(), "k".into())),
            ..InsertTarget::default()
        };
        // A SQL result with no table inserts into `table_name`.
        assert!(Format::Inserts.offered_on(Engine::Postgres, &none));
        assert!(!Format::Inserts.offered_on(Engine::MongoDb, &none));
        assert!(Format::Inserts.offered_on(Engine::MongoDb, &table));
        assert!(!Format::Inserts.offered_on(Engine::Redis, &none));
        assert!(!Format::Inserts.offered_on(Engine::Redis, &key("string")));
        assert!(Format::Inserts.offered_on(Engine::Redis, &key("hash")));
        assert!(Format::Csv.offered_on(Engine::Redis, &none));
        // The tab keeps INSERTs, and a result with no target writes TSV.
        assert_eq!(Format::Inserts.effective(Engine::Redis, &none), Format::Tsv);
        assert_eq!(
            Format::Inserts.effective(Engine::Redis, &key("list")),
            Format::Inserts
        );
    }

    #[test]
    fn a_redis_keys_result_falls_back_to_tsv() {
        let result = QueryResult {
            columns: vec![column("key"), column("type")],
            rows: rows(vec![vec![Some("user:1".into()), Some("hash".into())]]),
            ..QueryResult::default()
        };
        assert_eq!(
            Format::Inserts
                .render(Engine::Redis, &InsertTarget::default(), &result)
                .unwrap(),
            "key\ttype\nuser:1\thash\n"
        );
    }

    #[test]
    fn mongodb_inserts_follow_the_insert_form() {
        let columns = vec![column("_id"), column("name")];
        let two = rows(vec![
            vec![Some("1".into()), Some("Ana".into())],
            vec![Some("2".into()), None],
        ]);
        let types = vec![vec!["int", "string"], vec!["int", "null"]];
        let target = InsertTarget {
            relation: Some(("app".into(), "people".into())),
            ..InsertTarget::default()
        };
        let one = Format::Inserts
            .render_rows(
                Engine::MongoDb,
                &target,
                &columns,
                &two[..1],
                &types[..1],
                true,
            )
            .unwrap();
        let form = crate::mql::insert_row(
            "people",
            &[("_id", Some("1")), ("name", Some("Ana"))],
            &[
                ("_id".into(), "int".into()),
                ("name".into(), "string".into()),
            ],
        )
        .unwrap();
        assert_eq!(one, format!("{form}\n"));
        let many = Format::Inserts
            .render_rows(Engine::MongoDb, &target, &columns, &two, &types, true)
            .unwrap();
        assert!(
            many.starts_with("db.getCollection(\"people\").insertMany([{"),
            "{many}"
        );
        assert!(many.contains("\"name\": null"), "{many}");
        assert!(crate::mql::is_generated_write(many.trim_end()));
    }

    #[test]
    fn redis_inserts_follow_the_insert_form() {
        let columns = vec![column("field"), column("value")];
        let hash = rows(vec![vec![Some("a".into()), Some("1".into())]]);
        let target = |schema: &str| InsertTarget {
            relation: Some((schema.into(), "h".into())),
            ..InsertTarget::default()
        };
        let text = Format::Inserts
            .render_rows(Engine::Redis, &target("hash"), &columns, &hash, &[], true)
            .unwrap();
        let form = crate::redis_cmd::edit::insert_row(
            "hash",
            "h",
            &[("field", Some("a")), ("value", Some("1"))],
        )
        .unwrap();
        assert_eq!(text, format!("{form}\n"));
        assert!(text.starts_with("HSETNX "), "{text}");

        // An item the driver read as bytes goes back as those bytes, not as
        // the text of their spelling.
        let list_columns = vec![column("index"), column("value")];
        let binary = rows(vec![vec![Some("0".into()), Some("\"\\xff\"".into())]]);
        let tags = [vec![
            crate::redis_cmd::edit::INTEGER,
            crate::redis_cmd::edit::BYTES,
        ]];
        assert_eq!(
            Format::Inserts
                .render_rows(
                    Engine::Redis,
                    &target("list"),
                    &list_columns,
                    &binary,
                    &tags,
                    true
                )
                .unwrap(),
            "RPUSH h \"\\xff\"\n"
        );

        let list = rows(vec![vec![Some("0".into()), Some("x y".into())]]);
        assert_eq!(
            Format::Inserts
                .render_rows(
                    Engine::Redis,
                    &target("list"),
                    &list_columns,
                    &list,
                    &[],
                    true
                )
                .unwrap(),
            "RPUSH h \"x y\"\n"
        );
        let members = vec![column("member"), column("score")];
        let zset = rows(vec![vec![Some("m".into()), Some("1.5".into())]]);
        assert_eq!(
            Format::Inserts
                .render_rows(Engine::Redis, &target("zset"), &members, &zset, &[], true)
                .unwrap(),
            "ZADD h NX 1.5 m\n"
        );
        let one = vec![column("member")];
        let set = rows(vec![vec![Some("m".into())]]);
        assert_eq!(
            Format::Inserts
                .render_rows(Engine::Redis, &target("set"), &one, &set, &[], true)
                .unwrap(),
            "SADD h m\n"
        );
    }

    #[test]
    fn one_row_writes_every_value_as_the_engines_literal() {
        let columns = vec![
            Column {
                name: "id".into(),
                data_type: Some("int4".into()),
            },
            Column {
                name: "name".into(),
                data_type: Some("text".into()),
            },
            Column {
                name: "year".into(),
                data_type: Some("int4".into()),
            },
        ];
        let people = rows(vec![
            vec![Some("1".into()), Some("Ana".into()), Some("1990".into())],
            vec![Some("2".into()), Some("Andrea".into()), Some("1996".into())],
        ]);
        let text = |engine, rows: &[Row]| {
            Format::OneRow
                .render_rows(engine, &InsertTarget::default(), &columns, rows, &[], true)
                .unwrap()
        };
        assert_eq!(
            text(Engine::Postgres, &people),
            "1, 'Ana', 1990, 2, 'Andrea', 1996"
        );
        let nulls = rows(vec![vec![Some("1".into()), None, Some("5".into())]]);
        assert_eq!(text(Engine::Postgres, &nulls), "1, NULL, 5");
        assert_eq!(text(Engine::MongoDb, &nulls), "1, null, 5");
        assert_eq!(
            text(Engine::Redis, &people),
            "\"1\" \"Ana\" \"1990\" \"2\" \"Andrea\" \"1996\""
        );
        // Redis's own escapes, and bytes the driver spelled kept as spelled.
        let one = vec![column("v")];
        let redis = |values: Vec<Option<String>>, tags: Vec<Vec<&str>>| {
            let values = rows(values.into_iter().map(|value| vec![value]).collect());
            Format::OneRow
                .render_rows(
                    Engine::Redis,
                    &InsertTarget::default(),
                    &one,
                    &values,
                    &tags,
                    true,
                )
                .unwrap()
        };
        assert_eq!(
            redis(
                vec![Some("a\u{1}b".into()), Some("\"\\xff\"".into())],
                vec![vec!["string"], vec![crate::redis_cmd::edit::BYTES]],
            ),
            "\"a\\x01b\" \"\\xff\""
        );
        // One line however it is handed over.
        let mut writer = writer(
            Format::OneRow,
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
        );
        writer.rows(&people[..1], &[]).unwrap();
        writer.rows(&people[1..], &[]).unwrap();
        assert_eq!(
            String::from_utf8(writer.finish().unwrap()).unwrap(),
            "1, 'Ana', 1990, 2, 'Andrea', 1996"
        );
        assert!(!Format::OneRow.has_header(true));
    }

    #[test]
    fn one_row_keeps_a_value_with_a_line_break_on_one_line_on_every_engine() {
        // A quote, a backslash and both line breaks: each engine spells them
        // its own way, and none may leave a raw break in the line.
        let tricky = "a'b\\c\nd\re";
        let cases = [
            (
                Engine::Postgres,
                "'a''b\\c' || chr(10) || 'd' || chr(13) || 'e'",
            ),
            (Engine::MySql, "'a''b\\\\c\\nd\\re'"),
            (Engine::MariaDb, "'a''b\\\\c\\nd\\re'"),
            (
                Engine::Sqlite,
                "'a''b\\c' || char(10) || 'd' || char(13) || 'e'",
            ),
            (
                Engine::SqlServer,
                "CAST(N'a''b\\c' AS nvarchar(max)) + NCHAR(10) + N'd' + NCHAR(13) + N'e'",
            ),
            (
                Engine::Generic,
                "'a''b\\c' || chr(10) || 'd' || chr(13) || 'e'",
            ),
        ];
        let columns = vec![column("v")];
        let data = rows(vec![vec![Some(tricky.into())]]);
        for (engine, expected) in cases {
            let text = Format::OneRow
                .render_rows(engine, &InsertTarget::default(), &columns, &data, &[], true)
                .unwrap();
            assert_eq!(text, expected, "{engine:?}");
            assert!(!text.contains(['\n', '\r']), "{engine:?} split a line");
        }
        // The engines that do not write SQL have a line of their own.
        for engine in [Engine::MongoDb, Engine::Redis] {
            let text = Format::OneRow
                .render_rows(engine, &InsertTarget::default(), &columns, &data, &[], true)
                .unwrap();
            assert!(
                !text.contains(['\n', '\r']),
                "{engine:?} split a line: {text:?}"
            );
        }
        // Not asked to stay on one line, a MySQL-style literal keeps its breaks.
        let raw = Format::Inserts
            .render_rows(
                Engine::MySql,
                &InsertTarget::default(),
                &columns,
                &data,
                &[],
                true,
            )
            .unwrap();
        assert!(raw.contains("c\nd\re"), "{raw:?}");
    }

    #[test]
    fn a_header_is_a_choice_of_tsv_and_csv_alone() {
        let result = QueryResult {
            columns: vec![column("a")],
            rows: rows(vec![vec![Some("1".into())]]),
            ..QueryResult::default()
        };
        let text = |format: Format, header| {
            format
                .render_rows(
                    Engine::Postgres,
                    &InsertTarget::default(),
                    &result.columns,
                    &result.rows,
                    &[],
                    header,
                )
                .unwrap()
        };
        assert_eq!(text(Format::Tsv, true), "a\n1\n");
        assert_eq!(text(Format::Tsv, false), "1\n");
        assert_eq!(text(Format::Csv, false), "1\n");
        assert!(Format::Tsv.has_header(true) && !Format::Tsv.has_header(false));
        assert!(Format::Json.has_header(false) && Format::Markdown.has_header(false));
    }

    #[test]
    fn a_file_extension_names_another_format_only_when_it_is_a_known_one() {
        let path = |name: &str| std::path::PathBuf::from(name);
        let conflict =
            |format: Format, engine, name: &str| format.extension_conflict(engine, &path(name));
        assert_eq!(conflict(Format::Csv, Engine::Postgres, "rows.csv"), None);
        assert_eq!(conflict(Format::Csv, Engine::Postgres, "rows.CSV"), None);
        assert_eq!(
            conflict(Format::Csv, Engine::Postgres, "rows.json"),
            Some(Format::Json)
        );
        assert_eq!(conflict(Format::Csv, Engine::Postgres, "rows.txt"), None);
        assert_eq!(conflict(Format::Csv, Engine::Postgres, "rows"), None);
        assert_eq!(
            conflict(Format::Markdown, Engine::Postgres, "rows.sql"),
            Some(Format::Inserts)
        );
        assert_eq!(
            conflict(Format::Inserts, Engine::Postgres, "rows.sql"),
            None
        );
        assert_eq!(conflict(Format::Inserts, Engine::MongoDb, "rows.js"), None);
        assert_eq!(conflict(Format::Inserts, Engine::Redis, "rows.redis"), None);
        // One format whatever it is spelled, so there is nothing to warn of.
        assert_eq!(conflict(Format::Inserts, Engine::MongoDb, "rows.sql"), None);
        assert_eq!(Format::Markdown.extension_on(Engine::Postgres), "md");
        assert_eq!(Format::Inserts.extension_on(Engine::MongoDb), "js");
        assert_eq!(Format::Inserts.extension_on(Engine::Redis), "redis");
    }

    #[test]
    fn an_html_table_escapes_its_values_and_aligns_numbers_right() {
        let columns = vec![
            Column {
                name: "n".into(),
                data_type: Some("numeric".into()),
            },
            column("a<b"),
        ];
        let data = rows(vec![
            vec![Some("-1.5".into()), Some("x & y\nz".into())],
            vec![None, Some("漢字".into())],
        ]);
        let html = Format::Html
            .render_rows(
                Engine::Postgres,
                &InsertTarget::default(),
                &columns,
                &data,
                &[],
                true,
            )
            .unwrap();
        assert_eq!(
            html,
            "<meta charset=\"utf-8\">\n\
             <table border=\"1\" cellpadding=\"4\" style=\"border-collapse:collapse\">\n\
             <tr><th align=\"right\">n</th><th align=\"left\">a&lt;b</th></tr>\n\
             <tr><td align=\"right\">-1.5</td><td>x &amp; y<br>z</td></tr>\n\
             <tr><td align=\"right\">NULL</td><td>漢字</td></tr>\n\
             </table>\n"
        );
        assert_eq!(Format::Html.extension_on(Engine::Postgres), "html");
        let no_columns = Format::Html
            .render_rows(
                Engine::Postgres,
                &InsertTarget::default(),
                &[],
                &[],
                &[],
                true,
            )
            .unwrap();
        assert_eq!(no_columns, "");
        let huge = rows(vec![vec![
            Some("1".into()),
            Some("x".repeat(COPIED_ROWS_TEXT_LIMIT)),
        ]]);
        let refused = Format::Html.render_rows(
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
            &huge,
            &[],
            true,
        );
        assert!(refused.unwrap_err().contains("16 MiB"));
    }

    #[test]
    fn a_markdown_file_streams_without_padding_and_the_boxes_pad_from_a_spool() {
        let columns = vec![
            Column {
                name: "n".into(),
                data_type: Some("numeric".into()),
            },
            column("text"),
        ];
        let data = rows(vec![
            vec![Some("-1.5".into()), Some("a|b".into())],
            vec![None, Some("漢字".into())],
        ]);
        let text = |format: Format, chunks: &[&[Row]]| {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().to_path_buf();
            let mut writer = writer(format, Engine::Postgres, &InsertTarget::default(), &columns)
                .spooling_in(&dir);
            for chunk in chunks {
                writer.rows(chunk, &[]).unwrap();
            }
            let text = String::from_utf8(writer.finish().unwrap()).unwrap();
            let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
            assert!(left.is_empty(), "the spool is removed");
            text
        };
        assert_eq!(
            text(Format::Markdown, &[&data[..1], &data[1..]]),
            "| n | text |\n| ---: | --- |\n| -1.5 | a\\|b |\n| NULL | 漢字 |\n"
        );
        // The same table the clipboard pads, a line break after each line.
        for format in [Format::UnicodeTable, Format::AsciiTable] {
            let whole = format
                .render_rows(
                    Engine::Postgres,
                    &InsertTarget::default(),
                    &columns,
                    &data,
                    &[],
                    true,
                )
                .unwrap();
            assert_eq!(
                text(format, &[&data[..1], &data[1..]]),
                format!("{whole}\n")
            );
        }
    }

    #[test]
    fn a_table_file_past_sixteen_mib_is_written_whole_where_the_clipboard_refuses() {
        let value = "x".repeat(6 * 1024 * 1024);
        let columns = vec![column("v")];
        let data = rows(vec![
            vec![Some(value.clone())],
            vec![Some("y".into())],
            vec![Some(value.clone())],
            vec![Some(value)],
        ]);
        let refused = Format::UnicodeTable.render_rows(
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
            &data,
            &[],
            true,
        );
        assert!(refused.unwrap_err().contains("16 MiB"));

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let mut writer = writer(
            Format::UnicodeTable,
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
        )
        .spooling_in(&dir);
        for row in &data {
            writer.rows(std::slice::from_ref(row), &[]).unwrap();
        }
        let text = String::from_utf8(writer.finish().unwrap()).unwrap();
        assert!(text.len() > COPIED_ROWS_TEXT_LIMIT);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(
            lines
                .iter()
                .all(|line| line.chars().count() == lines[0].chars().count())
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_dropped_table_writer_removes_its_spool() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let columns = vec![column("a")];
        let mut writer = writer(
            Format::AsciiTable,
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
        )
        .spooling_in(&dir);
        writer
            .rows(&rows(vec![vec![Some("1".into())]]), &[])
            .unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(writer);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_cancel_stops_the_tables_second_pass_and_removes_its_spool() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let columns = vec![column("a")];
        let mut writer = writer(
            Format::UnicodeTable,
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
        )
        .spooling_in(&dir);
        writer
            .rows(
                &rows(vec![vec![Some("1".into())], vec![Some("2".into())]]),
                &[],
            )
            .unwrap();
        let error = writer.finish_unless(&|| true).expect_err("stopped");
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn insert_sql_is_offered_only_where_the_server_reads_sql() {
        assert!(FixedCopy::InsertSql.offered_on(Engine::Postgres));
        assert!(!FixedCopy::InsertSql.offered_on(Engine::MongoDb));
        assert!(FixedCopy::Json.offered_on(Engine::MongoDb));
    }

    #[test]
    fn duplicate_column_names_both_survive_the_json_round_trip() {
        let result = QueryResult {
            columns: vec![column("id"), column("id")],
            rows: rows(vec![vec![Some("7".into()), Some("8".into())]]),
            ..QueryResult::default()
        };

        let text = render(Format::Json, &result);
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["id"], "7");
        assert_eq!(parsed[0]["id_2"], "8");
    }

    #[test]
    fn a_duplicate_key_skips_over_a_suffix_that_is_already_a_real_column() {
        let result = QueryResult {
            columns: vec![column("id"), column("id_2"), column("id")],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("2".into()),
                Some("3".into()),
            ]]),
            ..QueryResult::default()
        };

        let text = render(Format::Json, &result);
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["id"], "1");
        assert_eq!(parsed[0]["id_2"], "2");
        assert_eq!(parsed[0]["id_3"], "3");
    }

    /// The same collision the other way round, which is the one a left-to-right
    /// walk gets wrong: the real `id_2` has not been reached yet when the
    /// repeated `id` is looking for a name.
    #[test]
    fn a_real_column_keeps_its_name_from_a_duplicate_that_comes_before_it() {
        let result = QueryResult {
            columns: vec![column("id"), column("id"), column("id_2")],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("2".into()),
                Some("3".into()),
            ]]),
            ..QueryResult::default()
        };

        let text = render(Format::Json, &result);
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed[0]["id"], "1");
        assert_eq!(parsed[0]["id_3"], "2");
        assert_eq!(parsed[0]["id_2"], "3");
    }

    #[test]
    fn repeated_json_keys_resume_after_gaps_for_each_name() {
        let columns = ["a", "a", "a_2", "a_2", "a", "a_4", "a_2_2", "a"].map(column);
        assert_eq!(
            json_keys(&columns),
            ["a", "a_3", "a_2", "a_2_3", "a_5", "a_4", "a_2_2", "a_6"]
        );
    }

    #[test]
    fn json_key_order_matches_column_order() {
        let result = QueryResult {
            columns: vec![column("z"), column("a"), column("m")],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("2".into()),
                Some("3".into()),
            ]]),
            ..QueryResult::default()
        };

        let text = render(Format::Json, &result);
        let z = text.find("\"z\"").unwrap();
        let a = text.find("\"a\"").unwrap();
        let m = text.find("\"m\"").unwrap();
        assert!(z < a && a < m);
    }

    /// What JSON export wrote when it built a `Value` and pretty-printed it
    /// whole, kept as the reference the streamed spelling has to match.
    fn pretty_printed(columns: &[Column], rows: &[Row], cell_types: &[Vec<&str>]) -> String {
        let keys = json_keys(columns);
        let rows = rows
            .iter()
            .enumerate()
            .map(|(row_ix, row)| {
                let types = cell_types.get(row_ix);
                let mut object = serde_json::Map::new();
                for (col_ix, (key, cell)) in keys.iter().zip(row.iter()).enumerate() {
                    if types.and_then(|types| types.get(col_ix)) == Some(&MISSING) {
                        continue;
                    }
                    object.insert(key.clone(), serde_json::Value::from(cell));
                }
                serde_json::Value::Object(object)
            })
            .collect::<Vec<_>>();
        serde_json::to_string_pretty(&rows).unwrap() + "\n"
    }

    #[test]
    fn the_json_writer_matches_serde_jsons_own_pretty_print() {
        let cases = vec![
            (Vec::new(), Vec::new(), Vec::new()),
            (vec![column("a")], Vec::new(), Vec::new()),
            (Vec::new(), rows(vec![vec![], vec![]]), Vec::new()),
            (
                vec![
                    column("id"),
                    column("id"),
                    column("id_2"),
                    column("q\"uote"),
                ],
                rows(vec![
                    vec![
                        Some("1".into()),
                        None,
                        Some("tab\tline\nend\u{1}".into()),
                        Some("\\ \"é\" 🙂 </script>".into()),
                    ],
                    vec![Some(String::new()), Some("2".into()), None, None],
                ]),
                Vec::new(),
            ),
            (
                vec![column("email"), column("phone")],
                rows(vec![
                    vec![None, None],
                    vec![Some("a@b".into()), None],
                    vec![None, Some("5".into())],
                ]),
                vec![
                    vec![MISSING, MISSING],
                    vec!["string", "null"],
                    vec![MISSING, "int"],
                ],
            ),
        ];
        for (columns, rows, cell_types) in cases {
            let expected = pretty_printed(&columns, &rows, &cell_types);
            assert_eq!(
                render_rows(Format::Json, &columns, &rows, &cell_types),
                expected
            );
            // Handed over one row at a time, as an export streams them.
            let mut writer = writer(
                Format::Json,
                Engine::Postgres,
                &InsertTarget::default(),
                &columns,
            );
            for (row_ix, row) in rows.iter().enumerate() {
                writer
                    .rows(
                        std::slice::from_ref(row),
                        cell_types.get(row_ix..=row_ix).unwrap_or_default(),
                    )
                    .unwrap();
            }
            assert_eq!(
                String::from_utf8(writer.finish().unwrap()).unwrap(),
                expected
            );
            let compact = Writer::with_shape(Vec::new(), Shape::json(&columns, &COMPACT_JSON));
            let parsed: serde_json::Value = serde_json::from_str(&expected).unwrap();
            assert_eq!(
                rendered(compact, &rows, &cell_types),
                serde_json::to_string(&parsed).unwrap()
            );
        }
    }

    #[test]
    fn csv_written_in_batches_is_the_csv_rendered_at_once() {
        let columns = vec![column("a,b"), column("c")];
        let rows = rows(vec![
            vec![Some("x\"y".into()), None],
            vec![Some(String::new()), Some("line\r\nbreak".into())],
        ]);
        let mut writer = writer(
            Format::Csv,
            Engine::Postgres,
            &InsertTarget::default(),
            &columns,
        );
        writer.rows(&rows[..1], &[]).unwrap();
        writer.rows(&rows[1..], &[]).unwrap();
        assert_eq!(
            String::from_utf8(writer.finish().unwrap()).unwrap(),
            "\"a,b\",c\n\"x\"\"y\",\n\"\",\"line\r\nbreak\"\n"
        );
    }

    #[test]
    fn an_empty_result_set_renders_an_empty_json_array() {
        assert_eq!(render(Format::Json, &QueryResult::default()), "[]\n");
    }

    #[test]
    fn tsv_quotes_a_tab_but_leaves_a_comma_bare() {
        let result = QueryResult {
            columns: vec![column("a"), column("b")],
            rows: rows(vec![vec![
                Some("has\ttab".into()),
                Some("has,comma".into()),
            ]]),
            ..QueryResult::default()
        };

        assert_eq!(
            render(Format::Tsv, &result),
            "a\tb\n\"has\ttab\"\thas,comma\n"
        );
    }

    /// Columns and rows holding every case the delimited quoting rules tell
    /// apart: NULL against an empty string, quotes, both delimiters, CR, LF
    /// and text past ASCII, in names as well as values.
    fn golden_fixture() -> (Vec<Column>, Vec<Row>) {
        let columns = vec![column("id"), column("NULL"), column("a,b"), column("note")];
        let rows = rows(vec![
            vec![
                Some("1".into()),
                None,
                Some(String::new()),
                Some("plain".into()),
            ],
            vec![
                Some("2".into()),
                Some("say \"hi\"".into()),
                Some("a,b".into()),
                Some("line1\nline2".into()),
            ],
            vec![
                Some("3".into()),
                Some("cr\rx".into()),
                Some("tab\there".into()),
                Some("ünïcödé 日本".into()),
            ],
        ]);
        (columns, rows)
    }

    /// The bytes an export to a file writes, as `file_writer` builds its
    /// writer, before anything is asked of it beyond the format.
    fn file_bytes(format: Format, columns: &[Column], rows: &[Row]) -> String {
        let mut writer = format
            .writer(
                Vec::new(),
                Engine::Postgres,
                &InsertTarget::default(),
                columns,
                true,
            )
            .unwrap()
            .refusing_nul();
        writer.rows(rows, &[]).unwrap();
        String::from_utf8(writer.finish().unwrap()).unwrap()
    }

    /// What 0.8.2 wrote, byte for byte. Export options must leave a file
    /// written at their defaults exactly this, since scripts read these files.
    const GOLDEN_CSV: &str = "id,NULL,\"a,b\",note\n\
        1,,\"\",plain\n\
        2,\"say \"\"hi\"\"\",\"a,b\",\"line1\nline2\"\n\
        3,\"cr\rx\",tab\there,ünïcödé 日本\n";
    const GOLDEN_TSV: &str = "id\tNULL\ta,b\tnote\n\
        1\t\t\"\"\tplain\n\
        2\t\"say \"\"hi\"\"\"\ta,b\t\"line1\nline2\"\n\
        3\t\"cr\rx\"\t\"tab\there\"\tünïcödé 日本\n";

    #[test]
    fn default_options_write_the_bytes_0_8_2_wrote() {
        let (columns, rows) = golden_fixture();
        assert_eq!(file_bytes(Format::Csv, &columns, &rows), GOLDEN_CSV);
        assert_eq!(file_bytes(Format::Tsv, &columns, &rows), GOLDEN_TSV);
        // No rows: the header alone. No columns either: one empty line.
        let header = |golden: &str| golden.split_inclusive('\n').next().unwrap().to_string();
        assert_eq!(file_bytes(Format::Csv, &columns, &[]), header(GOLDEN_CSV));
        assert_eq!(file_bytes(Format::Tsv, &columns, &[]), header(GOLDEN_TSV));
        assert_eq!(file_bytes(Format::Csv, &[], &[]), "\n");
        assert_eq!(file_bytes(Format::Tsv, &[], &[]), "\n");
    }

    #[test]
    fn the_default_delimited_options_are_what_0_8_2_wrote() {
        let options = Delimited::default();
        assert_eq!(
            options,
            Delimited {
                delimiter: ',',
                header: true,
                null: String::new(),
                quote: Quoting::AsNeeded,
                line_end: LineEnd::Lf,
            }
        );
        assert!(options.is_default());
        assert_eq!(options.check(), Ok(()));
    }

    #[test]
    fn any_change_from_the_defaults_is_not_default() {
        let changed = [
            Delimited {
                delimiter: ';',
                ..Delimited::default()
            },
            Delimited {
                header: false,
                ..Delimited::default()
            },
            Delimited {
                null: "NULL".into(),
                ..Delimited::default()
            },
            Delimited {
                quote: Quoting::All,
                ..Delimited::default()
            },
            Delimited {
                line_end: LineEnd::CrLf,
                ..Delimited::default()
            },
        ];
        for options in changed {
            assert!(!options.is_default(), "{options:?}");
        }
    }

    #[test]
    fn tsv_keeps_its_tab_and_every_other_choice() {
        let options = Delimited {
            delimiter: '|',
            header: false,
            null: "\\N".into(),
            quote: Quoting::All,
            line_end: LineEnd::CrLf,
        };
        assert_eq!(
            options.for_format(Format::Tsv),
            Delimited {
                delimiter: '\t',
                ..options.clone()
            }
        );
        assert_eq!(options.for_format(Format::Csv), options);
        assert_eq!(Delimited::default().for_format(Format::Tsv).delimiter, '\t');
    }

    #[test]
    fn a_delimiter_that_would_break_a_field_or_a_line_is_refused() {
        let with = |delimiter| {
            Delimited {
                delimiter,
                ..Delimited::default()
            }
            .check()
        };
        assert_eq!(with('"'), Err("The delimiter cannot be a double quote."));
        for delimiter in ['\r', '\n', '\0'] {
            assert_eq!(
                with(delimiter),
                Err("The delimiter cannot be a line break or NUL."),
                "{delimiter:?}"
            );
        }
        assert_eq!(
            with('\u{feff}'),
            Err("The delimiter cannot be a byte-order mark.")
        );
        for delimiter in [',', ';', '\t', '|', '^', 'a', ' ', '§', '\u{200b}'] {
            assert_eq!(with(delimiter), Ok(()), "{delimiter:?}");
        }
    }

    #[test]
    fn null_text_that_would_not_read_back_as_null_is_refused() {
        let with = |delimiter, null: &str| {
            Delimited {
                delimiter,
                null: null.into(),
                ..Delimited::default()
            }
            .check()
        };
        for null in ["a\"b", "a\tb", "a\nb", "a\rb", "a\0b", "\""] {
            assert_eq!(
                with(',', null),
                Err("The NULL text cannot contain quotes, tabs, line breaks or NUL."),
                "{null:?}"
            );
        }
        for (delimiter, null) in [(',', "a,b"), (';', "N;A"), ('|', "|"), ('§', "x§")] {
            assert_eq!(
                with(delimiter, null),
                Err("The NULL text cannot contain the delimiter."),
                "{delimiter:?} {null:?}"
            );
        }
        // Import Rows matches its NULL word trimmed, so a word with spaces
        // around it could never be told apart from the word without them.
        for null in [" NULL", "NULL ", " "] {
            assert_eq!(
                with(',', null),
                Err("The NULL text cannot start or end with a space."),
                "{null:?}"
            );
        }
        for null in ["\u{feff}", "\u{feff}NULL"] {
            assert_eq!(
                with(',', null),
                Err("The NULL text cannot start with a byte-order mark."),
                "{null:?}"
            );
        }
        for null in [
            "",
            "NULL",
            "\\N",
            "(null)",
            "n/a",
            "NO VALUE",
            "日本",
            "N\u{feff}",
        ] {
            assert_eq!(with(',', null), Ok(()), "{null:?}");
        }
        // A delimiter a word holds is fine where the word is not written.
        assert_eq!(with(';', "a,b"), Ok(()));
    }

    #[test]
    fn line_endings_and_quoting_name_themselves_for_the_settings_file() {
        assert_eq!(LineEnd::Lf.bytes(), b"\n");
        assert_eq!(LineEnd::CrLf.bytes(), b"\r\n");
        assert_eq!(LineEnd::Lf.slug(), "lf");
        assert_eq!(LineEnd::CrLf.slug(), "crlf");
        assert_eq!(Quoting::AsNeeded.slug(), "as-needed");
        assert_eq!(Quoting::All.slug(), "all");
    }

    /// [`file_bytes`] with the user's options, given as a file export gives
    /// them: after the writer is made.
    fn delimited_bytes(
        format: Format,
        options: &Delimited,
        columns: &[Column],
        rows: &[Row],
    ) -> String {
        let mut writer = format
            .writer(
                Vec::new(),
                Engine::Postgres,
                &InsertTarget::default(),
                columns,
                true,
            )
            .unwrap()
            .refusing_nul()
            .delimited(options.for_format(format));
        writer.rows(rows, &[]).unwrap();
        String::from_utf8(writer.finish().unwrap()).unwrap()
    }

    fn options(delimiter: char, null: &str, quote: Quoting, line_end: LineEnd) -> Delimited {
        Delimited {
            delimiter,
            header: true,
            null: null.into(),
            quote,
            line_end,
        }
    }

    #[test]
    fn every_record_holds_one_field_per_column_whatever_the_options() {
        let (columns, rows) = golden_fixture();
        for options in [
            Delimited::default(),
            options(';', "", Quoting::AsNeeded, LineEnd::Lf),
            options('|', "NULL", Quoting::All, LineEnd::CrLf),
            options('\t', "\\N", Quoting::AsNeeded, LineEnd::CrLf),
            options('§', "NULL", Quoting::AsNeeded, LineEnd::Lf),
        ] {
            let text = delimited_bytes(Format::Csv, &options, &columns, &rows);
            let records = crate::import_rows::records(&text, options.delimiter, '"', 1).unwrap();
            assert_eq!(records.len(), rows.len() + 1, "{options:?}");
            for record in records {
                assert_eq!(record.fields.len(), columns.len(), "{options:?}");
            }
        }
    }

    #[test]
    fn null_is_written_bare_and_an_empty_string_in_quotes() {
        let (columns, rows) = golden_fixture();
        let first_row = |options: &Delimited| {
            delimited_bytes(Format::Csv, options, &columns, &rows[..1])
                .split_inclusive('\n')
                .nth(1)
                .unwrap()
                .to_string()
        };
        assert_eq!(
            first_row(&options(';', "", Quoting::AsNeeded, LineEnd::Lf)),
            "1;;\"\";plain\n"
        );
        assert_eq!(
            first_row(&options(';', "NULL", Quoting::AsNeeded, LineEnd::Lf)),
            "1;NULL;\"\";plain\n"
        );
        assert_eq!(
            first_row(&options(';', "NULL", Quoting::All, LineEnd::Lf)),
            "\"1\";NULL;\"\";\"plain\"\n"
        );
        assert_eq!(
            first_row(&options(',', "", Quoting::All, LineEnd::Lf)),
            "\"1\",,\"\",\"plain\"\n"
        );
    }

    #[test]
    fn quote_all_quotes_every_name_and_every_value() {
        let (columns, rows) = golden_fixture();
        let all = options(',', "", Quoting::All, LineEnd::Lf);
        assert_eq!(
            delimited_bytes(Format::Csv, &all, &columns, &rows),
            "\"id\",\"NULL\",\"a,b\",\"note\"\n\
             \"1\",,\"\",\"plain\"\n\
             \"2\",\"say \"\"hi\"\"\",\"a,b\",\"line1\nline2\"\n\
             \"3\",\"cr\rx\",\"tab\there\",\"ünïcödé 日本\"\n"
        );
        assert_eq!(
            delimited_bytes(Format::Tsv, &all, &columns, &rows[..1]),
            "\"id\"\t\"NULL\"\t\"a,b\"\t\"note\"\n\"1\"\t\t\"\"\t\"plain\"\n"
        );
    }

    #[test]
    fn a_value_that_reads_as_the_null_text_is_quoted() {
        let columns = vec![column("a")];
        let rows = rows(vec![
            vec![Some("NULL".into())],
            vec![Some(" NULL ".into())],
            vec![Some("null".into())],
            vec![None],
        ]);
        let null = options(',', "NULL", Quoting::AsNeeded, LineEnd::Lf);
        assert_eq!(
            delimited_bytes(Format::Csv, &null, &columns, &rows),
            "a\n\"NULL\"\n\" NULL \"\nnull\nNULL\n"
        );
        // A column named as the NULL text is quoted too, so that a file read
        // without a header does not take the name for a NULL.
        let (columns, _) = golden_fixture();
        assert_eq!(
            delimited_bytes(Format::Csv, &null, &columns, &[]),
            "id,\"NULL\",\"a,b\",note\n"
        );
        // With NULL as an empty field there is no word to mistake.
        assert_eq!(
            delimited_bytes(Format::Csv, &Delimited::default(), &columns, &[]),
            "id,NULL,\"a,b\",note\n"
        );
    }

    #[test]
    fn line_endings_end_every_line_and_leave_breaks_inside_values() {
        let (columns, rows) = golden_fixture();
        let crlf = options(',', "", Quoting::AsNeeded, LineEnd::CrLf);
        assert_eq!(
            delimited_bytes(Format::Csv, &crlf, &columns, &rows),
            "id,NULL,\"a,b\",note\r\n\
             1,,\"\",plain\r\n\
             2,\"say \"\"hi\"\"\",\"a,b\",\"line1\nline2\"\r\n\
             3,\"cr\rx\",tab\there,ünïcödé 日本\r\n"
        );
        assert_eq!(
            delimited_bytes(Format::Csv, &Delimited::default(), &columns, &rows),
            GOLDEN_CSV
        );
        assert_eq!(
            delimited_bytes(Format::Tsv, &Delimited::default(), &columns, &rows),
            GOLDEN_TSV
        );
    }

    #[test]
    fn without_a_header_the_file_starts_at_the_first_row() {
        let (columns, rows) = golden_fixture();
        let headless = Delimited {
            header: false,
            ..Delimited::default()
        };
        let body = GOLDEN_CSV.split_once('\n').unwrap().1;
        assert_eq!(
            delimited_bytes(Format::Csv, &headless, &columns, &rows),
            body
        );
        assert_eq!(delimited_bytes(Format::Csv, &headless, &columns, &[]), "");
        assert_eq!(delimited_bytes(Format::Csv, &headless, &[], &[]), "");
    }

    #[test]
    fn the_header_is_written_once_however_the_rows_are_handed_over() {
        let (columns, rows) = golden_fixture();
        let semicolon = options(';', "", Quoting::AsNeeded, LineEnd::Lf);
        let mut writer = Format::Csv
            .writer(
                Vec::new(),
                Engine::Postgres,
                &InsertTarget::default(),
                &columns,
                true,
            )
            .unwrap()
            .delimited(semicolon.clone());
        writer.rows(&[], &[]).unwrap();
        writer.rows(&rows[..1], &[]).unwrap();
        writer.rows(&[], &[]).unwrap();
        writer.rows(&rows[1..], &[]).unwrap();
        assert_eq!(
            String::from_utf8(writer.finish().unwrap()).unwrap(),
            delimited_bytes(Format::Csv, &semicolon, &columns, &rows)
        );
    }

    #[test]
    fn delimited_options_leave_every_other_format_as_it_was() {
        let (columns, rows) = golden_fixture();
        let custom = options(';', "NULL", Quoting::All, LineEnd::CrLf);
        for format in [
            Format::Json,
            Format::Inserts,
            Format::Markdown,
            Format::AsciiTable,
            Format::OneRow,
        ] {
            assert_eq!(
                delimited_bytes(format, &custom, &columns, &rows),
                file_bytes(format, &columns, &rows),
                "{format:?}"
            );
        }
    }

    /// Every combination of the options a user can pick, over delimiters that
    /// are ASCII, a tab, and past ASCII.
    fn option_grid() -> Vec<Delimited> {
        let mut grid = Vec::new();
        for delimiter in [',', ';', '\t', '|', '^', '§'] {
            for header in [true, false] {
                for null in ["", "NULL", "\\N"] {
                    for quote in [Quoting::AsNeeded, Quoting::All] {
                        for line_end in [LineEnd::Lf, LineEnd::CrLf] {
                            grid.push(Delimited {
                                delimiter,
                                header,
                                null: null.into(),
                                quote,
                                line_end,
                            });
                        }
                    }
                }
            }
        }
        grid
    }

    /// Values a delimited file can misread: each delimiter of the grid, quotes,
    /// line breaks, and text that looks like a NULL word. Laid out so each one
    /// is in every column, under names that need quoting themselves.
    fn adversarial_table() -> (Vec<Column>, Vec<Row>, Vec<Vec<Option<String>>>) {
        let values: Vec<Option<&str>> = vec![
            None,
            Some(""),
            Some("plain"),
            Some(" "),
            Some("a,b"),
            Some("a;b"),
            Some("a\tb"),
            Some("a|b"),
            Some("a^b"),
            Some("a§b"),
            Some("say \"hi\""),
            Some("\""),
            Some("line1\nline2"),
            Some("cr\rx"),
            Some("crlf\r\nx"),
            Some("NULL"),
            Some(" NULL "),
            Some("\\N"),
            Some("null"),
            Some("ünïcödé 日本"),
            Some("trailing,"),
            Some(",leading"),
        ];
        let columns = vec![column("plain"), column("NULL"), column("a,b;c|d^e§f")];
        let cells: Vec<Vec<Option<String>>> = (0..values.len())
            .map(|i| {
                (0..columns.len())
                    .map(|c| values[(i + c) % values.len()].map(str::to_string))
                    .collect()
            })
            .collect();
        let rows = rows(cells.clone());
        (columns, rows, cells)
    }

    /// Import Rows set up to read a file written with `options` back.
    fn import_options(options: &Delimited) -> crate::import_rows::Options {
        use crate::import_rows::{Delimiter, EmptyField, Format as ImportFormat, Options};
        Options {
            header: options.header,
            delimiter: Delimiter::Custom(options.delimiter),
            quote: '"',
            empty: EmptyField::Null,
            null_word: options.null.clone(),
            trim: false,
            ..Options::detected(ImportFormat::Csv, b"")
        }
    }

    #[test]
    fn every_option_combination_reads_back_through_import_rows() {
        use crate::import_rows::{Rule, Value, read, value};
        let (columns, rows, cells) = adversarial_table();
        let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
        for options in option_grid() {
            assert_eq!(options.check(), Ok(()), "{options:?}");
            let text = delimited_bytes(Format::Csv, &options, &columns, &rows);
            let import = import_options(&options);
            let table = read(text.as_bytes(), &import)
                .unwrap_or_else(|error| panic!("{options:?}: {error}"));
            assert!(
                table.problems.is_empty(),
                "{options:?}: {:?}",
                table.problems
            );
            if options.header {
                assert_eq!(table.columns, names, "{options:?}");
            }
            assert_eq!(table.rows.len(), cells.len(), "{options:?}");
            for (read_row, written) in table.rows.iter().zip(&cells) {
                let read_back: Vec<Option<String>> = read_row
                    .cells
                    .iter()
                    .map(|cell| {
                        match value(cell, &Rule::AsIs, &import, Some("text"), Engine::Postgres) {
                            Ok(Some(Value::Null)) => None,
                            Ok(Some(Value::Text(text))) => Some(text),
                            other => panic!("{options:?}: {cell:?} read as {other:?}"),
                        }
                    })
                    .collect();
                assert_eq!(&read_back, written, "{options:?}");
            }
        }
    }

    /// With no header, the file's first bytes are the first value, and Import
    /// Rows takes a leading U+FEFF there for a byte-order mark. That one value
    /// is quoted, so it reads back whole; the same value further in is not.
    #[test]
    fn a_headerless_file_keeps_a_first_value_that_starts_with_a_byte_order_mark() {
        use crate::import_rows::read;
        let columns = vec![column("a"), column("b")];
        let cells = vec![
            vec![Some("\u{feff}x".to_string()), Some("\u{feff}y".to_string())],
            vec![Some("\u{feff}z".to_string()), None],
        ];
        for format in [Format::Csv, Format::Tsv] {
            let options = Delimited {
                header: false,
                ..Delimited::default()
            }
            .for_format(format);
            let text = delimited_bytes(format, &options, &columns, &rows(cells.clone()));
            let d = options.delimiter;
            assert_eq!(text, format!("\"\u{feff}x\"{d}\u{feff}y\n\u{feff}z{d}\n"));
            let table = read(text.as_bytes(), &import_options(&options)).unwrap();
            assert_eq!(table.rows.len(), 2, "{format:?}");
            assert!(
                matches!(&table.rows[0].cells[0], crate::import_rows::Cell::Text { text, .. } if text == "\u{feff}x"),
                "{format:?}"
            );
        }
        // A header comes first, so nothing changes there, nor on the
        // clipboard, which no file is read from.
        let options = Delimited::default();
        let text = delimited_bytes(Format::Csv, &options, &columns, &rows(cells.clone()));
        assert_eq!(text, "a,b\n\u{feff}x,\u{feff}y\n\u{feff}z,\n");
        assert_eq!(
            render_rows(Format::Csv, &columns, &rows(cells), &[]),
            "a,b\n\u{feff}x,\u{feff}y\n\u{feff}z,\n"
        );
    }

    /// With a header the file starts with the first column's name. Written
    /// with options 0.8.2 did not have, one that starts with U+FEFF is quoted
    /// and reads back whole; written as 0.8.2 wrote it, the bytes are 0.8.2's.
    #[test]
    fn a_first_column_name_that_starts_with_a_byte_order_mark_is_kept() {
        use crate::import_rows::read;
        let name = "\u{feff}a,b";
        let columns = vec![column(name), column("\u{feff}c")];
        let cells = vec![vec![Some("\u{feff}x".to_string()), None]];
        let semicolons = Delimited {
            delimiter: ';',
            ..Delimited::default()
        };
        let text = delimited_bytes(Format::Csv, &semicolons, &columns, &rows(cells.clone()));
        assert_eq!(text, "\"\u{feff}a,b\";\u{feff}c\n\u{feff}x;\n");
        let table = read(text.as_bytes(), &import_options(&semicolons)).unwrap();
        assert_eq!(table.columns, [name, "\u{feff}c"]);
        // No rows: the header is still where the file starts.
        let text = delimited_bytes(Format::Csv, &semicolons, &columns, &[]);
        assert_eq!(text, "\"\u{feff}a,b\";\u{feff}c\n");

        // The defaults: the comma quotes the first name as it did in 0.8.2,
        // and a name with nothing else to quote it for is bare, as it was.
        let defaults = Delimited::default();
        let text = delimited_bytes(Format::Csv, &defaults, &columns, &rows(cells.clone()));
        assert_eq!(text, "\"\u{feff}a,b\",\u{feff}c\n\u{feff}x,\n");
        let bare = vec![column("\u{feff}c"), column("d")];
        let text = delimited_bytes(Format::Csv, &defaults, &bare, &rows(cells.clone()));
        assert_eq!(text, "\u{feff}c,d\n\u{feff}x,\n");
        assert_eq!(text, file_bytes(Format::Csv, &bare, &rows(cells)));
    }

    /// The clipboard never takes the options: its CSV and TSV, and every
    /// fixed copy that writes them, are what 0.8.2 put there.
    #[test]
    fn the_clipboard_keeps_the_bytes_0_8_2_copied() {
        let (columns, rows) = golden_fixture();
        let body = |golden: &str| golden.split_once('\n').unwrap().1.to_string();
        assert_eq!(render_rows(Format::Csv, &columns, &rows, &[]), GOLDEN_CSV);
        assert_eq!(render_rows(Format::Tsv, &columns, &rows, &[]), GOLDEN_TSV);
        let result = QueryResult {
            columns,
            rows,
            ..QueryResult::default()
        };
        assert_eq!(
            render_rows_as(FixedCopy::CsvWithHeader, Engine::Postgres, None, &result),
            GOLDEN_CSV
        );
        assert_eq!(
            render_rows_as(FixedCopy::Csv, Engine::Postgres, None, &result),
            body(GOLDEN_CSV)
        );
    }

    /// Rows per second a CSV file is written at, over a million rows handed
    /// over in the batches an export of every row holds (`HELD_ROWS`). One
    /// batch is reused so the time is the writer's and the disk's, not the
    /// rows' making.
    fn csv_rows_per_second(options: &Delimited) -> f64 {
        const BATCH: usize = 4_096;
        const BATCHES: usize = 1_000_000 / BATCH + 1;
        let columns: Vec<Column> = ["id", "name", "note", "amount", "created"]
            .into_iter()
            .map(column)
            .collect();
        let batch: Vec<Row> = (0..BATCH)
            .map(|i| {
                Row::new([
                    Some(i.to_string()),
                    Some(format!("name {i}")),
                    (i % 7 != 0).then(|| format!("a note, with \"quotes\" {i}")),
                    Some(format!("{}.{:02}", i * 13, i % 100)),
                    Some("2026-12-17 10:20:30".to_string()),
                ])
                .unwrap()
            })
            .collect();
        let file = BufWriter::new(tempfile::tempfile().unwrap());
        let started = std::time::Instant::now();
        let mut writer = Format::Csv
            .writer(
                file,
                Engine::Postgres,
                &InsertTarget::default(),
                &columns,
                true,
            )
            .unwrap()
            .refusing_nul()
            .delimited(options.clone());
        for _ in 0..BATCHES {
            writer.rows(&batch, &[]).unwrap();
        }
        writer
            .finish()
            .unwrap()
            .into_inner()
            .unwrap()
            .sync_all()
            .unwrap();
        (BATCH * BATCHES) as f64 / started.elapsed().as_secs_f64()
    }

    /// Timing, so run by hand in a release build:
    /// `cargo test --release a_million_row_csv_export -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn a_million_row_csv_export_keeps_pace() {
        let custom = Delimited {
            delimiter: ';',
            null: "NULL".into(),
            quote: Quoting::All,
            line_end: LineEnd::CrLf,
            ..Delimited::default()
        };
        // Interleaved, best of each: a run on this machine varies by about
        // a third, more than the margin asserted, and a busy spell then
        // slows both kinds alike.
        let (mut default_best, mut custom_best) = (0f64, 0f64);
        for _ in 0..5 {
            default_best = default_best.max(csv_rows_per_second(&Delimited::default()));
            custom_best = custom_best.max(csv_rows_per_second(&custom));
        }
        println!("csv export, default options: {default_best:.0} rows/s");
        println!("csv export, custom options: {custom_best:.0} rows/s");
        assert!(
            custom_best >= default_best / 1.10,
            "custom options wrote {custom_best:.0} rows/s, more than 10% under {default_best:.0}"
        );
    }
}
