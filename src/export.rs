//! Rendering query results for files and the clipboard.
//!
//! The format is one [`ExportFormat`], held by the query tab and chosen in its
//! selector. Every place a result leaves the grid -- the Export menu, Ctrl+C,
//! the context menu, the command palette, a file -- routes through it rather
//! than guessing again, so they are one code path and not one for each button.

use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde::Serialize;
use serde_json::value::RawValue;
use unicode_width::UnicodeWidthStr;

mod format;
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
            opening: format!("INSERT INTO {into} ({names}){overriding} VALUES ("),
            written: written
                .into_iter()
                .map(|(index, _, column)| (index, column.clone()))
                .collect(),
            around,
        }
    }

    fn statement(&self, row: &Row) -> String {
        let values = self
            .written
            .iter()
            .map(|(index, column)| insert_literal(self.engine, row.get(*index), column, false))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}{values});", self.opening)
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
        let writer = Writer::with_shape(Vec::new(), Shape::json(columns, &COMPACT_JSON), columns);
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
    let writer = Writer::with_shape(Vec::new(), Shape::Delimited(delimiter, true), columns);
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
    /// The delimiter, and whether the columns are named first.
    Delimited(char, bool),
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
            ExportFormat::Tsv => Shape::Delimited('\t', header),
            ExportFormat::Csv => Shape::Delimited(',', header),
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
        };
        let mut writer = Self::with_shape(out, shape, columns)?;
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

    fn with_shape(mut out: W, shape: Shape, columns: &[Column]) -> io::Result<Self> {
        if let Shape::Delimited(delimiter, true) = shape {
            for (index, column) in columns.iter().enumerate() {
                if index > 0 {
                    write_char(&mut out, delimiter)?;
                }
                write_field(&mut out, delimiter, &column.name)?;
            }
            out.write_all(b"\n")?;
        }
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
            Shape::Delimited(delimiter, _) => {
                for row in rows {
                    for (index, cell) in row.iter().enumerate() {
                        if index > 0 {
                            write_char(out, *delimiter)?;
                        }
                        match cell {
                            // Postgres's own COPY CSV convention: NULL is
                            // nothing at all, an empty string is a quoted empty
                            // field. It is the only way the format can tell the
                            // two apart on the way back in, so an empty string
                            // is forced into quotes even though the general
                            // quoting rule would otherwise leave it bare.
                            None => {}
                            Some("") => out.write_all(b"\"\"")?,
                            Some(value) if self.refuse_nul && value.contains('\0') => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "CSV and TSV cannot round-trip a NUL character. Choose JSON or INSERTs to preserve the value.",
                                ));
                            }
                            Some(value) => write_field(out, *delimiter, value)?,
                        }
                    }
                    out.write_all(b"\n")?;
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
                    out.write_all(inserts.statement(row).as_bytes())?;
                    out.write_all(b"\n")?;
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
        }
        Ok(())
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
            Shape::Inserts(Inserts {
                around: Some((_, after)),
                ..
            }) if self.written > 0 => self.out.write_all(after.as_bytes())?,
            Shape::Table(table) => table.finish(&mut self.out, stop)?,
            _ => {}
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

fn write_char(out: &mut impl Write, value: char) -> io::Result<()> {
    out.write_all(value.encode_utf8(&mut [0; 4]).as_bytes())
}

/// [`csv_field`], written out rather than built.
fn write_field(out: &mut impl Write, delimiter: char, value: &str) -> io::Result<()> {
    if !value.contains(['"', delimiter, '\n', '\r']) {
        return out.write_all(value.as_bytes());
    }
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
    let mut used: HashSet<String> = HashSet::new();
    let mut keys = Vec::with_capacity(columns.len());

    for column in columns {
        let mut key = column.name.clone();
        let mut suffix = 1;
        while used.contains(&key) || (suffix > 1 && names.contains(key.as_str())) {
            suffix += 1;
            key = format!("{}_{suffix}", column.name);
        }
        used.insert(key.clone());
        keys.push(key);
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
            let compact =
                Writer::with_shape(Vec::new(), Shape::json(&columns, &COMPACT_JSON), &columns);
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
}
