//! mongosh-style statements, read by DBDelve: the Mongo counterpart of
//! `sql.rs`.
//!
//! Nothing here executes JavaScript. mongosh statements are JavaScript
//! expressions, so `tree-sitter-javascript` reads them: it finds statement
//! boundaries in a half-typed buffer, steps over comments and strings, and
//! tells a regex from anything else. What this module adds is a strict walk
//! over that tree into DBDelve's own types, refusing everything outside the
//! closed language below -- `db.<collection>.<method>(…)` and its relatives,
//! over literals. Reading a statement whole is what lets it be classified
//! before it runs, which on Mongo is Read-only mode's only boundary: there is
//! no server-side hold to fall back on.
//!
//! The literal tree is DBDelve's own (`Value`); `db/mongo.rs` turns it into
//! BSON, so no driver type reaches this module.

use std::cell::Cell;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;
use time::parsing::Parsed;
use time::{Date, PrimitiveDateTime, Time, UtcOffset};
use tree_sitter::{Node, Parser, Point, Tree};

use crate::db::ExplainMode;
use crate::import_rows::{Json, Value as ImportValue};
use crate::result_grid::{NewValue, PendingRow};
use crate::sql::{Destructive, Mode, Verdict};

pub(crate) mod browse;

/// One statement of a buffer, as DBDelve reads it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Statement {
    /// Byte range in the text it was parsed from, terminating `;` excluded.
    pub(crate) span: Range<usize>,
    pub(crate) target: Target,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Show(Show),
    /// A method of the database itself: `db.runCommand(…)`, `db.stats()`, …
    Database {
        /// `getSiblingDB`'s argument, when the statement names another database.
        database: Option<String>,
        call: Call<DbMethod>,
    },
    Collection {
        database: Option<String>,
        /// Dotted names read whole, as mongosh reads them: `db.system.views`
        /// is the collection `system.views`.
        collection: String,
        call: Call<Method>,
        /// The cursor methods chained after `find` or `aggregate`, in order.
        cursor: Vec<Call<CursorMethod>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Show {
    Databases,
    Collections,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call<M> {
    pub(crate) method: M,
    pub(crate) args: Vec<Arg>,
    /// From the `.` before the method's name through its `)`: the text a
    /// splice replaces (an existing `.sort(…)`), or inserts after (`find(…)`).
    pub(crate) span: Range<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Arg {
    pub(crate) value: Value,
    pub(crate) span: Range<usize>,
    /// Each element's span when the argument is an array literal, so a
    /// pipeline's stages can be found in the text without reprinting it.
    pub(crate) items: Vec<Range<usize>>,
}

/// A literal: JSON plus the shell's constructors.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    /// Kept as written: Decimal128's own text is its value.
    Decimal128(String),
    String(String),
    /// `None` is `ObjectId()`, a fresh one minted where the statement is sent.
    ObjectId(Option<[u8; 12]>),
    /// Milliseconds since the Unix epoch, UTC.
    Date(i64),
    Binary {
        subtype: u8,
        bytes: Vec<u8>,
    },
    Timestamp {
        t: u32,
        i: u32,
    },
    Regex {
        pattern: String,
        flags: String,
    },
    Code(String),
    MinKey,
    MaxKey,
    Document(Vec<(String, Value)>),
    Array(Vec<Value>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParseError {
    pub(crate) message: String,
    /// Byte offset into the parsed text.
    pub(crate) at: usize,
}

fn error(at: usize, message: impl Into<String>) -> ParseError {
    ParseError {
        message: message.into(),
        at,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Find,
    FindOne,
    Aggregate,
    CountDocuments,
    EstimatedDocumentCount,
    Distinct,
    GetIndexes,
    InsertOne,
    InsertMany,
    UpdateOne,
    UpdateMany,
    ReplaceOne,
    DeleteOne,
    DeleteMany,
    FindOneAndUpdate,
    FindOneAndReplace,
    FindOneAndDelete,
    CreateIndex,
    CreateIndexes,
    DropIndex,
    DropIndexes,
    Drop,
    RenameCollection,
}

impl Method {
    pub(crate) const ALL: [Method; 23] = [
        Method::Find,
        Method::FindOne,
        Method::Aggregate,
        Method::CountDocuments,
        Method::EstimatedDocumentCount,
        Method::Distinct,
        Method::GetIndexes,
        Method::InsertOne,
        Method::InsertMany,
        Method::UpdateOne,
        Method::UpdateMany,
        Method::ReplaceOne,
        Method::DeleteOne,
        Method::DeleteMany,
        Method::FindOneAndUpdate,
        Method::FindOneAndReplace,
        Method::FindOneAndDelete,
        Method::CreateIndex,
        Method::CreateIndexes,
        Method::DropIndex,
        Method::DropIndexes,
        Method::Drop,
        Method::RenameCollection,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Method::Find => "find",
            Method::FindOne => "findOne",
            Method::Aggregate => "aggregate",
            Method::CountDocuments => "countDocuments",
            Method::EstimatedDocumentCount => "estimatedDocumentCount",
            Method::Distinct => "distinct",
            Method::GetIndexes => "getIndexes",
            Method::InsertOne => "insertOne",
            Method::InsertMany => "insertMany",
            Method::UpdateOne => "updateOne",
            Method::UpdateMany => "updateMany",
            Method::ReplaceOne => "replaceOne",
            Method::DeleteOne => "deleteOne",
            Method::DeleteMany => "deleteMany",
            Method::FindOneAndUpdate => "findOneAndUpdate",
            Method::FindOneAndReplace => "findOneAndReplace",
            Method::FindOneAndDelete => "findOneAndDelete",
            Method::CreateIndex => "createIndex",
            Method::CreateIndexes => "createIndexes",
            Method::DropIndex => "dropIndex",
            Method::DropIndexes => "dropIndexes",
            Method::Drop => "drop",
            Method::RenameCollection => "renameCollection",
        }
    }

    /// The fewest and most arguments mongosh's method takes.
    fn arity(self) -> (usize, usize) {
        match self {
            Method::Find | Method::FindOne => (0, 3),
            Method::Aggregate | Method::CountDocuments => (0, 2),
            Method::EstimatedDocumentCount | Method::DropIndexes | Method::Drop => (0, 1),
            Method::GetIndexes => (0, 0),
            Method::Distinct | Method::CreateIndex | Method::CreateIndexes => (1, 3),
            Method::InsertOne
            | Method::InsertMany
            | Method::DeleteOne
            | Method::DeleteMany
            | Method::FindOneAndDelete
            | Method::RenameCollection => (1, 2),
            Method::DropIndex => (1, 1),
            Method::UpdateOne
            | Method::UpdateMany
            | Method::ReplaceOne
            | Method::FindOneAndUpdate
            | Method::FindOneAndReplace => (2, 3),
        }
    }

    fn returns_cursor(self) -> bool {
        matches!(self, Method::Find | Method::Aggregate)
    }

    /// `countDocuments` and `distinct` return no cursor, but a plan is asked
    /// for with the same `.explain(verbosity)` on the end.
    fn takes_explain(self) -> bool {
        matches!(
            self,
            Method::Find | Method::Aggregate | Method::CountDocuments | Method::Distinct
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DbMethod {
    RunCommand,
    AdminCommand,
    GetCollectionNames,
    Stats,
    CreateCollection,
    CreateView,
    DropDatabase,
}

impl DbMethod {
    pub(crate) const ALL: [DbMethod; 7] = [
        DbMethod::RunCommand,
        DbMethod::AdminCommand,
        DbMethod::GetCollectionNames,
        DbMethod::Stats,
        DbMethod::CreateCollection,
        DbMethod::CreateView,
        DbMethod::DropDatabase,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            DbMethod::RunCommand => "runCommand",
            DbMethod::AdminCommand => "adminCommand",
            DbMethod::GetCollectionNames => "getCollectionNames",
            DbMethod::Stats => "stats",
            DbMethod::CreateCollection => "createCollection",
            DbMethod::CreateView => "createView",
            DbMethod::DropDatabase => "dropDatabase",
        }
    }

    fn arity(self) -> (usize, usize) {
        match self {
            DbMethod::RunCommand | DbMethod::AdminCommand | DbMethod::CreateCollection => (1, 2),
            DbMethod::GetCollectionNames => (0, 0),
            DbMethod::Stats | DbMethod::DropDatabase => (0, 1),
            DbMethod::CreateView => (3, 4),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CursorMethod {
    Sort,
    Limit,
    Skip,
    Projection,
    Hint,
    Collation,
    Comment,
    MaxTimeMs,
    Explain,
    /// Accepted and meaningless: every result is fetched as an array already.
    ToArray,
    /// Accepted and meaningless: the grid lays results out.
    Pretty,
}

impl CursorMethod {
    pub(crate) const ALL: [CursorMethod; 11] = [
        CursorMethod::Sort,
        CursorMethod::Limit,
        CursorMethod::Skip,
        CursorMethod::Projection,
        CursorMethod::Hint,
        CursorMethod::Collation,
        CursorMethod::Comment,
        CursorMethod::MaxTimeMs,
        CursorMethod::Explain,
        CursorMethod::ToArray,
        CursorMethod::Pretty,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            CursorMethod::Sort => "sort",
            CursorMethod::Limit => "limit",
            CursorMethod::Skip => "skip",
            CursorMethod::Projection => "projection",
            CursorMethod::Hint => "hint",
            CursorMethod::Collation => "collation",
            CursorMethod::Comment => "comment",
            CursorMethod::MaxTimeMs => "maxTimeMS",
            CursorMethod::Explain => "explain",
            CursorMethod::ToArray => "toArray",
            CursorMethod::Pretty => "pretty",
        }
    }

    fn arity(self) -> (usize, usize) {
        match self {
            CursorMethod::Sort
            | CursorMethod::Limit
            | CursorMethod::Skip
            | CursorMethod::Projection
            | CursorMethod::Hint
            | CursorMethod::Collation
            | CursorMethod::Comment
            | CursorMethod::MaxTimeMs => (1, 1),
            CursorMethod::Explain => (0, 1),
            CursorMethod::ToArray | CursorMethod::Pretty => (0, 0),
        }
    }
}

/// Byte ranges of each statement in `text`, in order, trimmed, terminating `;`
/// excluded, and comments between statements outside every range.
///
/// Error-tolerant, as `sql::Buffer` is: a statement that does not parse still
/// has a range, and so does every statement around it.
pub(crate) fn statements(text: &str) -> Vec<Range<usize>> {
    read(text).into_iter().map(|(span, _)| span).collect()
}

/// Every statement in `text`, or the first error in any of them. Spans are
/// offsets into `text`.
pub(crate) fn parse(text: &str) -> Result<Vec<Statement>, ParseError> {
    parsed_readings(read(text))
}

/// [`statements`] and [`parse`] from one read of `text`, for a caller that
/// asks [`classify_parsed`] and the `_parsed` readers below about one text.
pub(crate) fn statements_and_parse(
    text: &str,
) -> (Vec<Range<usize>>, Result<Vec<Statement>, ParseError>) {
    let readings = read(text);
    let spans = readings.iter().map(|(span, _)| span.clone()).collect();
    (spans, parsed_readings(readings))
}

fn parsed_readings(readings: Vec<Reading>) -> Result<Vec<Statement>, ParseError> {
    readings
        .into_iter()
        .map(|(span, target)| {
            Ok(Statement {
                span,
                target: target?,
            })
        })
        .collect()
}

type Reading = (Range<usize>, Result<Target, ParseError>);

/// Every statement in `text` and what it reads as, in order.
///
/// The text is parsed once and each statement walked from the node the
/// grammar gave it. Parsing each statement again on its own costs a parse per
/// statement, which over a pasted buffer of thousands of inserts is quadratic
/// and runs on the UI thread. Only what the grammar could not read is parsed
/// again, alone.
//
// ponytail: text after an error that swallowed the rest of the buffer (an
// unclosed `{`) is parsed again from the cut, so k such errors cost k parses of
// what follows them. Incremental reparsing is the upgrade if a wall of broken
// statements is ever pasted.
fn read(text: &str) -> Vec<Reading> {
    let mut parser = Parser::new();
    let mut shows = show_candidates(text);
    let tree = loop {
        let source = masked(text, &shows);
        let tree = parser
            .set_language(&tree_sitter_javascript::LANGUAGE.into())
            .ok()
            .and_then(|()| parser.parse(&source, None));
        let Some(tree) = tree else {
            // Never reached with a grammar that loads, and answered as
            // unreadable rather than as an empty buffer, which would classify
            // as a read.
            return trim_range(text, 0..text.len())
                .map(|span| {
                    (
                        span.clone(),
                        Err(error(span.start, "The grammar failed to load")),
                    )
                })
                .into_iter()
                .collect();
        };
        let before = shows.len();
        shows.retain(|show| !inside_statement(&tree, show.start));
        if shows.len() == before {
            break tree;
        }
    };
    let mut reader = Reader {
        parser,
        source: masked(text, &shows),
        lines: std::iter::once(0)
            .chain(text.match_indices('\n').map(|(at, _)| at + 1))
            .collect(),
    };
    let mut readings: Vec<Reading> = shows
        .into_iter()
        .map(|span| {
            let what = text[span.start + "show".len()..span.end].trim();
            (span.clone(), show(what, span.start))
        })
        .collect();
    reader.read(&tree, &mut readings);
    readings.sort_by_key(|(span, _)| span.start);
    readings
}

fn masked(text: &str, shows: &[Range<usize>]) -> String {
    let mut masked = text.to_owned();
    for show in shows {
        masked.replace_range(show.clone(), &" ".repeat(show.len()));
    }
    masked
}

struct Reader {
    parser: Parser,
    /// The text with its `show` commands blanked out: the same length, so the
    /// same offsets.
    source: String,
    /// Where each line starts, for the points tree-sitter's ranges carry.
    lines: Vec<usize>,
}

impl Reader {
    fn read(&mut self, tree: &Tree, out: &mut Vec<Reading>) {
        let root = tree.root_node();
        let mut cursor = root.walk();
        let nodes: Vec<Node> = root.named_children(&mut cursor).collect();
        for node in nodes {
            if matches!(node.kind(), "comment" | "empty_statement") {
                continue;
            }
            // The grammar hangs a comment that trails a statement without a
            // `;` inside it; it is no part of what runs.
            let mut cursor = node.walk();
            let end = node
                .children(&mut cursor)
                .filter(|child| !matches!(child.kind(), "comment" | ";"))
                .last()
                .map_or(node.end_byte(), |child| child.end_byte());
            let Some(piece) = trim_range(&self.source, node.start_byte()..end) else {
                continue;
            };
            if !node.has_error() {
                let walk = Walk {
                    source: &self.source,
                };
                out.push((piece, walk.statement(node)));
                continue;
            }
            match cut(tree, &self.source, node, piece.clone()) {
                Some((end, resume)) => {
                    if let Some(head) = trim_range(&self.source, piece.start..end) {
                        let reading = self.reread(head.clone());
                        out.push((head, reading));
                    }
                    if let Some(rest) = self.parse_range(resume..piece.end) {
                        self.read(&rest, out);
                    }
                }
                None => {
                    let reading = self.reread(piece.clone());
                    out.push((piece, reading));
                }
            }
        }
    }

    /// `range` of the source parsed on its own, with offsets still into the
    /// whole source.
    fn parse_range(&mut self, range: Range<usize>) -> Option<Tree> {
        let point = |byte: usize| {
            let row = self.lines.partition_point(|&start| start <= byte) - 1;
            Point::new(row, byte - self.lines[row])
        };
        let included = tree_sitter::Range {
            start_byte: range.start,
            end_byte: range.end,
            start_point: point(range.start),
            end_point: point(range.end),
        };
        self.parser.set_included_ranges(&[included]).ok()?;
        let tree = self.parser.parse(&self.source, None);
        self.parser.set_included_ranges(&[]).ok()?;
        tree
    }

    /// A statement the whole parse could not read, read alone, so the error
    /// is about it and not about the text around it.
    fn reread(&mut self, span: Range<usize>) -> Result<Target, ParseError> {
        let tree = self
            .parse_range(span.clone())
            .ok_or_else(|| error(span.start, "The parser gave up"))?;
        let root = tree.root_node();
        if let Some(bad) = first_error(root) {
            // An error running to the end of the text is the grammar giving up
            // on an unfinished statement, not on its first token.
            if bad.is_error() && bad.end_byte() >= span.end {
                return Err(error(span.end, "The statement ends before it is complete"));
            }
            let message = match bad.is_missing() {
                true => format!("Expected `{}` here", bad.kind()),
                false => format!("Unexpected `{}`", snippet(bad, &self.source)),
            };
            return Err(error(bad.start_byte(), message));
        }
        let walk = Walk {
            source: &self.source,
        };
        match parts(root).as_slice() {
            [statement] => walk.statement(*statement),
            [] => Err(error(span.start, "There is no statement here")),
            [_, next, ..] => Err(error(
                next.start_byte(),
                format!(
                    "`{}` follows a complete statement on the same line, with no `;` between them",
                    snippet(*next, &self.source)
                ),
            )),
        }
    }
}

fn trim_range(text: &str, range: Range<usize>) -> Option<Range<usize>> {
    let slice = text.get(range.clone())?;
    let leading = slice.len() - slice.trim_start().len();
    let trailing = slice.len() - slice.trim_end().len();
    let trimmed = (range.start + leading)..(range.end - trailing);
    (!trimmed.is_empty()).then_some(trimmed)
}

fn is_name_char(c: char) -> bool {
    c == '$' || c == '_' || c.is_alphanumeric()
}

/// Where `show <word>` may stand in `text`: the one shell command that is not
/// JavaScript, so the grammar cannot find it. It qualifies where a statement
/// can begin -- the start of the text or a line, or after a `;`, with blanks
/// and block comments between -- and when nothing but a `;` or a comment
/// follows the word on its line. Whether it is really outside every statement,
/// string and comment only a parse can say; see `read`.
fn show_candidates(text: &str) -> Vec<Range<usize>> {
    text.match_indices("show")
        .filter_map(|(start, _)| {
            if !opens_statement(&text[..start]) {
                return None;
            }
            let rest = &text[start + "show".len()..];
            let word = rest.trim_start_matches([' ', '\t']);
            if word.len() == rest.len() {
                return None;
            }
            let word_len = word.find(|c: char| !is_name_char(c)).unwrap_or(word.len());
            let after = word[word_len..].lines().next().unwrap_or_default().trim();
            let ends = after.is_empty()
                || after.starts_with(';')
                || after.starts_with("//")
                || after.starts_with("/*");
            let end = start + "show".len() + (rest.len() - word.len()) + word_len;
            (word_len > 0 && ends).then_some(start..end)
        })
        .collect()
}

/// Whether a statement may begin right after `before`.
fn opens_statement(mut before: &str) -> bool {
    loop {
        before = before.trim_end_matches([' ', '\t']);
        let Some(inner) = before.strip_suffix("*/") else {
            break;
        };
        match inner.rfind("/*") {
            Some(open) => before = &inner[..open],
            None => return false,
        }
    }
    before.is_empty() || before.ends_with(['\n', '\r', ';'])
}

/// Whether `at` falls inside something the grammar read as part of the
/// program -- a statement, a comment, or text it could not read -- rather
/// than between them, where a `show` line stands.
fn inside_statement(tree: &Tree, at: usize) -> bool {
    tree.root_node()
        .first_child_for_byte(at)
        .is_some_and(|child| child.start_byte() <= at)
}

/// Whether `at` falls inside a comment, string or regex, where nothing is a
/// statement boundary.
fn inside_literal(tree: &Tree, at: usize) -> bool {
    let mut node = tree.root_node().descendant_for_byte_range(at, at + 1);
    while let Some(current) = node {
        if matches!(
            current.kind(),
            "comment" | "string" | "template_string" | "regex"
        ) {
            return true;
        }
        node = current.parent();
    }
    false
}

/// Where an erroneous statement should be cut: the end of its first piece and
/// where the rest resumes. A statement holding an error may have swallowed the
/// ones after it -- an unclosed `{` runs to the end of the text -- so it is cut
/// at the first `;` or line opening with `db.` inside it, neither of which any
/// literal holds.
fn cut(tree: &Tree, source: &str, node: Node, piece: Range<usize>) -> Option<(usize, usize)> {
    let semicolon = leaves(node)
        .into_iter()
        .find(|leaf| leaf.kind() == ";" && leaf.start_byte() < piece.end)
        .map(|leaf| (leaf.start_byte(), leaf.end_byte()));
    let line = source[piece.clone()]
        .match_indices('\n')
        .map(|(n, _)| piece.start + n + 1)
        .map(|start| start + source[start..].len() - source[start..].trim_start().len())
        .find(|&start| {
            start < piece.end && source[start..].starts_with("db.") && !inside_literal(tree, start)
        })
        .map(|start| (start, start));
    [semicolon, line].into_iter().flatten().min()
}

fn leaves(node: Node) -> Vec<Node> {
    if node.child_count() == 0 {
        return vec![node];
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    children.into_iter().flat_map(leaves).collect()
}

fn show(what: &str, at: usize) -> Result<Target, ParseError> {
    match what {
        "dbs" => Ok(Target::Show(Show::Databases)),
        "collections" => Ok(Target::Show(Show::Collections)),
        other => Err(error(
            at,
            format!(
                "`show {other}` is not one DBDelve reads; it reads `show dbs` and `show collections`"
            ),
        )),
    }
}

/// The node's text, cut to its first line and a readable length for a message.
fn snippet(node: Node, source: &str) -> String {
    let text = &source[node.byte_range()];
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(40) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None if line.len() < text.len() => format!("{line}…"),
        None => line.to_owned(),
    }
}

/// The first node the grammar could not read, or inserted because it was
/// missing.
fn first_error(node: Node) -> Option<Node> {
    if node.is_error() || node.is_missing() {
        return Some(node);
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    children.into_iter().find_map(first_error)
}

/// Named children without the comments the grammar hangs anywhere.
fn parts(node: Node) -> Vec<Node> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| child.kind() != "comment")
        .collect()
}

/// One step of a `db.…` chain, outermost last.
enum Link<'t> {
    Member {
        name: &'t str,
        dot: usize,
        at: usize,
    },
    Call(Node<'t>),
}

type Links<'t> = std::iter::Peekable<std::vec::IntoIter<Link<'t>>>;

fn next_call<'t>(links: &mut Links<'t>) -> Option<Node<'t>> {
    match links.peek() {
        Some(Link::Call(arguments)) => {
            let arguments = *arguments;
            links.next();
            Some(arguments)
        }
        _ => None,
    }
}

/// A strict reading of the tree: anything outside the language DBDelve reads
/// is an error, never skipped.
struct Walk<'s> {
    source: &'s str,
}

impl<'s> Walk<'s> {
    fn text(&self, node: Node) -> &'s str {
        &self.source[node.byte_range()]
    }

    /// An identifier as written. JavaScript reads `\u0024out` as `$out`,
    /// so a name spelled with an escape is refused rather than taken as its
    /// raw text: the name checked has to be the name the server is sent.
    fn name(&self, node: Node) -> Result<&'s str, ParseError> {
        let text = self.text(node);
        match text.contains('\\') {
            true => Err(error(
                node.start_byte(),
                format!("`{text}` spells a name with an escape, which DBDelve does not read"),
            )),
            false => Ok(text),
        }
    }

    fn unsupported(&self, node: Node, what: &str) -> ParseError {
        error(
            node.start_byte(),
            format!(
                "`{}` is not {what} DBDelve reads",
                snippet(node, self.source)
            ),
        )
    }

    fn statement(&self, node: Node<'s>) -> Result<Target, ParseError> {
        match (node.kind(), parts(node).as_slice()) {
            ("expression_statement", [expression]) => self.target(*expression),
            _ => Err(self.unsupported(node, "a statement")),
        }
    }

    fn field<'t>(&self, node: Node<'t>, name: &str) -> Result<Node<'t>, ParseError> {
        node.child_by_field_name(name)
            .ok_or_else(|| self.unsupported(node, "something"))
    }

    /// `node` flattened into the `db` it starts from and the steps after it.
    fn links(&self, node: Node<'s>, out: &mut Vec<Link<'s>>) -> Result<(), ParseError> {
        match node.kind() {
            "identifier" if self.name(node)? == "db" => Ok(()),
            "identifier" => Err(error(
                node.start_byte(),
                format!(
                    "A statement starts with `db` or `show`, not `{}`",
                    self.text(node)
                ),
            )),
            "member_expression" => {
                self.links(self.field(node, "object")?, out)?;
                let mut cursor = node.walk();
                let dot = node
                    .children(&mut cursor)
                    .find(|child| child.kind() == ".")
                    .ok_or_else(|| self.unsupported(node, "an access"))?;
                let property = self.field(node, "property")?;
                if property.kind() != "property_identifier" {
                    return Err(self.unsupported(property, "a name"));
                }
                out.push(Link::Member {
                    name: self.name(property)?,
                    dot: dot.start_byte(),
                    at: property.start_byte(),
                });
                Ok(())
            }
            "call_expression" => {
                self.links(self.field(node, "function")?, out)?;
                let arguments = self.field(node, "arguments")?;
                if arguments.kind() != "arguments" {
                    return Err(self.unsupported(arguments, "an argument list"));
                }
                out.push(Link::Call(arguments));
                Ok(())
            }
            _ => Err(self.unsupported(node, "part of a statement")),
        }
    }

    fn member(
        &self,
        links: &mut Links<'s>,
        end: usize,
        wanted: &str,
    ) -> Result<(&'s str, usize, usize), ParseError> {
        match links.next() {
            Some(Link::Member { name, dot, at }) => Ok((name, dot, at)),
            Some(Link::Call(arguments)) => Err(self.unsupported(arguments, "a call")),
            None => Err(error(
                end,
                format!("The statement ends where {wanted} should follow"),
            )),
        }
    }

    fn target(&self, expression: Node<'s>) -> Result<Target, ParseError> {
        let mut links = Vec::new();
        self.links(expression, &mut links)?;
        let end = expression.end_byte();
        let mut links = links.into_iter().peekable();

        let mut database = None;
        let collection = loop {
            let (name, dot, at) = self.member(&mut links, end, "a collection or method name")?;
            let Some(arguments) = next_call(&mut links) else {
                break name.to_owned();
            };
            match name {
                "getSiblingDB" => database = Some(self.name_argument(name, at, arguments)?),
                "getCollection" => break self.name_argument(name, at, arguments)?,
                _ => {
                    let method = DbMethod::ALL
                        .into_iter()
                        .find(|method| method.name() == name)
                        .ok_or_else(|| {
                            error(at, format!("`db.{name}` is not a method DBDelve reads"))
                        })?;
                    let call = self.call(method, name, method.arity(), dot, arguments)?;
                    if let Some(Link::Member { dot, .. }) = links.next() {
                        return Err(error(dot, format!("Nothing can be chained after `{name}`")));
                    }
                    return Ok(Target::Database { database, call });
                }
            }
        };

        let mut collection = collection;
        let (name, dot, at, arguments) = loop {
            let (name, dot, at) = self.member(&mut links, end, "`.` and a collection method")?;
            match next_call(&mut links) {
                Some(arguments) => break (name, dot, at, arguments),
                None => {
                    collection.push('.');
                    collection.push_str(name);
                }
            }
        };
        let method = Method::ALL
            .into_iter()
            .find(|method| method.name() == name)
            .ok_or_else(|| {
                error(
                    at,
                    format!("`{name}` is not a collection method DBDelve reads"),
                )
            })?;
        let call = self.call(method, name, method.arity(), dot, arguments)?;

        let mut cursor: Vec<Call<CursorMethod>> = Vec::new();
        while links.peek().is_some() {
            let (link, dot, at) = self.member(&mut links, end, "a cursor method")?;
            if !(method.returns_cursor() || method.takes_explain() && link == "explain") {
                return Err(error(
                    dot,
                    format!("`{name}` returns no cursor, so nothing can be chained after it"),
                ));
            }
            if cursor
                .last()
                .is_some_and(|call| call.method == CursorMethod::Explain)
            {
                return Err(error(
                    dot,
                    "`explain` returns a plan, so nothing can be chained after it",
                ));
            }
            let chained = CursorMethod::ALL
                .into_iter()
                .find(|method| method.name() == link)
                .ok_or_else(|| {
                    error(at, format!("`{link}` is not a cursor method DBDelve reads"))
                })?;
            let arguments = next_call(&mut links).ok_or_else(|| {
                error(at, format!("`{link}` is a method, and is not called here"))
            })?;
            cursor.push(self.call(chained, link, chained.arity(), dot, arguments)?);
        }
        Ok(Target::Collection {
            database,
            collection,
            call,
            cursor,
        })
    }

    fn call<M>(
        &self,
        method: M,
        name: &str,
        (fewest, most): (usize, usize),
        dot: usize,
        arguments: Node,
    ) -> Result<Call<M>, ParseError> {
        let args = self.args(arguments)?;
        if !(fewest..=most).contains(&args.len()) {
            let takes = match (fewest, most) {
                (0, 0) => "no arguments".to_owned(),
                (1, 1) => "one argument".to_owned(),
                (fewest, most) if fewest == most => format!("{fewest} arguments"),
                (fewest, most) => format!("{fewest} to {most} arguments"),
            };
            return Err(error(
                arguments.start_byte(),
                format!("`{name}` takes {takes}, and was given {}", args.len()),
            ));
        }
        Ok(Call {
            method,
            args,
            span: dot..arguments.end_byte(),
        })
    }

    fn args(&self, arguments: Node) -> Result<Vec<Arg>, ParseError> {
        parts(arguments)
            .into_iter()
            .map(|node| {
                let (value, items) = match node.kind() {
                    "array" => {
                        let (values, items) = self.array(node)?;
                        (Value::Array(values), items)
                    }
                    _ => (self.value(node)?, Vec::new()),
                };
                Ok(Arg {
                    value,
                    span: node.byte_range(),
                    items,
                })
            })
            .collect()
    }

    /// `getSiblingDB`'s and `getCollection`'s one string.
    fn name_argument(&self, name: &str, at: usize, arguments: Node) -> Result<String, ParseError> {
        match self.args(arguments)?.as_slice() {
            [
                Arg {
                    value: Value::String(text),
                    ..
                },
            ] if !text.is_empty() => Ok(text.clone()),
            _ => Err(error(at, format!("`{name}` takes one name, as a string"))),
        }
    }

    fn value(&self, node: Node) -> Result<Value, ParseError> {
        let at = node.start_byte();
        match node.kind() {
            "object" => self.document(node),
            "array" => self.array(node).map(|(values, _)| Value::Array(values)),
            "string" | "template_string" => self.string(node).map(Value::String),
            "number" => self.number(node).map(number),
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            "null" => Ok(Value::Null),
            "identifier" => match self.text(node) {
                "Infinity" => Ok(Value::Double(f64::INFINITY)),
                "NaN" => Ok(Value::Double(f64::NAN)),
                _ => Err(self.unsupported(node, "a literal")),
            },
            "unary_expression" => {
                let operator = self.text(self.field(node, "operator")?);
                let argument = self.field(node, "argument")?;
                let magnitude = match (argument.kind(), self.text(argument)) {
                    ("number", _) => self.number(argument)?,
                    ("identifier", "Infinity") => f64::INFINITY,
                    ("identifier", "NaN") => f64::NAN,
                    _ => return Err(self.unsupported(node, "a literal")),
                };
                match operator {
                    "-" => Ok(number(-magnitude)),
                    "+" => Ok(number(magnitude)),
                    _ => Err(self.unsupported(node, "a literal")),
                }
            }
            "regex" => {
                let pattern = self.text(self.field(node, "pattern")?).to_owned();
                let flags = node
                    .child_by_field_name("flags")
                    .map_or("", |flags| self.text(flags));
                regex_value(pattern, flags.to_owned()).map_err(|m| error(at, m))
            }
            "new_expression" => {
                let constructor = self.field(node, "constructor")?;
                if constructor.kind() != "identifier" {
                    return Err(self.unsupported(constructor, "a constructor"));
                }
                let args = match node.child_by_field_name("arguments") {
                    Some(arguments) => self.args(arguments)?,
                    None => Vec::new(),
                };
                constructor_value(self.name(constructor)?, args, at, true)
            }
            "call_expression" => {
                let function = self.field(node, "function")?;
                let arguments = self.field(node, "arguments")?;
                if function.kind() != "identifier" || arguments.kind() != "arguments" {
                    return Err(self.unsupported(node, "a literal"));
                }
                constructor_value(self.name(function)?, self.args(arguments)?, at, false)
            }
            _ => Err(self.unsupported(node, "a literal")),
        }
    }

    /// The elements, and where each one stands in the text. A hole (`[1,,2]`)
    /// is refused rather than closed up: the grammar reads it, and dropping it
    /// would shift every element after it.
    fn array(&self, node: Node) -> Result<(Vec<Value>, Vec<Range<usize>>), ParseError> {
        let mut values = Vec::new();
        let mut items = Vec::new();
        let mut after_separator = true;
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        for child in children {
            match child.kind() {
                "[" | "]" | "comment" => {}
                "," if after_separator => {
                    return Err(error(child.start_byte(), "An array has an empty slot here"));
                }
                "," => after_separator = true,
                _ => {
                    values.push(self.value(child)?);
                    items.push(child.byte_range());
                    after_separator = false;
                }
            }
        }
        Ok((values, items))
    }

    /// A document shaped as an Extended JSON wrapper is the value it wraps, so
    /// a cell copied out as `{"$oid": …}` pastes back as an ObjectId, not as a
    /// document holding a string.
    fn document(&self, node: Node) -> Result<Value, ParseError> {
        let mut fields = Vec::new();
        for pair in parts(node) {
            if pair.kind() != "pair" {
                return Err(self.unsupported(pair, "a field"));
            }
            let key = self.field(pair, "key")?;
            let key = match key.kind() {
                "property_identifier" => self.name(key)?.to_owned(),
                "string" => self.string(key)?,
                _ => return Err(self.unsupported(key, "a field name")),
            };
            fields.push((key, self.value(self.field(pair, "value")?)?));
        }
        extended_json(fields).map_err(|message| error(node.start_byte(), message))
    }

    /// A string's value, read through its escapes as JavaScript reads them. A
    /// template literal counts only without substitutions, since one with them
    /// is code. Built as UTF-16 because that is what a `\uD83D\uDE00` pair
    /// spells. A template's line breaks are read as JavaScript reads them:
    /// CRLF and a lone CR are both LF.
    fn string(&self, node: Node) -> Result<String, ParseError> {
        let mut units: Vec<u16> = Vec::new();
        for part in parts(node) {
            let text = self.text(part);
            match part.kind() {
                "string_fragment" if node.kind() == "template_string" => units.extend(
                    text.replace("\r\n", "\n")
                        .replace('\r', "\n")
                        .encode_utf16(),
                ),
                "string_fragment" => units.extend(text.encode_utf16()),
                "escape_sequence" => {
                    escape(text, &mut units).map_err(|m| error(part.start_byte(), m))?
                }
                _ => return Err(self.unsupported(part, "part of a string")),
            }
        }
        String::from_utf16(&units).map_err(|_| {
            error(
                node.start_byte(),
                "This string holds half a surrogate pair, which is no character",
            )
        })
    }

    fn number(&self, node: Node) -> Result<f64, ParseError> {
        let text = self.text(node).replace('_', "");
        let radix = match text.get(..2) {
            Some("0x" | "0X") => Some(16),
            Some("0o" | "0O") => Some(8),
            Some("0b" | "0B") => Some(2),
            _ => None,
        };
        let legacy_octal = text.len() > 1
            && text.starts_with('0')
            && text[1..].starts_with(|c: char| c.is_ascii_digit());
        let value = match radix {
            Some(radix) => u128::from_str_radix(&text[2..], radix)
                .ok()
                .map(|n| n as f64),
            None if legacy_octal => None,
            None => text.parse::<f64>().ok(),
        };
        value.ok_or_else(|| self.unsupported(node, "a number"))
    }
}

/// One escape sequence's UTF-16 units. Octal escapes other than `\0` are
/// refused: they mean different things in strict and sloppy JavaScript.
fn escape(sequence: &str, units: &mut Vec<u16>) -> Result<(), String> {
    let body = &sequence[1..];
    let mut chars = body.chars();
    let code = match chars.next() {
        Some('n') => 0x0A,
        Some('t') => 0x09,
        Some('r') => 0x0D,
        Some('b') => 0x08,
        Some('f') => 0x0C,
        Some('v') => 0x0B,
        Some('0') if body.len() == 1 => 0,
        Some('0'..='7') => return Err(format!("`{sequence}` is an octal escape")),
        Some('8' | '9') => return Err(format!("`{sequence}` is not a valid escape")),
        Some('x' | 'u') => {
            let digits = body[1..].trim_start_matches('{').trim_end_matches('}');
            let width = body[1..].starts_with('{')
                || digits.len() == if body.starts_with('x') { 2 } else { 4 };
            match u32::from_str_radix(digits, 16) {
                Ok(code) if width && !digits.is_empty() && code <= 0x10FFFF => code,
                _ => return Err(format!("`{sequence}` is not a valid escape")),
            }
        }
        Some('\r' | '\n' | '\u{2028}' | '\u{2029}') => return Ok(()),
        Some(other) => other as u32,
        None => return Err("A string ends in a lone `\\`".into()),
    };
    match char::from_u32(code) {
        Some(c) => units.extend(c.encode_utf16(&mut [0; 2]).iter()),
        // A surrogate, half of a pair the next escape may complete.
        None => units.push(code as u16),
    }
    Ok(())
}

fn constructor_value(
    name: &str,
    args: Vec<Arg>,
    at: usize,
    with_new: bool,
) -> Result<Value, ParseError> {
    let args: Vec<Value> = args.into_iter().map(|arg| arg.value).collect();
    let takes = |wants: &str| error(at, format!("`{name}` takes {wants}"));
    let value = match (name, args.as_slice()) {
        ("ObjectId", []) => Value::ObjectId(None),
        ("ObjectId", [Value::String(hex)]) => object_id(hex).map_err(|m| error(at, m))?,
        ("ObjectId", _) => return Err(takes("a 24-digit hex string")),
        ("ISODate", []) => now(),
        ("ISODate", [Value::String(text)]) => iso_date(text).map_err(|m| error(at, m))?,
        ("ISODate", _) => return Err(takes("an ISO-8601 date string")),
        ("Date", _) if !with_new => {
            return Err(error(
                at,
                "`Date(…)` without `new` is a string in mongosh, not a date",
            ));
        }
        ("Date", []) => now(),
        ("Date", [Value::String(text)]) => match iso_millis(text) {
            Some((_, true)) => {
                return Err(error(
                    at,
                    format!(
                        "`{text}` has a time and no UTC offset, which `new Date` reads in the machine's own time zone"
                    ),
                ));
            }
            _ => iso_date(text).map_err(|m| error(at, m))?,
        },
        ("Date", [millis]) if integer(millis).is_some() => {
            Value::Date(integer(millis).expect("checked"))
        }
        ("Date", _) => return Err(takes("an ISO-8601 string or milliseconds since 1970")),
        ("NumberInt" | "Int32", [value]) => match numeric(value).map(i32::try_from) {
            Some(Ok(n)) => Value::Int32(n),
            _ => return Err(takes("a whole number that fits in 32 bits")),
        },
        ("NumberLong" | "Long", [value]) => match numeric(value) {
            Some(n) => Value::Int64(n),
            None => return Err(takes("a whole number that fits in 64 bits")),
        },
        ("NumberDecimal" | "Decimal128", [value]) => {
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Int32(n) => n.to_string(),
                Value::Double(n) if n.is_nan() => "NaN".to_owned(),
                Value::Double(n) if n.is_infinite() => {
                    format!("{}Infinity", if *n < 0.0 { "-" } else { "" })
                }
                Value::Double(n) => n.to_string(),
                _ => return Err(takes("a decimal number, as a string")),
            };
            decimal(text).map_err(|m| error(at, m))?
        }
        ("Double", [Value::Int32(n)]) => Value::Double(f64::from(*n)),
        ("Double", [Value::Double(n)]) => Value::Double(*n),
        ("Double", [Value::String(text)]) => match text.trim().parse() {
            Ok(n) => Value::Double(n),
            Err(_) => return Err(takes("a number")),
        },
        ("UUID", [Value::String(text)]) => uuid(text).map_err(|m| error(at, m))?,
        ("UUID", _) => return Err(takes("a UUID string")),
        ("BinData", [subtype, Value::String(data)]) => {
            binary(subtype, STANDARD.decode(data).ok(), "base64").map_err(|m| error(at, m))?
        }
        ("HexData", [subtype, Value::String(data)]) => {
            binary(subtype, hex::decode(data).ok(), "hex").map_err(|m| error(at, m))?
        }
        ("BinData" | "HexData", _) => return Err(takes("a subtype number and a string")),
        ("Timestamp", []) => Value::Timestamp { t: 0, i: 0 },
        ("Timestamp", [t, i]) => timestamp(t, i).map_err(|m| error(at, m))?,
        ("Timestamp", [Value::Document(fields)]) => match fields.as_slice() {
            [(t_key, t), (i_key, i)] if t_key == "t" && i_key == "i" => {
                timestamp(t, i).map_err(|m| error(at, m))?
            }
            _ => return Err(takes("`t` and `i`, or `{ t: …, i: … }`")),
        },
        ("MinKey", []) => Value::MinKey,
        ("MaxKey", []) => Value::MaxKey,
        ("RegExp", [Value::String(pattern)]) => {
            regex_value(pattern.clone(), String::new()).map_err(|m| error(at, m))?
        }
        ("RegExp", [Value::String(pattern), Value::String(flags)]) => {
            regex_value(pattern.clone(), flags.clone()).map_err(|m| error(at, m))?
        }
        ("RegExp", _) => return Err(takes("a pattern string and optional flags")),
        ("Code", [Value::String(code)]) => Value::Code(code.clone()),
        ("Code", _) => return Err(takes("its JavaScript as a string")),
        ("NumberInt" | "Int32" | "NumberLong" | "Long", _) => {
            return Err(takes(&format!(
                "one whole number, and was given {}",
                given(&args)
            )));
        }
        ("NumberDecimal" | "Decimal128", _) => {
            return Err(takes(&format!(
                "one decimal number, and was given {}",
                given(&args)
            )));
        }
        ("Double", _) => {
            return Err(takes(&format!(
                "one number, and was given {}",
                given(&args)
            )));
        }
        ("Timestamp", _) => {
            return Err(takes(&format!(
                "`t` and `i`, or `{{ t: …, i: … }}`, and was given {}",
                given(&args)
            )));
        }
        ("MinKey" | "MaxKey", _) => {
            return Err(takes(&format!(
                "no arguments, and was given {}",
                given(&args)
            )));
        }
        (other, _) => {
            return Err(error(
                at,
                format!("`{other}` is not a constructor DBDelve reads"),
            ));
        }
    };
    Ok(value)
}

/// What a constructor was handed, for a message saying why it refused.
fn given(args: &[Value]) -> String {
    match args {
        [] => "none".to_owned(),
        [value] => kind(value).to_owned(),
        many => format!("{} arguments", many.len()),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Int32(_) => "an int",
        Value::Int64(_) => "a long",
        Value::Double(_) => "a double",
        Value::Decimal128(_) => "a decimal",
        Value::String(_) => "a string",
        Value::ObjectId(_) => "an ObjectId",
        Value::Date(_) => "a date",
        Value::Binary { .. } => "binary data",
        Value::Timestamp { .. } => "a timestamp",
        Value::Regex { .. } => "a regex",
        Value::Code(_) => "code",
        Value::MinKey => "MinKey",
        Value::MaxKey => "MaxKey",
        Value::Document(_) => "a document",
        Value::Array(_) => "an array",
    }
}

/// mongosh's rule, which is js-bson's: every number is a JavaScript double,
/// sent as an Int32 when it is whole and fits, and as a Double otherwise. So
/// `1.0` is an Int32, as it is in the shell. `-0` stays a Double, since an
/// Int32 cannot carry its sign.
fn number(n: f64) -> Value {
    let whole = n.fract() == 0.0 && !(n == 0.0 && n.is_sign_negative());
    match whole && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n) {
        true => Value::Int32(n as i32),
        false => Value::Double(n),
    }
}

/// A whole number of any of the three integral-looking kinds.
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Int32(n) => Some(i64::from(*n)),
        Value::Int64(n) => Some(*n),
        // The bound is exclusive: `i64::MAX as f64` rounds up to 2^63.
        Value::Double(n) if n.fract() == 0.0 && n.abs() < 2f64.powi(63) => Some(*n as i64),
        _ => None,
    }
}

/// `integer`, or a string holding one -- how the shell's number constructors
/// take their argument.
fn numeric(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        other => integer(other),
    }
}

fn object_id(hex_text: &str) -> Result<Value, String> {
    let mut bytes = [0u8; 12];
    match hex::decode_to_slice(hex_text, &mut bytes) {
        Ok(()) => Ok(Value::ObjectId(Some(bytes))),
        Err(_) => Err(format!("`{hex_text}` is not an ObjectId's 24 hex digits")),
    }
}

fn uuid(text: &str) -> Result<Value, String> {
    let digits: String = text.chars().filter(|&c| c != '-').collect();
    match (digits.len(), hex::decode(&digits)) {
        (32, Ok(bytes)) => Ok(Value::Binary { subtype: 4, bytes }),
        _ => Err(format!("`{text}` is not a UUID's 32 hex digits")),
    }
}

fn binary(subtype: &Value, bytes: Option<Vec<u8>>, encoding: &str) -> Result<Value, String> {
    let subtype = integer(subtype)
        .and_then(|n| u8::try_from(n).ok())
        .ok_or("A binary subtype is a number from 0 to 255")?;
    let bytes = bytes.ok_or_else(|| format!("The binary data is not valid {encoding}"))?;
    Ok(Value::Binary { subtype, bytes })
}

fn timestamp(t: &Value, i: &Value) -> Result<Value, String> {
    let part = |value: &Value| integer(value).and_then(|n| u32::try_from(n).ok());
    match (part(t), part(i)) {
        (Some(t), Some(i)) => Ok(Value::Timestamp { t, i }),
        _ => Err("A timestamp's `t` and `i` are whole numbers from 0 to 4294967295".into()),
    }
}

/// The options MongoDB's regex engine knows. JavaScript's `g`, `y` and `d`
/// mean nothing to a query, and sending one is an error rather than a silent
/// drop.
fn regex_value(pattern: String, flags: String) -> Result<Value, String> {
    match flags.chars().find(|flag| !"imsux".contains(*flag)) {
        Some(flag) => Err(format!(
            "`{flag}` is not a regex option MongoDB knows; it knows i, m, s, u and x"
        )),
        None => Ok(Value::Regex { pattern, flags }),
    }
}

fn decimal(text: String) -> Result<Value, String> {
    let body = text.strip_prefix(['-', '+']).unwrap_or(&text);
    let (mantissa, exponent) = body.split_once(['e', 'E']).unwrap_or((body, "0"));
    let exponent = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty())
        }
        None => !mantissa.is_empty() && digits(mantissa),
    };
    let special = matches!(body, "Infinity" | "Inf" | "NaN");
    match special || (mantissa_ok && !exponent.is_empty() && digits(exponent)) {
        true => Ok(Value::Decimal128(text)),
        false => Err(format!("`{text}` is not a decimal number")),
    }
}

thread_local! {
    /// The instant `new Date()` reads while `format` holds the clock, so its
    /// two parses of one statement mint the same date and compare equal.
    static HELD_NOW: Cell<Option<i64>> = const { Cell::new(None) };
}

fn clock_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn now() -> Value {
    Value::Date(HELD_NOW.get().unwrap_or_else(clock_millis))
}

/// Holds the clock until dropped. A guard rather than a reset at the end, so
/// even a panic cannot leave a statement run later reading a stale date.
struct HeldClock;

impl HeldClock {
    fn hold() -> Self {
        HELD_NOW.set(Some(clock_millis()));
        Self
    }
}

impl Drop for HeldClock {
    fn drop(&mut self) {
        HELD_NOW.set(None);
    }
}

/// An ISO-8601 date, read as mongosh's `ISODate` reads it: a time with no
/// offset is UTC, never the machine's own zone.
fn iso_date(text: &str) -> Result<Value, String> {
    iso_millis(text)
        .map(|(millis, _)| Value::Date(millis))
        .ok_or_else(|| format!("`{text}` is not an ISO-8601 date"))
}

/// The forms mongosh's `ISODate` takes: a date, optionally a time to the
/// minute, second or fraction (`T`, `t` or a space between), and optionally an
/// offset (`Z`, `±HH`, `±HHMM` or `±HH:MM`).
const ISO_8601: &[BorrowedFormatItem] = format_description!(
    version = 2,
    "[year]-[month]-[day][optional [[first [T][t][ ]][hour]:[minute]\
     [optional [:[second][optional [.[subsecond]]]]]\
     [optional [[first [Z][z][[offset_hour sign:mandatory][optional [[optional [:]][offset_minute]]]]]]]]]"
);

/// Milliseconds since 1970, and whether the text gives a time with no offset:
/// UTC to `ISODate`, local time to JavaScript's `Date`.
pub(crate) fn iso_millis(text: &str) -> Option<(i64, bool)> {
    let (at, offset, timed) = iso_parts(text)?;
    let nanos = at
        .assume_offset(offset.unwrap_or(UtcOffset::UTC))
        .unix_timestamp_nanos();
    let millis = i64::try_from(nanos.div_euclid(1_000_000)).ok()?;
    Some((millis, timed && offset.is_none()))
}

/// The wall clock an ISO-8601 text gives (midnight for a bare date), its
/// offset if it gives one (`Z` being UTC), and whether it gives a time.
pub(crate) fn iso_parts(text: &str) -> Option<(PrimitiveDateTime, Option<UtcOffset>, bool)> {
    let mut parsed = Parsed::new();
    if !parsed
        .parse_items(text.as_bytes(), ISO_8601)
        .ok()?
        .is_empty()
    {
        return None;
    }
    let date = Date::try_from(parsed).ok()?;
    let time = match parsed.hour_24() {
        Some(hour) => Time::from_hms_nano(
            hour,
            parsed.minute()?,
            parsed.second().unwrap_or(0),
            parsed.subsecond().unwrap_or(0),
        )
        .ok()?,
        None => Time::MIDNIGHT,
    };
    let offset = match parsed.offset_hour() {
        Some(_) => Some(UtcOffset::try_from(parsed).ok()?),
        None if text.ends_with(['Z', 'z']) => Some(UtcOffset::UTC),
        None => None,
    };
    Some((
        PrimitiveDateTime::new(date, time),
        offset,
        parsed.hour_24().is_some(),
    ))
}

const WRAPPERS: [&str; 13] = [
    "$oid",
    "$date",
    "$numberLong",
    "$numberInt",
    "$numberDouble",
    "$numberDecimal",
    "$binary",
    "$uuid",
    "$regularExpression",
    "$timestamp",
    "$minKey",
    "$maxKey",
    "$code",
];

/// A document, or the value it wraps when it is Relaxed or Canonical Extended
/// JSON. A wrapper's key beside other keys, or around the wrong kind of value,
/// is an error, as the Extended JSON spec has it: reading it as an ordinary
/// document would store a different value from the one copied.
fn extended_json(fields: Vec<(String, Value)>) -> Result<Value, String> {
    let Some(wrapper) = fields
        .iter()
        .map(|(key, _)| key.as_str())
        .find(|key| WRAPPERS.contains(key))
    else {
        return Ok(Value::Document(fields));
    };
    let malformed =
        || format!("`{wrapper}` is an Extended JSON wrapper, and this one is malformed");
    let body = |key: &str, fields: &[(String, Value)]| -> Option<Value> {
        fields
            .iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value.clone())
    };
    let value = match fields.as_slice() {
        [(key, value)] => match (key.as_str(), value) {
            ("$oid", Value::String(hex)) => return object_id(hex),
            ("$date", Value::String(text)) => return iso_date(text),
            ("$date", millis) if integer(millis).is_some() => {
                Value::Date(integer(millis).expect("checked"))
            }
            ("$numberLong", Value::String(text)) => {
                Value::Int64(text.parse().map_err(|_| malformed())?)
            }
            ("$numberInt", Value::String(text)) => {
                Value::Int32(text.parse().map_err(|_| malformed())?)
            }
            ("$numberDouble", Value::String(text)) => Value::Double(match text.as_str() {
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                "NaN" => f64::NAN,
                text => text.parse().map_err(|_| malformed())?,
            }),
            ("$numberDecimal", Value::String(text)) => return decimal(text.clone()),
            ("$uuid", Value::String(text)) => return uuid(text),
            ("$code", Value::String(code)) => Value::Code(code.clone()),
            ("$minKey", Value::Int32(1)) => Value::MinKey,
            ("$maxKey", Value::Int32(1)) => Value::MaxKey,
            ("$binary", Value::Document(body_fields)) if body_fields.len() == 2 => {
                match (body("base64", body_fields), body("subType", body_fields)) {
                    (Some(Value::String(data)), Some(Value::String(subtype))) => {
                        return binary_wrapper(&data, &subtype).ok_or_else(malformed);
                    }
                    _ => return Err(malformed()),
                }
            }
            ("$regularExpression", Value::Document(body_fields)) if body_fields.len() == 2 => {
                match (body("pattern", body_fields), body("options", body_fields)) {
                    (Some(Value::String(pattern)), Some(Value::String(options))) => {
                        return regex_value(pattern, options);
                    }
                    _ => return Err(malformed()),
                }
            }
            ("$timestamp", Value::Document(body_fields)) if body_fields.len() == 2 => {
                match (body("t", body_fields), body("i", body_fields)) {
                    (Some(t), Some(i)) => return timestamp(&t, &i),
                    _ => return Err(malformed()),
                }
            }
            _ => return Err(malformed()),
        },
        // The legacy spelling, which mongoexport still writes.
        [
            (binary, Value::String(data)),
            (kind, Value::String(subtype)),
        ] if binary == "$binary" && kind == "$type" => {
            return binary_wrapper(data, subtype).ok_or_else(malformed);
        }
        _ => return Err(malformed()),
    };
    Ok(value)
}

fn binary_wrapper(data: &str, subtype: &str) -> Option<Value> {
    let subtype = u8::from_str_radix(subtype, 16).ok()?;
    let bytes = STANDARD.decode(data).ok()?;
    Some(Value::Binary { subtype, bytes })
}

/// The lowest mode that may run `text`, and what makes it dangerous if anything
/// does: `sql::classify`'s answer, for a Mongo buffer.
///
/// All or nothing, as there: one statement it cannot read makes the whole
/// submission one it cannot vouch for, and that verdict is returned alone.
pub(crate) fn classify(text: &str) -> Verdict {
    classify_parsed(&parse(text))
}

/// [`classify`] of a text already [`parse`]d.
pub(crate) fn classify_parsed(parsed: &Result<Vec<Statement>, ParseError>) -> Verdict {
    // Mongo has no session-level Read-only hold, so as on SQLite an unreadable
    // statement may not run even once in Read-only.
    let unreadable = Verdict {
        mode: Mode::ReadWrite,
        destructive: vec![Destructive::Unreadable],
    };
    let Ok(statements) = parsed else {
        return unreadable;
    };
    statements
        .iter()
        .try_fold(Verdict::READ, |verdict, statement| {
            Some(verdict.max(statement_verdict(&statement.target)?))
        })
        .unwrap_or(unreadable)
}

/// Whether `text` removes documents: a parsed `deleteOne`, `deleteMany` or
/// `findOneAndDelete`, a `delete` command, a `findAndModify` whose `remove` is
/// present and not literally `false` (the rule [`collection_verdict`] applies
/// to `dropTarget`), or any call of a method named `remove`, whether or not
/// the text parses. The agent path refuses all of them, whatever the mode
/// (GATE-07); [`classify`] and the human path are not changed by it.
pub(crate) fn removes(text: &str) -> bool {
    removes_parsed(text, &parse(text))
}

/// [`removes`] of `text` already [`parse`]d as `parsed`.
pub(crate) fn removes_parsed(text: &str, parsed: &Result<Vec<Statement>, ParseError>) -> bool {
    parsed.as_ref().is_ok_and(|statements| {
        statements
            .iter()
            .any(|statement| removes_documents(&statement.target))
    }) || calls_method(text, "remove")
}

fn removes_documents(target: &Target) -> bool {
    match target {
        Target::Show(_) => false,
        Target::Database { call, .. } => {
            matches!(call.method, DbMethod::RunCommand | DbMethod::AdminCommand)
                && call
                    .args
                    .first()
                    .is_some_and(|command| command_removes(&command.value))
        }
        Target::Collection { call, .. } => matches!(
            call.method,
            Method::DeleteOne | Method::DeleteMany | Method::FindOneAndDelete
        ),
    }
}

/// Whether a `runCommand` or `adminCommand` argument is a `delete`, or a
/// `findAndModify` asked to remove.
fn command_removes(command: &Value) -> bool {
    match command {
        Value::String(name) => name == "delete",
        Value::Document(fields) => match fields.first() {
            Some((name, _)) if name == "delete" => true,
            Some((name, _)) if name == "findAndModify" => fields
                .iter()
                .any(|(key, value)| key == "remove" && *value != Value::Bool(false)),
            _ => false,
        },
        _ => false,
    }
}

/// Whether `text` holds a call whose method is named `name`, found in the
/// tree the grammar gives it rather than through [`read`], which refuses a
/// method it does not know: so every receiver spelling (`db.c`,
/// `db.getCollection(..)`, `db.getSiblingDB(..).c`) and every argument shape
/// counts, and a `name` inside a string, a comment or a document key does not.
/// A call on something that is not a collection counts too: a false positive,
/// on the refusing side.
fn calls_method(text: &str, name: &str) -> bool {
    let mut parser = Parser::new();
    let Some(tree) = parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(text, None))
    else {
        return false;
    };
    let mut pending = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        let calls = node.kind() == "call_expression"
            && node
                .child_by_field_name("function")
                .filter(|function| function.kind() == "member_expression")
                .and_then(|function| function.child_by_field_name("property"))
                .is_some_and(|property| text.get(property.byte_range()) == Some(name));
        if calls {
            return true;
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    false
}

/// Whether any argument of any call in `text`, a chained cursor call included,
/// holds one of [`JS_OPERATORS`] as a key, at any depth: JavaScript the server
/// would run. Refused for an agent whatever the mode (D-12); [`classify`] rates
/// the same operators Full, which is the human's answer.
pub(crate) fn runs_script(text: &str) -> bool {
    runs_script_parsed(&parse(text))
}

/// [`runs_script`] of a text already [`parse`]d.
pub(crate) fn runs_script_parsed(parsed: &Result<Vec<Statement>, ParseError>) -> bool {
    parsed.as_ref().is_ok_and(|statements| {
        statements
            .iter()
            .any(|statement| scanned(&statement.target).iter().any(holds_javascript))
    })
}

fn holds_javascript(value: &Value) -> bool {
    match value {
        // What `$literal` holds is returned as it is, never evaluated.
        Value::Document(fields) => fields.iter().any(|(key, value)| {
            key != LITERAL && (JS_OPERATORS.contains(&key.as_str()) || holds_javascript(value))
        }),
        Value::Array(values) => values.iter().any(holds_javascript),
        _ => false,
    }
}

/// Whether `text` asks for what no agent is handed unasked: `currentOp`, as a
/// `runCommand` or `adminCommand` or as the `$currentOp` stage of an
/// aggregation, which lists every client's address, application name, user and
/// in-flight command text, and `connectionStatus` asked for `showPrivileges`,
/// which returns the user's whole privilege set. Refused for an agent whatever
/// the mode, extending the rule that refuses Redis's `CONFIG GET` and `CLIENT
/// LIST` (D-27); [`classify`] rates all of them reads, which is the human's
/// answer about their own server, and is not changed. The `db.currentOp()`
/// helper is no method DBDelve reads, so it is found in the tree like a legacy
/// `remove`.
pub(crate) fn discloses(text: &str) -> bool {
    discloses_parsed(text, &parse(text))
}

/// [`discloses`] of `text` already [`parse`]d as `parsed`.
pub(crate) fn discloses_parsed(text: &str, parsed: &Result<Vec<Statement>, ParseError>) -> bool {
    let holds = |args: &[Arg]| args.iter().any(|arg| holds_current_op(&arg.value));
    calls_method(text, "currentOp")
        || parsed.as_ref().is_ok_and(|statements| {
            statements.iter().any(|statement| match &statement.target {
                Target::Show(_) => false,
                Target::Database { call, .. } => {
                    (matches!(call.method, DbMethod::RunCommand | DbMethod::AdminCommand)
                        && call
                            .args
                            .first()
                            .is_some_and(|command| command_discloses(&command.value)))
                        || holds(&call.args)
                }
                Target::Collection { call, cursor, .. } => {
                    holds(&call.args) || cursor.iter().any(|chained| holds(&chained.args))
                }
            })
        })
}

/// Whether a `runCommand` or `adminCommand` argument is `currentOp`, or a
/// `connectionStatus` whose `showPrivileges` is present and not literally
/// `false` (the fail-safe rule [`command_removes`] applies to `remove`). The
/// server dispatches on the first key, compared exactly, so a field named
/// `currentOp` further in is a field. An `explain` is as disclosing as the
/// command it explains.
fn command_discloses(command: &Value) -> bool {
    match command {
        Value::String(name) => name == "currentOp",
        Value::Document(fields) => match fields.first() {
            Some((name, _)) if name == "currentOp" => true,
            Some((name, _)) if name == "connectionStatus" => fields
                .iter()
                .any(|(key, value)| key == "showPrivileges" && *value != Value::Bool(false)),
            Some((name, inner @ Value::Document(_))) if name == "explain" => {
                command_discloses(inner)
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether `value` holds a `$currentOp` key at any depth of a document or an
/// array. A `$`-prefixed key is an operator and never a field, so none is
/// matched by mistake.
fn holds_current_op(value: &Value) -> bool {
    match value {
        Value::Document(fields) => fields
            .iter()
            .any(|(key, value)| key == "$currentOp" || holds_current_op(value)),
        Value::Array(values) => values.iter().any(holds_current_op),
        _ => false,
    }
}

pub(crate) fn snapshot_read(text: &str) -> bool {
    let Ok(statements) = parse(text) else {
        return false;
    };
    let [Statement { target, .. }] = statements.as_slice() else {
        return false;
    };
    let reads_rows = match target {
        Target::Show(_) => true,
        Target::Collection { cursor, .. } => cursor
            .iter()
            .all(|call| call.method != CursorMethod::Explain),
        Target::Database { call, .. } => {
            matches!(call.method, DbMethod::GetCollectionNames | DbMethod::Stats)
        }
    };
    reads_rows && statement_verdict(target) == Some(Verdict::READ)
}

/// Whether `text` is a statement `.explain(verbosity)` can be put on the end
/// of, and why not when it is not. Only a lone read is: Analyze runs what it
/// explains, so a statement that writes, or that cannot be read whole, is
/// refused here for both modes rather than trusted to the server's `explain`.
pub(crate) fn explainable(text: &str) -> Result<(), String> {
    let refusal = "Explain takes one find, aggregate, countDocuments or distinct statement.";
    let statements = parse(text).map_err(|error| error.message)?;
    let [
        Statement {
            span,
            target: Target::Collection { call, cursor, .. },
        },
    ] = statements.as_slice()
    else {
        return Err(refusal.into());
    };
    // A `;` or a comment after the statement would take the suffix with it.
    if span.end != text.trim_end().len() {
        return Err(refusal.into());
    }
    match call.method {
        Method::Find | Method::Aggregate | Method::CountDocuments | Method::Distinct => {}
        Method::FindOne
        | Method::EstimatedDocumentCount
        | Method::GetIndexes
        | Method::InsertOne
        | Method::InsertMany
        | Method::UpdateOne
        | Method::UpdateMany
        | Method::ReplaceOne
        | Method::DeleteOne
        | Method::DeleteMany
        | Method::FindOneAndUpdate
        | Method::FindOneAndReplace
        | Method::FindOneAndDelete
        | Method::CreateIndex
        | Method::CreateIndexes
        | Method::DropIndex
        | Method::DropIndexes
        | Method::Drop
        | Method::RenameCollection => return Err(refusal.into()),
    }
    if cursor
        .iter()
        .any(|call| call.method == CursorMethod::Explain)
    {
        return Err("The statement already asks for a plan.".into());
    }
    if classify(text) != Verdict::READ {
        return Err("Only a statement that reads can be explained.".into());
    }
    Ok(())
}

/// The Explain mode of a lone statement the user ended in `.explain(…)`
/// themselves. Any verbosity that runs the plan is Analyze, as `true` and
/// `allPlansExecution` do alongside `executionStats`.
pub(crate) fn typed_explain(text: &str) -> Option<ExplainMode> {
    let statements = parse(text).ok()?;
    let [
        Statement {
            target: Target::Collection { cursor, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return None;
    };
    let explain = cursor
        .last()
        .filter(|call| call.method == CursorMethod::Explain)?;
    Some(match explain.args.first().map(|arg| &arg.value) {
        Some(Value::Bool(true)) => ExplainMode::Analyze,
        Some(Value::String(verbosity))
            if verbosity == "executionStats" || verbosity == "allPlansExecution" =>
        {
            ExplainMode::Analyze
        }
        _ => ExplainMode::Plan,
    })
}

/// `None` for a statement whose effect cannot be read off it: a command not
/// on the whitelist.
///
/// A `$out` or `$merge` counts in every argument, options and chained calls
/// included, not only where a method takes a pipeline: one where the executor
/// is expected to ignore it would be trusting the executor.
fn statement_verdict(target: &Target) -> Option<Verdict> {
    let values = scanned(target);
    let verdict = match target {
        Target::Show(Show::Databases | Show::Collections) => Verdict::READ,
        Target::Database { call, .. } => match call.method {
            DbMethod::RunCommand | DbMethod::AdminCommand => command_verdict(values.first()?)?,
            DbMethod::GetCollectionNames | DbMethod::Stats => Verdict::READ,
            DbMethod::CreateCollection | DbMethod::CreateView => Verdict::WRITE,
            DbMethod::DropDatabase => Verdict::destroys(Destructive::Drop),
        },
        Target::Collection { call, .. } => collection_verdict(call),
    };
    // A `$out` or `$merge` counts wherever it is, a comment included; a
    // JavaScript operator counts everywhere but in a comment, which the server
    // never evaluates.
    let args: Vec<&Value> = match target {
        Target::Show(_) => Vec::new(),
        Target::Database { call, .. } => call.args.iter().map(|arg| &arg.value).collect(),
        Target::Collection { call, cursor, .. } => call
            .args
            .iter()
            .chain(cursor.iter().flat_map(|chained| &chained.args))
            .map(|arg| &arg.value)
            .collect(),
    };
    let stages = args.into_iter().fold(verdict, |verdict, value| {
        verdict.max(out_verdict(value, false))
    });
    Some(values.iter().fold(stages, |verdict, value| {
        verdict.max(out_verdict(value, true))
    }))
}

/// Every argument of `target`'s call and of its chained calls, as the
/// JavaScript checks read them, less what MongoDB defines as a comment: the
/// top-level `comment` of a command document and the argument of a chained
/// `.comment(…)`. A comment is metadata the server logs and never evaluates,
/// so a `$where` in one is no script; the command's filter is still read.
fn scanned(target: &Target) -> Vec<Value> {
    match target {
        Target::Show(_) => Vec::new(),
        Target::Database { call, .. } => {
            let command = matches!(call.method, DbMethod::RunCommand | DbMethod::AdminCommand);
            call.args
                .iter()
                .enumerate()
                .map(|(at, arg)| match (&arg.value, command && at == 0) {
                    (Value::Document(fields), true) => Value::Document(
                        fields
                            .iter()
                            .filter(|(key, _)| key != "comment")
                            .cloned()
                            .collect(),
                    ),
                    (value, _) => value.clone(),
                })
                .collect()
        }
        Target::Collection { call, cursor, .. } => call
            .args
            .iter()
            .chain(
                cursor
                    .iter()
                    .filter(|chained| chained.method != CursorMethod::Comment)
                    .flat_map(|chained| &chained.args),
            )
            .map(|arg| arg.value.clone())
            .collect(),
    }
}

fn collection_verdict(call: &Call<Method>) -> Verdict {
    let unfiltered = !narrows(call.args.first().map(|arg| &arg.value));
    match call.method {
        Method::Find
        | Method::FindOne
        | Method::Aggregate
        | Method::CountDocuments
        | Method::EstimatedDocumentCount
        | Method::Distinct
        | Method::GetIndexes => Verdict::READ,
        Method::InsertOne
        | Method::InsertMany
        | Method::UpdateOne
        | Method::DeleteOne
        | Method::FindOneAndUpdate
        | Method::FindOneAndReplace
        | Method::FindOneAndDelete
        | Method::UpdateMany
        | Method::ReplaceOne
        | Method::CreateIndex
        | Method::CreateIndexes => Verdict::WRITE,
        // The exact counterpart of SQL's DELETE without WHERE, and the only
        // one: an unqualified UPDATE is a plain write there, so `updateMany({})`
        // is one here, and `findOneAndDelete({})` removes a single document.
        Method::DeleteMany if unfiltered => Verdict::destroys(Destructive::UnfilteredDelete),
        Method::DeleteMany => Verdict::WRITE,
        Method::Drop | Method::DropIndex | Method::DropIndexes => {
            Verdict::destroys(Destructive::Drop)
        }
        // `dropTarget` drops the collection already holding the new name.
        // Anything but an absent or literal `false` second argument is read as
        // asking for it.
        Method::RenameCollection => match call.args.get(1).map(|arg| &arg.value) {
            None | Some(Value::Bool(false)) => Verdict::WRITE,
            Some(_) => Verdict::destroys(Destructive::Drop),
        },
    }
}

/// Whether a filter names any condition. A missing or non-document filter
/// does not, and neither does a `$comment`, which only labels the operation.
fn narrows(filter: Option<&Value>) -> bool {
    matches!(
        filter,
        Some(Value::Document(fields)) if fields.iter().any(|(key, _)| key != "$comment")
    )
}

/// What a `runCommand` or `adminCommand` does, by its name. A command that has
/// a helper here classifies as its helper does, so spelling it as a command is
/// never a way past the gate the helper meets. `None` for every other command:
/// off the read list, it is unreadable, as unparseable SQL is.
fn command_verdict(command: &Value) -> Option<Verdict> {
    let (name, fields): (&str, &[(String, Value)]) = match command {
        Value::String(name) => (name, &[]),
        Value::Document(fields) => (fields.first()?.0.as_str(), fields),
        _ => return None,
    };
    let field = |key: &str| {
        fields
            .iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value)
    };
    let verdict = match name {
        "drop"
        | "dropDatabase"
        | "dropIndexes"
        | "deleteIndexes"
        | "dropUser"
        | "dropAllUsersFromDatabase"
        | "dropRole"
        | "dropAllRolesFromDatabase"
        | "shutdown" => Verdict::destroys(Destructive::Drop),
        // `limit: 0` deletes every match, so an entry with no condition and no
        // limit of one is `deleteMany({})`.
        "delete" => {
            let deletes_all = |entry: &Value| match entry {
                Value::Document(entry) => {
                    let get = |key: &str| entry.iter().find(|(k, _)| k == key).map(|(_, v)| v);
                    !narrows(get("q")) && get("limit").and_then(integer) != Some(1)
                }
                _ => false,
            };
            match field("deletes") {
                Some(Value::Array(entries)) if entries.iter().any(deletes_all) => {
                    Verdict::destroys(Destructive::UnfilteredDelete)
                }
                _ => Verdict::WRITE,
            }
        }
        "renameCollection" => match field("dropTarget") {
            None | Some(Value::Bool(false)) => Verdict::WRITE,
            Some(_) => Verdict::destroys(Destructive::Drop),
        },
        "insert" | "update" | "findAndModify" | "createIndexes" | "create" => Verdict::WRITE,
        "aggregate" => out_verdict(command, true),
        _ => return command_reads(command).then_some(Verdict::READ),
    };
    Some(verdict)
}

/// The commands `runCommand` may run in Read-only: each reads and nothing
/// else. Anything off the list is unreadable, as unparseable SQL is.
const READ_COMMANDS: [&str; 19] = [
    "find",
    "aggregate",
    "count",
    "distinct",
    "listCollections",
    "listIndexes",
    "listDatabases",
    "dbStats",
    "collStats",
    "serverStatus",
    "buildInfo",
    "hello",
    "isMaster",
    "ping",
    "connectionStatus",
    "currentOp",
    "hostInfo",
    "getParameter",
    "explain",
];

/// Whether a command reads and nothing else. The server dispatches on the
/// first key, compared exactly. An `explain` is only as safe as the command it
/// explains, which is held to the same list.
fn command_reads(command: &Value) -> bool {
    let (name, explained) = match command {
        Value::String(name) => (name.as_str(), None),
        Value::Document(fields) => match fields.first() {
            Some((name, value)) => (name.as_str(), Some(value)),
            None => return false,
        },
        _ => return false,
    };
    if writes_out(command) || !READ_COMMANDS.contains(&name) {
        return false;
    }
    match (name, explained) {
        ("explain", Some(inner @ Value::Document(_))) => command_reads(inner),
        ("explain", _) => false,
        _ => true,
    }
}

/// The operators that run JavaScript inside the database process. Rated Full,
/// not Write: arbitrary code in the server is a different order of thing from
/// a write, and a Read-write profile would run it with no prompt at all.
/// Three rules read this list -- [`out_verdict`], the filter bar's
/// `browse::runs_code` and the agent path's [`runs_script`] -- so an operator
/// added here reaches all three.
const JS_OPERATORS: &[&str] = &["$where", "$function", "$accumulator"];

/// The expression whose argument is data: the server returns it as it is and
/// reads no operator inside it, so the walks above do not look in it. Not a
/// query operator, so a filter cannot use it to hide a `$where`.
const LITERAL: &str = "$literal";

/// What a `$out`, `$merge` or, with `javascript`, a JavaScript operator
/// anywhere in `value` does.
/// `$out` replaces its target collection whole, as `CREATE OR REPLACE TABLE …
/// AS SELECT` does, so it is a drop; `$merge` writes into what is there.
fn out_verdict(value: &Value, javascript: bool) -> Verdict {
    match value {
        Value::Document(fields) => fields.iter().fold(Verdict::READ, |verdict, (key, value)| {
            let stage = match key.as_str() {
                LITERAL => return verdict,
                "$out" => Verdict::destroys(Destructive::Drop),
                "$merge" => Verdict::WRITE,
                // Not `browse::runs_code`, which also flags a string where
                // `$or` wants documents -- the filter bar's rule, not this one.
                operator if javascript && JS_OPERATORS.contains(&operator) => Verdict::FULL,
                _ => Verdict::READ,
            };
            verdict.max(stage).max(out_verdict(value, javascript))
        }),
        Value::Array(values) => values.iter().fold(Verdict::READ, |verdict, value| {
            verdict.max(out_verdict(value, javascript))
        }),
        _ => Verdict::READ,
    }
}

/// Whether a `$out` or `$merge` stage appears anywhere in `value`. Searched
/// for at any depth rather than only at the top of a pipeline: the server
/// refuses one nested where it cannot run, and a classifier that looked only
/// where it can would be trusting that refusal.
fn writes_out(value: &Value) -> bool {
    match value {
        Value::Document(fields) => fields
            .iter()
            .any(|(key, value)| key == "$out" || key == "$merge" || writes_out(value)),
        Value::Array(values) => values.iter().any(writes_out),
        _ => false,
    }
}

const NO_EDITS: &str = "There are no edits to apply.";
const NO_KEY: &str = "dbdelve cannot name an edited row by its primary key.";

/// Each pending row as one `updateOne` that names the document by its key
/// and `$set`s each edited field, one statement per row, in order.
///
/// Nothing brackets the batch (`Engine::transaction_start` is `None`): the
/// statements run one at a time, and a failure says which one failed and
/// that the ones before it ran.
///
/// Each new value is read as the type its cell held ([`coerce`]), and text
/// that does not read as one is the error, never a string in its place.
pub(crate) fn update_batch(rows: &[PendingRow]) -> Result<String, String> {
    if rows.is_empty() {
        return Err(NO_EDITS.into());
    }
    let mut statements = Vec::with_capacity(rows.len());
    for row in rows {
        let mut sets = Vec::with_capacity(row.sets.len());
        for (field, value) in &row.sets {
            if !writable_field(field) {
                return Err(unwritable_field(field));
            }
            let value = match value {
                NewValue::Value(text) => typed(field, text, type_of(&row.types, field))?,
                NewValue::Null => Value::Null,
                NewValue::Default => {
                    return Err(format!(
                        "{field}: MongoDB has no default for a field to take."
                    ));
                }
                NewValue::Bytes(_) => {
                    return Err(format!("{field}: binary values cannot be edited here."));
                }
            };
            sets.push((field.clone(), value));
        }
        statements.push(format!(
            "{}.updateOne({}, {{$set: {}}});",
            collection(&row.table),
            key_filter(&row.keys, &row.types)?,
            spelled(&Value::Document(sets))
        ));
    }
    Ok(statements.join("\n"))
}

/// A draft's marked, edited and added documents as one statement per document:
/// the `deleteOne`s, then the `updateOne`s, then the `insertOne`s, each group in
/// the order given. The MongoDB counterpart of [`crate::sql::draft_batch`].
///
/// Nothing brackets it (`Engine::transaction_start` is `None`): the statements
/// run in this order and the run stops at the first one that fails. A document
/// is named by its `_id` alone, so a delete whose key has a null in it cannot
/// be written.
///
/// Every statement ends `;`, and the error is `There are no edits to apply.`
/// when all three lists are empty.
//
// ponytail: the order is fixed (deletes, updates, inserts), not
// dependency-sorted, as `sql::draft_batch`'s is. Each statement names its
// document by `_id` and none reads what another wrote, so the order only has to
// be one the review can state. A draft whose statements depend on each other
// would need a sort by what each reads.
pub(crate) fn draft_batch(
    deletes: &[crate::sql::DraftDelete],
    updates: &[PendingRow],
    inserts: &[crate::sql::DraftInsert],
) -> Result<String, String> {
    if deletes.is_empty() && updates.is_empty() && inserts.is_empty() {
        return Err(NO_EDITS.into());
    }
    let mut statements = Vec::with_capacity(deletes.len() + updates.len() + inserts.len());
    for row in deletes {
        if !row.null_keys.is_empty() {
            return Err(NO_KEY.into());
        }
        let keys: Vec<(&str, &str)> = row
            .keys
            .iter()
            .map(|(field, text)| (field.as_str(), text.as_str()))
            .collect();
        statements.push(terminated(&delete_row(&row.table, &keys, &row.types)?));
    }
    if !updates.is_empty() {
        statements.push(terminated(&update_batch(updates)?));
    }
    for row in inserts {
        let columns: Vec<(&str, Option<&str>)> = row
            .columns
            .iter()
            .map(|(field, value)| (field.as_str(), value.as_deref()))
            .collect();
        statements.push(terminated(&insert_row(&row.table, &columns, &row.types)?));
    }
    Ok(statements.join("\n"))
}

/// `statement` ending in one `;`, whether or not it came with one.
fn terminated(statement: &str) -> String {
    format!("{};", statement.trim_end_matches(';'))
}

/// One `insertOne` of the fields the form filled. A field left empty is left
/// out of the document rather than written as a null; a null is the field's
/// null toggle. A field's sampled type decides how its text reads when the
/// sample saw one type there, and otherwise the text is read as a literal.
pub(crate) fn insert_row(
    table: &str,
    columns: &[(&str, Option<&str>)],
    types: &[(String, String)],
) -> Result<String, String> {
    let fields = document(columns, |_, field| type_of(types, field), false)?;
    if fields.is_empty() {
        return Err("There is nothing in this row to insert.".into());
    }
    Ok(format!(
        "{}.insertOne({})",
        collection(table),
        spelled(&Value::Document(fields))
    ))
}

/// The fields of one document, each value read as the type its field was
/// sampled as, which `type_of` names for the field at that position. A `None`
/// is a null. `keep_empty` keeps a field of empty text, which the insert form
/// leaves out as a field left empty.
fn document<'t>(
    columns: &[(&str, Option<&str>)],
    type_of: impl Fn(usize, &str) -> Option<&'t str>,
    keep_empty: bool,
) -> Result<Vec<(String, Value)>, String> {
    let mut fields = Vec::with_capacity(columns.len());
    for (at, &(field, value)) in columns.iter().enumerate() {
        let value = match value {
            None => Value::Null,
            Some("") if !keep_empty => continue,
            Some(text) => typed(field, text, sampled_type(type_of(at, field)))?,
        };
        fields.push((field.to_owned(), value));
    }
    if let Some((field, _)) = fields.iter().find(|(field, _)| field.starts_with('$')) {
        return Err(unwritable_field(field));
    }
    Ok(fields)
}

/// A row's cells by column name, and the type each was read as, in the same
/// order: a type is found by its cell's position, not looked up by name.
pub(crate) type ResultRow<'a> = (Vec<(&'a str, Option<&'a str>)>, Vec<Option<&'a str>>);

/// The `insertOne` of one row, or the `insertMany` of several, that writes
/// result rows back into `table`: each row's own fields, with the types its
/// cells were read as, and a field it does not have left out. What a copy of a
/// result as INSERTs writes on MongoDB.
pub(crate) fn insert_result_rows(table: &str, rows: &[ResultRow<'_>]) -> Result<String, String> {
    let documents: Vec<String> = rows
        .iter()
        .map(|(columns, types)| {
            document(columns, |at, _| types.get(at).copied().flatten(), true)
                .map(|fields| spelled(&Value::Document(fields)))
        })
        .collect::<Result<_, String>>()?;
    Ok(match documents.as_slice() {
        [] => return Err("There are no rows to insert.".into()),
        [one] => format!("{}.insertOne({one})", collection(table)),
        _ => format!(
            "{}.insertMany([{}])",
            collection(table),
            documents.join(",\n")
        ),
    })
}

/// `text` as the shell reads it for a cell of type `tag`: the literal of its
/// type, or a double-quoted string when the text is no literal of it.
pub(crate) fn shell_literal(text: &str, tag: Option<&str>) -> String {
    match coerce(text, tag) {
        Ok(value) if operator_free(&value) => spelled(&value),
        _ => quoted(text),
    }
}

/// One `insertMany` of an import chunk. A `None` leaves the field out of its
/// document, where a `Value::Null` writes a null.
pub(crate) fn insert_many(
    table: &str,
    columns: &[&str],
    rows: &[Vec<Option<&ImportValue>>],
) -> Result<String, String> {
    if let Some(field) = columns.iter().find(|field| !writable_field(field)) {
        return Err(unwritable_field(field));
    }
    let documents: Vec<String> = rows
        .iter()
        .map(|row| {
            let fields = columns
                .iter()
                .zip(row)
                .filter_map(|(&field, value)| {
                    let value = imported(value.as_ref()?);
                    Some(value.map(|value| (field.to_owned(), value)))
                })
                .collect::<Result<_, String>>()?;
            Ok(spelled(&Value::Document(fields)))
        })
        .collect::<Result<_, String>>()?;
    if documents.is_empty() {
        return Err("There are no rows to insert.".into());
    }
    Ok(format!(
        "{}.insertMany([{}])",
        collection(table),
        documents.join(",\n")
    ))
}

/// The BSON an imported value becomes, or why none holds it exactly.
pub(crate) fn imported(value: &ImportValue) -> Result<Value, String> {
    Ok(match value {
        ImportValue::Null => Value::Null,
        ImportValue::Text(text) => Value::String(text.clone()),
        ImportValue::Number(text) => exact_number(text)?,
        ImportValue::Bool(b) => Value::Bool(*b),
        ImportValue::Date { millis, .. } => Value::Date(*millis),
        ImportValue::Json(json) => from_json(json)?,
    })
}

/// A whole number that fits keeps its width, then a double where the double
/// is the number as written, then a Decimal128, unlike `number` above, which
/// is mongosh's rule for typed text (`1.0` is an Int32). A number none of them
/// holds exactly is refused rather than rounded.
fn exact_number(text: &str) -> Result<Value, String> {
    if let Ok(n) = text.parse::<i64>() {
        return Ok(i32::try_from(n).map_or(Value::Int64(n), Value::Int32));
    }
    let double = text.parse::<f64>().ok().filter(|d| d.is_finite());
    if let Some(d) = double.filter(|d| significand(text) == significand(&format!("{d:e}"))) {
        return Ok(Value::Double(d));
    }
    if significand(text).1.len() > 34 {
        return Err(format!(
            "`{text}` has more significant digits than a Decimal128 holds (34)"
        ));
    }
    Ok(Value::Decimal128(text.to_owned()))
}

/// A decimal text's sign, its digits without leading or trailing zeros, and
/// where the point falls among them, so `1.50`, `15e-1` and `1.5e0` compare equal.
fn significand(text: &str) -> (bool, String, i64) {
    let negative = text.starts_with('-');
    let body = text.trim_start_matches(['-', '+']);
    let (mantissa, exponent) = body.split_once(['e', 'E']).unwrap_or((body, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_start_matches('0');
    let point = whole.len() as i64 - (digits.len() - significant.len()) as i64
        + exponent.parse::<i64>().unwrap_or(0);
    match significant.trim_end_matches('0') {
        "" => (negative, String::new(), 0),
        digits => (negative, digits.to_owned(), point),
    }
}

fn from_json(json: &Json) -> Result<Value, String> {
    Ok(match json {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(text) => exact_number(text)?,
        Json::String(text) => Value::String(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(from_json).collect::<Result<_, _>>()?),
        Json::Object(fields) => extended_json(
            fields
                .iter()
                .map(|(key, value)| Ok((key.clone(), from_json(value)?)))
                .collect::<Result<_, String>>()?,
        )?,
    })
}

/// `value` as Canonical Extended JSON, which an import reads back as the same
/// value. `None` for `ObjectId()`, which names no value until it is sent.
pub(crate) fn extended(value: &Value) -> Option<Json> {
    let wrap = |key: &str, json: Json| Json::Object(vec![(key.to_owned(), json)]);
    let text = |text: String| Json::String(text);
    let number = |n: String| Json::Number(n);
    Some(match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int32(n) => number(n.to_string()),
        Value::Int64(n) => wrap("$numberLong", text(n.to_string())),
        Value::Double(n) => wrap(
            "$numberDouble",
            text(match n {
                n if n.is_nan() => "NaN".into(),
                n if n.is_infinite() && *n > 0.0 => "Infinity".into(),
                n if n.is_infinite() => "-Infinity".into(),
                n => format!("{n:?}"),
            }),
        ),
        Value::Decimal128(n) => wrap("$numberDecimal", text(n.clone())),
        Value::String(s) => text(s.clone()),
        Value::ObjectId(bytes) => wrap("$oid", text(hex::encode((*bytes)?))),
        Value::Date(millis) => wrap("$date", wrap("$numberLong", text(millis.to_string()))),
        Value::Binary { subtype, bytes } => wrap(
            "$binary",
            Json::Object(vec![
                ("base64".into(), text(STANDARD.encode(bytes))),
                ("subType".into(), text(format!("{subtype:02x}"))),
            ]),
        ),
        Value::Timestamp { t, i } => wrap(
            "$timestamp",
            Json::Object(vec![
                ("t".into(), number(t.to_string())),
                ("i".into(), number(i.to_string())),
            ]),
        ),
        Value::Regex { pattern, flags } => wrap(
            "$regularExpression",
            Json::Object(vec![
                ("pattern".into(), text(pattern.clone())),
                ("options".into(), text(flags.clone())),
            ]),
        ),
        Value::Code(code) => wrap("$code", text(code.clone())),
        Value::MinKey => wrap("$minKey", number("1".into())),
        Value::MaxKey => wrap("$maxKey", number("1".into())),
        Value::Document(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, value)| Some((key.clone(), extended(value)?)))
                .collect::<Option<_>>()?,
        ),
        Value::Array(values) => Json::Array(values.iter().map(extended).collect::<Option<_>>()?),
    })
}

/// One `deleteOne` naming the document by its key.
pub(crate) fn delete_row(
    table: &str,
    keys: &[(&str, &str)],
    types: &[(String, String)],
) -> Result<String, String> {
    let keys: Vec<(String, String)> = keys
        .iter()
        .map(|&(field, text)| (field.to_owned(), text.to_owned()))
        .collect();
    Ok(format!(
        "{}.deleteOne({})",
        collection(table),
        key_filter(&keys, types)?
    ))
}

/// Whether a `$set`, a generated filter or a sort can name `field` and reach
/// that field alone: a `.` would reach into a subdocument, and a leading `$`
/// is an operator. An empty name is refused with them rather than sent.
pub(crate) fn writable_field(field: &str) -> bool {
    !field.is_empty() && !field.contains('.') && !field.starts_with('$')
}

pub(crate) fn unwritable_field(field: &str) -> String {
    format!(
        "`{field}` is a field name DBDelve does not write: a `.` or a leading `$` would make it name another field or an operator."
    )
}

fn collection(table: &str) -> String {
    format!("db.getCollection({})", quoted(table))
}

/// `{_id: <value>}`, from the key's values as the server sent them.
fn key_filter(keys: &[(String, String)], types: &[(String, String)]) -> Result<String, String> {
    if keys.is_empty() {
        return Err(NO_KEY.into());
    }
    let fields = keys
        .iter()
        .map(|(field, text)| {
            let name = match field == "_id" {
                true => field.clone(),
                false => quoted(field),
            };
            Ok(format!(
                "{name}: {}",
                spelled(&typed(field, text, type_of(types, field))?)
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(format!("{{{}}}", fields.join(", ")))
}

fn type_of<'a>(types: &'a [(String, String)], field: &str) -> Option<&'a str> {
    types
        .iter()
        .find(|(name, _)| name == field)
        .map(|(_, data_type)| data_type.as_str())
}

/// The one type a sampled field held, nulls aside (`int | null` is `int`).
fn sampled_type(data_type: Option<&str>) -> Option<&str> {
    let mut types = data_type?.split(" | ").filter(|alias| *alias != "null");
    match (types.next(), types.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn typed(field: &str, text: &str, tag: Option<&str>) -> Result<Value, String> {
    let value = coerce(text, tag).map_err(|message| format!("{field}: {message}"))?;
    match operator_free(&value) {
        true => Ok(value),
        false => Err(format!(
            "{field}: a field name starting with `$` inside a value is an operator, which DBDelve does not write."
        )),
    }
}

/// The value `text` stands for in a cell whose value was of type `tag`, a
/// `$type` alias: the type is kept, so `42` in a long field is a long and in
/// a string field the two characters. A scalar takes its own plain spelling
/// (`42`, an ISO date, 24 hex digits for an ObjectId) or any literal of its
/// type; a document, an array and the rest take a literal. A null or a
/// missing field held no type to keep, so its text is a literal when it reads
/// as one and a string when it does not.
pub(crate) fn coerce(text: &str, tag: Option<&str>) -> Result<Value, String> {
    let tag = tag.unwrap_or("missing");
    let trimmed = text.trim();
    let plain = match tag {
        "null" | "missing" => {
            return Ok(read_literal(text).unwrap_or_else(|| Value::String(text.to_owned())));
        }
        "string" => return Ok(Value::String(text.to_owned())),
        "int" => trimmed.parse().ok().map(Value::Int32),
        "long" => trimmed.parse().ok().map(Value::Int64),
        "double" => trimmed.parse().ok().map(Value::Double),
        "decimal" => decimal(trimmed.to_owned()).ok(),
        "bool" => trimmed.parse().ok().map(Value::Bool),
        "date" => iso_date(trimmed).ok(),
        "objectId" => object_id(trimmed).ok(),
        // A UUID cell shows bare; any other binary shows as `BinData(…)`.
        "binData" => uuid(trimmed).ok(),
        _ => None,
    };
    let value = plain.or_else(|| match (tag, read_literal(text)?) {
        ("long", Value::Int32(n)) => Some(Value::Int64(n.into())),
        ("double", Value::Int32(n)) => Some(Value::Double(n.into())),
        (_, value) => Some(value),
    });
    match value {
        Some(value) if alias(&value) == tag => Ok(value),
        _ => {
            let shown: String = text.chars().take(40).collect();
            let more = if shown.len() < text.len() { "…" } else { "" };
            Err(format!(
                "`{shown}{more}` does not read as a value of type {tag}."
            ))
        }
    }
}

/// One literal standing alone, read as a statement's argument is. In
/// parentheses so a document is not read as a block, and with a newline
/// before the closing one so a trailing `//` comment cannot swallow it.
fn read_literal(text: &str) -> Option<Value> {
    let source = format!("({text}\n)");
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(&source, None)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let [statement] = parts(root)[..] else {
        return None;
    };
    let [group] = parts(statement)[..] else {
        return None;
    };
    let [value] = parts(group)[..] else {
        return None;
    };
    if statement.kind() != "expression_statement" || group.kind() != "parenthesized_expression" {
        return None;
    }
    Walk { source: &source }.value(value).ok()
}

/// The `$type` alias of a value's type.
fn alias(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Int32(_) => "int",
        Value::Int64(_) => "long",
        Value::Double(_) => "double",
        Value::Decimal128(_) => "decimal",
        Value::String(_) => "string",
        Value::ObjectId(_) => "objectId",
        Value::Date(_) => "date",
        Value::Binary { .. } => "binData",
        Value::Timestamp { .. } => "timestamp",
        Value::Regex { .. } => "regex",
        Value::Code(_) => "javascript",
        Value::MinKey => "minKey",
        Value::MaxKey => "maxKey",
        Value::Document(_) => "object",
        Value::Array(_) => "array",
    }
}

/// A value as a statement spells it, in the shell's constructors where a
/// bare spelling would read back as another type: `NumberLong("5")`, never
/// `5`, which is an int.
pub(crate) fn spelled(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Int32(n) => n.to_string(),
        Value::Int64(n) => format!("NumberLong(\"{n}\")"),
        Value::Double(n) if n.is_finite() && n.fract() != 0.0 => format!("{n:?}"),
        Value::Double(n) => format!(
            "Double({})",
            match n {
                n if n.is_nan() => "NaN".to_owned(),
                n if n.is_infinite() && *n > 0.0 => "Infinity".to_owned(),
                n if n.is_infinite() => "-Infinity".to_owned(),
                n => format!("{n:?}"),
            }
        ),
        Value::Decimal128(text) => format!("NumberDecimal({})", quoted(text)),
        Value::String(text) => quoted(text),
        Value::ObjectId(Some(bytes)) => format!("ObjectId(\"{}\")", hex::encode(bytes)),
        Value::ObjectId(None) => "ObjectId()".into(),
        Value::Date(millis) => {
            const ISO: &[BorrowedFormatItem] = format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            );
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(*millis) * 1_000_000)
                .ok()
                .and_then(|at| at.format(ISO).ok())
                .filter(|iso| iso_millis(iso) == Some((*millis, false)))
                .map_or_else(
                    || format!("{{$date: {{$numberLong: \"{millis}\"}}}}"),
                    |iso| format!("ISODate(\"{iso}\")"),
                )
        }
        Value::Binary { subtype, bytes } => {
            format!("BinData({subtype}, \"{}\")", STANDARD.encode(bytes))
        }
        Value::Timestamp { t, i } => format!("Timestamp({{ t: {t}, i: {i} }})"),
        Value::Regex { pattern, flags } => {
            format!("RegExp({}, {})", quoted(pattern), quoted(flags))
        }
        Value::Code(code) => format!("Code({})", quoted(code)),
        Value::MinKey => "MinKey()".into(),
        Value::MaxKey => "MaxKey()".into(),
        Value::Document(fields) if fields.is_empty() => "{}".into(),
        Value::Document(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(key, value)| format!("{}: {}", quoted(key), spelled(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(spelled).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// A JavaScript string literal, which a JSON string always is.
fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// No `$`-named field anywhere inside: with the Extended JSON wrappers already
/// read into the values they wrap, what is left starting with `$` is an
/// operator, and a literal holds none.
pub(crate) fn operator_free(value: &Value) -> bool {
    match value {
        Value::Document(fields) => fields
            .iter()
            .all(|(key, value)| !key.starts_with('$') && operator_free(value)),
        Value::Array(values) => values.iter().all(operator_free),
        _ => true,
    }
}

/// Whether `text` is a write DBDelve's grid could have generated, read back
/// out of the parse rather than trusted because `update_batch`, `insert_row`
/// or `delete_row` wrote it: `sql::is_generated_write` for MongoDB.
///
/// Exactly one of five shapes, on a collection of the connected database,
/// with no options and no cursor:
///
/// - one or more `updateOne`s on one collection, each filter exactly
///   `{_id: <literal>}` and each update exactly `{$set: {…}}` over distinct
///   plain field names;
/// - one `insertOne` of a non-empty document;
/// - one `insertMany` of a non-empty array of non-empty documents;
/// - one `deleteOne` whose filter is exactly `{_id: <literal>}`;
/// - a draft, as [`draft_batch`] writes it: two or more of the above's
///   `deleteOne`s, then `updateOne`s, then `insertOne`s on one collection, each
///   group possibly empty and each statement passing what it passes alone.
///
/// Every value is a literal with no `$`-named field anywhere inside it, so no
/// operator -- `$where` included -- can ride in on a value.
pub(crate) fn is_generated_write(text: &str) -> bool {
    let Ok(statements) = parse(text) else {
        return false;
    };
    let calls: Option<Vec<(&String, &Call<Method>)>> = statements
        .iter()
        .map(|statement| match &statement.target {
            Target::Collection {
                database: None,
                collection,
                call,
                cursor,
            } if cursor.is_empty() => Some((collection, call)),
            _ => None,
        })
        .collect();
    let Some(calls) = calls else {
        return false;
    };
    let Some((first, _)) = calls.first() else {
        return false;
    };
    if calls.iter().any(|(collection, _)| collection != first) {
        return false;
    }
    match calls.as_slice() {
        [(_, call)] if call.method == Method::InsertOne => {
            matches!(arguments(call)[..], [document] if literal_document(document))
        }
        [(_, call)] if call.method == Method::InsertMany => {
            matches!(arguments(call)[..], [Value::Array(documents)]
                if !documents.is_empty() && documents.iter().all(literal_document))
        }
        [(_, call)] if call.method == Method::DeleteOne => {
            matches!(arguments(call)[..], [filter] if names_by_id(filter))
        }
        calls
            if calls.len() > 1
                && calls
                    .iter()
                    .any(|(_, call)| call.method != Method::UpdateOne) =>
        {
            draft_sequence(calls)
        }
        calls => calls.iter().all(|(_, call)| {
            call.method == Method::UpdateOne
                && matches!(arguments(call)[..], [filter, update]
                    if names_by_id(filter) && sets_only(update))
        }),
    }
}

/// Whether `calls`, which are two or more on one collection, read as a draft:
/// `deleteOne`s, then `updateOne`s, then `insertOne`s, each passing the test
/// its single shape passes. Any other method, and any order but that one, is
/// refused: a `deleteOne` after an `insertOne` would be a delete the draft
/// never reviewed in its place.
fn draft_sequence(calls: &[(&String, &Call<Method>)]) -> bool {
    let rank = |method| match method {
        Method::DeleteOne => Some(0),
        Method::UpdateOne => Some(1),
        Method::InsertOne => Some(2),
        _ => None,
    };
    let Some(ranks) = calls
        .iter()
        .map(|(_, call)| rank(call.method))
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    ranks.is_sorted()
        && calls.iter().all(|(_, call)| match call.method {
            Method::DeleteOne => matches!(arguments(call)[..], [filter] if names_by_id(filter)),
            Method::UpdateOne => matches!(arguments(call)[..], [filter, update]
                if names_by_id(filter) && sets_only(update)),
            _ => matches!(arguments(call)[..], [document] if literal_document(document)),
        })
}

/// `sql::delete_matches_key` for MongoDB: whether `text` is one `deleteOne`
/// whose filter names exactly `keys`, as a set. A readout, not a gate.
pub(crate) fn delete_matches_key(text: &str, keys: &[&str]) -> bool {
    let Ok(statements) = parse(text) else {
        return false;
    };
    let [
        Statement {
            target: Target::Collection { call, .. },
            ..
        },
    ] = statements.as_slice()
    else {
        return false;
    };
    let [
        Arg {
            value: Value::Document(fields),
            ..
        },
    ] = call.args.as_slice()
    else {
        return false;
    };
    call.method == Method::DeleteOne
        && distinct(fields)
        && fields.len() == keys.len()
        && fields
            .iter()
            .all(|(field, _)| keys.contains(&field.as_str()))
}

/// How many `deleteOne`s `text`, a draft, holds, when each names exactly `keys`
/// as a set on `collection` of the connected database: the readout the gate
/// cannot give (which documents, on which collection), for the caller to compare
/// with the documents it marked. The MongoDB counterpart of
/// [`crate::sql::draft_deletes_match`].
///
/// Every statement's method is read from the parse, never from the caller, and
/// only the three a draft holds are read at all: any other method, text that
/// does not parse, and text with no statement are `None`. An `updateOne` or an
/// `insertOne` is not counted, but must be on `collection` too, an
/// `updateOne`'s filter naming exactly `keys`. Their shape is the gate's to
/// check ([`is_generated_write`]), as is the order.
pub(crate) fn draft_deletes_match(text: &str, keys: &[&str], collection: &str) -> Option<usize> {
    let statements = parse(text).ok()?;
    if statements.is_empty() {
        return None;
    }
    let mut deletes = 0;
    for statement in &statements {
        let Target::Collection {
            database,
            collection: named,
            call,
            ..
        } = &statement.target
        else {
            return None;
        };
        let names_keys = |filter: Option<&Arg>| match filter {
            Some(Arg {
                value: Value::Document(fields),
                ..
            }) => {
                distinct(fields)
                    && fields.len() == keys.len()
                    && fields
                        .iter()
                        .all(|(field, _)| keys.contains(&field.as_str()))
            }
            _ => false,
        };
        let keyed = match call.method {
            Method::InsertOne => true,
            Method::UpdateOne => names_keys(call.args.first()),
            Method::DeleteOne => {
                deletes += 1;
                call.args.len() == 1 && names_keys(call.args.first())
            }
            _ => return None,
        };
        if database.is_some() || named != collection || !keyed {
            return None;
        }
    }
    Some(deletes)
}

/// A non-empty document of distinct fields with no operator anywhere in it.
fn literal_document(document: &Value) -> bool {
    matches!(document, Value::Document(fields)
        if !fields.is_empty() && distinct(fields) && operator_free(document))
}

/// `{_id: <value>}` alone, where the value is one an equality finds only
/// itself by: not a regex, which a filter matches as a pattern; not an array,
/// which matches its elements; not null, which matches a missing field; not a
/// fresh `ObjectId()`, which names nothing yet.
fn names_by_id(filter: &Value) -> bool {
    let Value::Document(fields) = filter else {
        return false;
    };
    matches!(fields.as_slice(), [(key, value)] if key == "_id"
        && operator_free(value)
        && !matches!(value, Value::Regex { .. } | Value::Array(_) | Value::Null | Value::ObjectId(None)))
}

/// `{$set: {…}}` alone, over at least one field, each named so it reaches
/// itself alone and not `_id`, and each set to a literal.
fn sets_only(update: &Value) -> bool {
    let Value::Document(fields) = update else {
        return false;
    };
    matches!(fields.as_slice(), [(set, Value::Document(sets))] if set == "$set"
    && !sets.is_empty()
    && distinct(sets)
    && sets.iter().all(|(field, value)| {
        writable_field(field) && field != "_id" && operator_free(value)
    }))
}

fn arguments(call: &Call<Method>) -> Vec<&Value> {
    call.args.iter().map(|arg| &arg.value).collect()
}

fn distinct(fields: &[(String, Value)]) -> bool {
    fields
        .iter()
        .enumerate()
        .all(|(at, (key, _))| fields[..at].iter().all(|(other, _)| other != key))
}

/// `text` laid out over lines and indented by bracket depth: the same tokens
/// and every comment, with only the whitespace between them changed.
///
/// Token-level, as `sql::format` is through sqlformat, and for the same reason:
/// regenerating a statement from what it parsed to drops the comments and
/// respells the literals. A JavaScript formatter crate would be that
/// regeneration (dprint's and Biome's both reprint a syntax tree, and bring a
/// second parser with them), so the layout here walks the tree-sitter tokens
/// this module already reads statements with.
///
/// Refused, never guessed, when a statement does not read, and when the layout
/// would read back as anything else: a line break is a statement boundary in
/// this language, so the result is parsed again and must say exactly what the
/// buffer said. Text between statements -- comments, blank lines, the `;`s --
/// is kept as written, and so is a `show` line.
//
// ponytail: a chain outside every bracket keeps the line breaks it was written
// with, however long its line runs. Breaking before each `.sort(…)` past the
// width is the upgrade if long one-line chains turn out to be common.
pub(crate) fn format(text: &str) -> Result<String, &'static str> {
    const UNREADABLE: &str = "Not formatting: a statement in the buffer does not parse.";
    let _clock = HeldClock::hold();
    let statements = parse(text).map_err(|_| UNREADABLE)?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .map_err(|_| UNREADABLE)?;

    let mut formatted = String::with_capacity(text.len());
    let mut written = 0;
    for statement in &statements {
        let span = statement.span.clone();
        formatted += &text[written..span.start];
        let source = &text[span.clone()];
        match (&statement.target, parser.parse(source, None)) {
            (Target::Show(_), _) | (_, None) => formatted += source,
            (_, Some(tree)) if tree.root_node().has_error() => formatted += source,
            (_, Some(tree)) => {
                let line = text[..span.start].rfind('\n').map_or(0, |at| at + 1);
                let indent = &text[line..span.start];
                let indent = &indent[..indent.len() - indent.trim_start_matches([' ', '\t']).len()];
                formatted += &lay_out(source, &tree, indent);
            }
        }
        written = span.end;
    }
    formatted += &text[written..];

    let reread = parse(&formatted).map_err(|_| UNREADABLE)?;
    let same = reread.len() == statements.len()
        && reread
            .iter()
            .zip(&statements)
            .all(|(after, before)| unspanned(&after.target) == unspanned(&before.target));
    match same {
        true => Ok(formatted),
        false => Err("Not formatting: the new layout would read as different statements."),
    }
}

/// Whether `at` falls strictly inside a comment, a string, a template, a regex
/// or any other single token of `text`, rather than between two. Yes when the
/// grammar does not load, so a selection is refused rather than guessed at.
pub(crate) fn splits_a_token(text: &str, at: usize) -> bool {
    let mut parser = Parser::new();
    let Some(tree) = parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()
        .and_then(|()| parser.parse(text, None))
    else {
        return true;
    };
    let mut node = tree.root_node().descendant_for_byte_range(at, at);
    while let Some(inner) = node {
        let token = inner.child_count() == 0
            || matches!(
                inner.kind(),
                "string" | "template_string" | "regex" | "comment"
            );
        if token && inner.start_byte() < at && at < inner.end_byte() {
            return true;
        }
        node = inner.parent();
    }
    false
}

/// How wide a bracket may stand on one line before its items go one per line.
const FORMAT_WIDTH: usize = 80;
const FORMAT_INDENT: usize = 2;

struct Token<'s> {
    text: &'s str,
    /// The source between the previous token and this one.
    gap: &'s str,
}

impl Token<'_> {
    fn is(&self, text: &str) -> bool {
        self.text == text
    }

    fn opens(&self) -> bool {
        matches!(self.text, "(" | "[" | "{")
    }

    fn closes(&self) -> bool {
        matches!(self.text, ")" | "]" | "}")
    }

    fn is_line_comment(&self) -> bool {
        self.text.starts_with("//")
    }

    fn is_comment(&self) -> bool {
        self.text.starts_with("//") || self.text.starts_with("/*")
    }
}

/// The statement's tokens: the grammar's leaves, with a string, regex or
/// comment held whole however the grammar divides it inside.
fn tokens<'s>(source: &'s str, tree: &Tree) -> Vec<Token<'s>> {
    fn collect(node: Node, out: &mut Vec<Range<usize>>) {
        let whole = matches!(
            node.kind(),
            "string" | "template_string" | "regex" | "comment"
        );
        if whole || node.child_count() == 0 {
            if !node.byte_range().is_empty() {
                out.push(node.byte_range());
            }
            return;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            collect(child, out);
        }
    }
    let mut ranges = Vec::new();
    collect(tree.root_node(), &mut ranges);
    let mut end = 0;
    ranges
        .into_iter()
        .map(|range| {
            let token = Token {
                text: &source[range.clone()],
                gap: &source[end..range.start],
            };
            end = range.end;
            token
        })
        .collect()
}

/// What stands between two tokens on one line. Whitespace is only ever
/// dropped beside punctuation; anywhere else the source's choice stands, so
/// two tokens it kept apart are never run together.
fn spacing(prev: &Token, next: &Token) -> &'static str {
    let tight = matches!(next.text, "," | ":" | ";" | ")" | "]" | ".")
        || matches!(prev.text, "(" | "[" | ".");
    if tight || (prev.is("{") && next.is("}")) {
        ""
    } else if prev.is("{") || next.is("}") || matches!(prev.text, "," | ":") {
        " "
    } else if next.is("(") || next.gap.is_empty() {
        ""
    } else {
        " "
    }
}

struct Frame {
    broken: bool,
    /// The indent of the line the bracket opened on, which its closer returns to.
    outer: usize,
}

/// One statement laid out, its continuation lines under `indent`.
fn lay_out(source: &str, tree: &Tree, indent: &str) -> String {
    let tokens = tokens(source, tree);
    let mut closer = vec![0; tokens.len()];
    let mut open = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        if token.opens() {
            open.push(at);
        } else if token.closes()
            && let Some(opener) = open.pop()
        {
            closer[opener] = at;
        }
    }
    let flat = |from: usize, to: usize| {
        (from..=to)
            .map(|at| {
                let before = match at {
                    0 => "",
                    _ if at == from => "",
                    _ => spacing(&tokens[at - 1], &tokens[at]),
                };
                before.len() + tokens[at].text.chars().count()
            })
            .sum::<usize>()
    };

    let mut out = String::new();
    let mut column = indent.chars().count();
    let mut line_indent = 0;
    let mut frames: Vec<Frame> = Vec::new();
    let mut pending = false;
    for (at, token) in tokens.iter().enumerate() {
        let inner = frames
            .iter()
            .rev()
            .find(|frame| frame.broken)
            .map_or(FORMAT_INDENT, |frame| frame.outer + FORMAT_INDENT);
        let break_to = if token.closes() {
            frames
                .last()
                .filter(|frame| frame.broken)
                .map(|frame| frame.outer)
        } else {
            let on_new_line = at > 0 && token.gap.contains('\n');
            // A comment trailing an item stays on the item's line.
            let trails = token.is_comment() && !on_new_line;
            // Outside every bracket a line break is the user's, and keeping
            // one is what keeps `.sort(…)` continuing the statement above.
            let kept = on_new_line && (token.is_comment() || frames.is_empty());
            ((pending && !trails) || kept).then_some(inner)
        };
        match break_to {
            Some(level) => {
                out.push('\n');
                out += indent;
                out += &" ".repeat(level);
                column = indent.chars().count() + level;
                line_indent = level;
                pending = false;
            }
            None if at > 0 => {
                let space = spacing(&tokens[at - 1], token);
                out += space;
                column += space.len();
            }
            None => {}
        }
        let opened_at = column;
        out += token.text;
        column = match token.text.rfind('\n') {
            Some(newline) => token.text[newline + 1..].chars().count(),
            None => column + token.text.chars().count(),
        };

        if token.opens() {
            let close = closer[at];
            let hugs = close > at + 2 && tokens[at + 1].opens() && closer[at + 1] == close - 1;
            let forced = tokens[at + 1..close].iter().any(Token::is_line_comment)
                || tokens[at + 1..=close]
                    .iter()
                    .any(|token| token.gap.contains('\n') || token.text.contains('\n'));
            let broken =
                close > at + 1 && !hugs && (forced || opened_at + flat(at, close) > FORMAT_WIDTH);
            frames.push(Frame {
                broken,
                outer: line_indent,
            });
            pending |= broken;
        } else if token.closes() {
            frames.pop();
        } else if token.is(",") && frames.last().is_some_and(|frame| frame.broken) {
            pending = true;
        }
        if token.is_line_comment() {
            pending = true;
        }
    }
    out
}

/// A statement's reading with every span dropped, so two layouts of it compare
/// equal.
fn unspanned(target: &Target) -> Target {
    fn call<M: Copy>(call: &Call<M>) -> Call<M> {
        Call {
            method: call.method,
            args: call
                .args
                .iter()
                .map(|arg| Arg {
                    value: arg.value.clone(),
                    span: 0..0,
                    items: Vec::new(),
                })
                .collect(),
            span: 0..0,
        }
    }
    match target {
        Target::Show(show) => Target::Show(*show),
        Target::Database {
            database,
            call: db_call,
        } => Target::Database {
            database: database.clone(),
            call: call(db_call),
        },
        Target::Collection {
            database,
            collection,
            call: method,
            cursor,
        } => Target::Collection {
            database: database.clone(),
            collection: collection.clone(),
            call: call(method),
            cursor: cursor.iter().map(call).collect(),
        },
    }
}

/// What the word being typed at `at` completes, read off a half-typed buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Completing {
    /// After `db.`: a collection, or a method of the database.
    Database,
    /// After `db.<collection>.`: one of the methods this module reads.
    Collection,
    /// After `find(…).` or `aggregate(…).`: a cursor method.
    Cursor,
    /// Inside a document or array: an operator, or a field of the collection
    /// the call is on, when it names one.
    Document { collection: Option<String> },
}

/// The `$` operators worth completing: query, update, and the aggregation
/// stages and expressions people type most. Not the whole manual -- a popup
/// is a menu, not a reference.
pub(crate) const OPERATORS: &[&str] = &[
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$nin",
    "$and",
    "$or",
    "$nor",
    "$not",
    "$exists",
    "$type",
    "$regex",
    "$options",
    "$expr",
    "$elemMatch",
    "$size",
    "$all",
    "$text",
    "$search",
    "$set",
    "$unset",
    "$inc",
    "$mul",
    "$min",
    "$max",
    "$rename",
    "$push",
    "$pull",
    "$addToSet",
    "$pop",
    "$each",
    "$currentDate",
    "$setOnInsert",
    "$match",
    "$group",
    "$project",
    "$sort",
    "$limit",
    "$skip",
    "$unwind",
    "$lookup",
    "$addFields",
    "$count",
    "$facet",
    "$replaceRoot",
    "$sample",
    "$out",
    "$merge",
    "$sum",
    "$avg",
    "$first",
    "$last",
    "$cond",
    "$ifNull",
    "$concat",
    "$toString",
    "$dateToString",
];

/// What the word starting at `at` completes, or `None` where nothing should
/// be offered: inside a string, comment or regex, or where no name belongs.
///
/// A scan rather than the tree: the text being typed is unfinished by
/// definition, and `db.users.find({na` is an error to the grammar.
pub(crate) fn completing(text: &str, at: usize) -> Option<Completing> {
    let start = statements(text)
        .into_iter()
        .map(|span| span.start)
        .rfind(|&start| start <= at)
        .unwrap_or(0);
    let bytes = text.as_bytes();
    let mut open = Vec::new();
    let mut calls = Vec::new();
    // The last byte that was not blank, which tells a regex's `/` from a
    // division's.
    let mut last = b'(';
    let mut i = start;
    while i < at {
        let byte = bytes[i];
        let next = bytes.get(i + 1).copied();
        match byte {
            b'"' | b'\'' | b'`' => {
                i += 1;
                while i < at && bytes[i] != byte {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                if i >= at {
                    return None;
                }
            }
            b'/' if next == Some(b'/') => {
                i = text[i..].find('\n').map_or(text.len(), |end| i + end);
                if i >= at {
                    return None;
                }
                continue;
            }
            b'/' if next == Some(b'*') => {
                i = text[i + 2..]
                    .find("*/")
                    .map_or(text.len(), |end| i + 2 + end + 2);
                if i > at {
                    return None;
                }
                continue;
            }
            b'/' if b"(,:[{!&|?;=".contains(&last) => {
                let mut class = false;
                i += 1;
                while i < at && (class || bytes[i] != b'/') && bytes[i] != b'\n' {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'[' => class = true,
                        b']' => class = false,
                        _ => {}
                    }
                    i += 1;
                }
                if i >= at {
                    return None;
                }
            }
            b'(' | b'[' | b'{' => open.push(i),
            b')' | b']' | b'}' => {
                if let Some(opened) = open.pop()
                    && byte == b')'
                {
                    calls.push((opened, i));
                }
            }
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            last = byte;
        }
        i += 1;
    }

    if at > start && bytes[at - 1] == b'.' {
        return match receiver(&chain(text, at - 1, &calls, start))? {
            Receiver::Database => Some(Completing::Database),
            Receiver::Collection(_) => Some(Completing::Collection),
            Receiver::Cursor(_) => Some(Completing::Cursor),
        };
    }
    let &inner = open.last()?;
    if bytes[inner] == b'(' {
        return None;
    }
    let collection = open
        .iter()
        .rev()
        .find(|&&opened| bytes[opened] == b'(')
        .and_then(|&paren| {
            let mut links = chain(text, paren, &calls, start);
            links.pop();
            match receiver(&links)? {
                Receiver::Database => None,
                Receiver::Collection(name) | Receiver::Cursor(name) => Some(name),
            }
        });
    Some(Completing::Document { collection })
}

enum Piece<'t> {
    Name(&'t str),
    Call(&'t str, &'t str),
}

enum Receiver {
    Database,
    Collection(String),
    Cursor(String),
}

/// The member chain ending at `end`, root first: `db`, `users`, `find(…)`.
/// Empty when anything in it is not a name or a call.
fn chain<'t>(
    text: &'t str,
    mut end: usize,
    calls: &[(usize, usize)],
    floor: usize,
) -> Vec<Piece<'t>> {
    let name_start = |end: usize| {
        let name = text[floor..end]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'$' || byte == b'_' || byte.is_ascii_alphanumeric())
            .count();
        end - name
    };
    let mut pieces = Vec::new();
    loop {
        end = floor + text[floor..end].trim_end().len();
        let call = (end > floor && text.as_bytes()[end - 1] == b')')
            .then(|| calls.iter().find(|(_, closed)| *closed == end - 1))
            .flatten();
        let name_end = match call {
            Some(&(opened, _)) => floor + text[floor..opened].trim_end().len(),
            None => end,
        };
        let piece_start = name_start(name_end);
        let name = &text[piece_start..name_end];
        if name.is_empty() {
            return Vec::new();
        }
        pieces.push(match call {
            Some(&(opened, _)) => Piece::Call(name, &text[opened + 1..end - 1]),
            None => Piece::Name(name),
        });
        let before = text[floor..piece_start].trim_end();
        match before.strip_suffix('.') {
            Some(rest) => end = floor + rest.len(),
            None => break,
        }
    }
    pieces.reverse();
    pieces
}

/// What a chain from `db` reaches.
fn receiver(pieces: &[Piece]) -> Option<Receiver> {
    let mut pieces = pieces.iter().peekable();
    if !matches!(pieces.next(), Some(Piece::Name("db"))) {
        return None;
    }
    if matches!(pieces.peek(), Some(Piece::Call("getSiblingDB", _))) {
        pieces.next();
    }
    let collection = match pieces.next() {
        None => return Some(Receiver::Database),
        Some(Piece::Call("getCollection", name)) => {
            let name = name.trim();
            let quoted = name.len() >= 2
                && (name.starts_with('"') && name.ends_with('"')
                    || name.starts_with('\'') && name.ends_with('\''));
            quoted.then(|| name[1..name.len() - 1].to_string())?
        }
        Some(Piece::Name(first)) => {
            let mut name = first.to_string();
            while let Some(Piece::Name(more)) = pieces.peek() {
                name = format!("{name}.{more}");
                pieces.next();
            }
            name
        }
        Some(Piece::Call(..)) => return None,
    };
    match pieces.next() {
        None => Some(Receiver::Collection(collection)),
        Some(Piece::Call("find" | "aggregate", _))
            if pieces.all(|piece| matches!(piece, Piece::Call(..))) =>
        {
            Some(Receiver::Cursor(collection))
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Statement {
        let mut statements = parse(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        assert_eq!(statements.len(), 1, "{text}");
        statements.remove(0)
    }

    fn fails(text: &str) -> ParseError {
        parse(text).expect_err(text)
    }

    /// The first argument of a one-statement collection call.
    fn value(literal: &str) -> Value {
        match one(&format!("db.c.insertOne({literal})")).target {
            Target::Collection { call, .. } => call.args[0].value.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn literal_fails(literal: &str) -> String {
        fails(&format!("db.c.insertOne({literal})")).message
    }

    fn texts<'a>(text: &'a str, ranges: &[Range<usize>]) -> Vec<&'a str> {
        ranges.iter().map(|range| &text[range.clone()]).collect()
    }

    fn doc(fields: &[(&str, Value)]) -> Value {
        Value::Document(
            fields
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    const OID: &str = "65a1b2c3d4e5f60718293a4b";

    #[test]
    fn show_reads_dbs_and_collections() {
        assert_eq!(one("show dbs").target, Target::Show(Show::Databases));
        assert_eq!(
            one("  show collections ; // all of them").target,
            Target::Show(Show::Collections)
        );
        assert_eq!(
            fails("show tables").message,
            "`show tables` is not one DBDelve reads; it reads `show dbs` and `show collections`"
        );
    }

    #[test]
    fn a_collection_is_named_by_property_by_get_collection_or_in_a_sibling_database() {
        let named = |text: &str| match one(text).target {
            Target::Collection {
                database,
                collection,
                call,
                cursor,
            } => {
                assert_eq!(call.method, Method::Find);
                assert!(cursor.is_empty());
                (database, collection)
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(named("db.users.find()"), (None, "users".into()));
        assert_eq!(
            named("db.system.views.find()"),
            (None, "system.views".into())
        );
        assert_eq!(
            named("db.getCollection(\"my-coll\").find()"),
            (None, "my-coll".into())
        );
        assert_eq!(
            named("db.getCollection('a').b.find()"),
            (None, "a.b".into())
        );
        assert_eq!(
            named("db.getSiblingDB('other').users.find()"),
            (Some("other".into()), "users".into())
        );
        assert_eq!(
            named("db.getSiblingDB('o').getCollection('c x').find()"),
            (Some("o".into()), "c x".into())
        );
    }

    #[test]
    fn database_methods_parse_with_or_without_a_sibling_database() {
        let method = |text: &str| match one(text).target {
            Target::Database { database, call } => (database, call.method),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            method("db.runCommand({ping: 1})"),
            (None, DbMethod::RunCommand)
        );
        assert_eq!(
            method("db.getSiblingDB('admin').adminCommand({listDatabases: 1})"),
            (Some("admin".into()), DbMethod::AdminCommand)
        );
        assert_eq!(
            method("db.getCollectionNames()"),
            (None, DbMethod::GetCollectionNames)
        );
        assert_eq!(method("db.stats()"), (None, DbMethod::Stats));
        assert_eq!(
            method("db.createCollection('x', {capped: true, size: 1024})"),
            (None, DbMethod::CreateCollection)
        );
        assert_eq!(
            method("db.createView('v', 'src', [{$match: {}}])"),
            (None, DbMethod::CreateView)
        );
        assert_eq!(method("db.dropDatabase()"), (None, DbMethod::DropDatabase));
        assert_eq!(
            fails("db.eval('1')").message,
            "`db.eval` is not a method DBDelve reads"
        );
        assert_eq!(
            fails("db.getSiblingDB(1).c.find()").message,
            "`getSiblingDB` takes one name, as a string"
        );
        assert!(
            fails("db.getCollection('').find()")
                .message
                .contains("getCollection")
        );
        assert_eq!(
            fails("db.stats().x()").message,
            "Nothing can be chained after `stats`"
        );
    }

    #[test]
    fn every_method_parses_by_name_at_its_fewest_arguments() {
        for method in Method::ALL {
            let args = vec!["{}"; method.arity().0].join(", ");
            match one(&format!("db.c.{}({args})", method.name())).target {
                Target::Collection { call, .. } => assert_eq!(call.method, method),
                other => panic!("{other:?}"),
            }
        }
        for method in DbMethod::ALL {
            let args = vec!["'x'"; method.arity().0].join(", ");
            match one(&format!("db.{}({args})", method.name())).target {
                Target::Database { call, .. } => assert_eq!(call.method, method),
                other => panic!("{other:?}"),
            }
        }
        for method in CursorMethod::ALL {
            let args = vec!["1"; method.arity().0].join(", ");
            match one(&format!("db.c.find().{}({args})", method.name())).target {
                Target::Collection { cursor, .. } => assert_eq!(cursor[0].method, method),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn arity_is_checked_and_named() {
        assert_eq!(
            fails("db.c.insertOne()").message,
            "`insertOne` takes 1 to 2 arguments, and was given 0"
        );
        assert_eq!(
            fails("db.c.getIndexes(1)").message,
            "`getIndexes` takes no arguments, and was given 1"
        );
        assert_eq!(
            fails("db.c.find().limit()").message,
            "`limit` takes one argument, and was given 0"
        );
        assert_eq!(fails("db.c.find().limit()").at, "db.c.find().limit".len());
        assert_eq!(one("db.c.find({}, {a: 1},)").span, 0..22);
    }

    #[test]
    fn the_cursor_chain_follows_find_and_aggregate_only() {
        let text = "db.c.find({a: 1})\n  .sort({b: -1})\n  .skip(10).limit(5)\n  .explain('executionStats')";
        let Target::Collection { call, cursor, .. } = one(text).target else {
            panic!()
        };
        assert_eq!(&text[call.span.clone()], ".find({a: 1})");
        let chained: Vec<_> = cursor.iter().map(|c| &text[c.span.clone()]).collect();
        assert_eq!(
            chained,
            [
                ".sort({b: -1})",
                ".skip(10)",
                ".limit(5)",
                ".explain('executionStats')"
            ]
        );
        one("db.c.aggregate([]).toArray()");
        one("db.c.find().pretty()");
        assert_eq!(
            fails("db.c.find().forEach(printjson)").message,
            "`forEach` is not a cursor method DBDelve reads"
        );
        assert_eq!(
            fails("db.c.insertOne({}).limit(1)").message,
            "`insertOne` returns no cursor, so nothing can be chained after it"
        );
        assert_eq!(
            fails("db.c.find().explain().limit(1)").message,
            "`explain` returns a plan, so nothing can be chained after it"
        );
        assert_eq!(
            fails("db.c.find().limit").message,
            "`limit` is a method, and is not called here"
        );
        assert_eq!(
            fails("db.c.findAll()").message,
            "`findAll` is not a collection method DBDelve reads"
        );
    }

    #[test]
    fn spans_point_into_the_text_parsed() {
        let text = "show dbs\n// a comment\ndb.a.find({x: 1})\n  .sort({y: 1});";
        let statements = parse(text).unwrap();
        assert_eq!(
            texts(
                text,
                &statements
                    .iter()
                    .map(|s| s.span.clone())
                    .collect::<Vec<_>>()
            ),
            ["show dbs", "db.a.find({x: 1})\n  .sort({y: 1})"]
        );
        let Target::Collection { call, cursor, .. } = &statements[1].target else {
            panic!()
        };
        assert_eq!(&text[call.args[0].span.clone()], "{x: 1}");
        assert_eq!(&text[cursor[0].span.clone()], ".sort({y: 1})");
    }

    #[test]
    fn a_pipelines_stages_keep_their_spans() {
        let text = "db.c.aggregate([\n  {$match: {a: 1}}, // first\n  {$sort: {b: 1}},\n])";
        let Target::Collection { call, .. } = one(text).target else {
            panic!()
        };
        let pipeline = &call.args[0];
        assert_eq!(&text[pipeline.span.clone()], &text[15..text.len() - 1]);
        assert_eq!(
            texts(text, &pipeline.items),
            ["{$match: {a: 1}}", "{$sort: {b: 1}}"]
        );
    }

    #[test]
    fn statements_must_be_whole_and_say_what_went_wrong() {
        assert_eq!(
            fails("users.find()").message,
            "A statement starts with `db` or `show`, not `users`"
        );
        assert_eq!(
            fails("db.c").message,
            "The statement ends where `.` and a collection method should follow"
        );
        assert_eq!(
            fails("db.c.find(").message,
            "The statement ends before it is complete"
        );
        assert_eq!(fails("db.c.find(").at, 10);
        assert_eq!(fails("db.c.find({a: 1)").message, "Expected `}` here");
        assert_eq!(fails("db.c.find({a: 1)").at, 15);
        let after = fails("db.a.find() db.b.find()");
        assert_eq!(after.at, 12);
        assert_eq!(after.message, "Unexpected `db`");
        assert_eq!(
            fails("db.c.find(x)").message,
            "`x` is not a literal DBDelve reads"
        );
    }

    #[test]
    fn javascript_outside_the_language_is_refused() {
        for text in [
            "var x = 1",
            "x = db.c.drop()",
            "db['c'].find()",
            "db.c?.find()",
            "db.c.find(...filters)",
            "db.c.find({...filter})",
            "db.c.find({a})",
            "db.c.find({[key]: 1})",
            "db.c.find({a() {}})",
            "db.c.find({a: x => x})",
            "db.c.find({a: function () {}})",
            "db.c.find({a: 1 + 1})",
            "db.c.find({a: `t${x}`})",
            "db.c.find({a: undefined})",
            "db.c.find({a: (1)})",
            "db.c.find({a: ObjectId.createFromHexString('x')})",
            "db.c.find({a: 'x'.trim()})",
            "db.c.find(), db.d.drop()",
            "db.c.find`x`",
            "for (;;) db.c.drop()",
            "if (true) db.c.drop()",
            "{a: 1}",
            "db",
            "(db.c.drop)()",
        ] {
            fails(text);
        }
        assert_eq!(value("`plain`"), Value::String("plain".into()));
    }

    #[test]
    fn a_name_spelled_with_an_escape_is_refused() {
        let u = |hex: &str| format!("\\u{hex}");
        for text in [
            format!("db.c.aggregate([{{{}out: 'd'}}])", u("0024")),
            format!("db.c.dr{}p()", u("006f")),
            format!("db.{}.find()", u("0063")),
            format!("{}b.c.find()", u("0064")),
            format!("db.c.insertOne({{a: ObjectI{}()}})", u("0064")),
            format!("db.c.insertOne({{a: new Dat{}(0)}})", u("0065")),
        ] {
            assert!(
                fails(&text)
                    .message
                    .contains("spells a name with an escape"),
                "{text}"
            );
            assert_eq!(classify(&text), unreadable(), "{text}");
        }
        // A quoted key's escapes are a string's, and decode as JavaScript's do.
        let quoted = format!("db.c.aggregate([{{'{}out': 'd'}}])", u("0024"));
        assert_eq!(classify(&quoted), destroys(Destructive::Drop));
    }

    #[test]
    fn literals_take_the_shells_relaxations() {
        assert_eq!(
            value("{a: 'single', \"b\": \"double\", $c: [1, 2,], d_1: {},}"),
            doc(&[
                ("a", Value::String("single".into())),
                ("b", Value::String("double".into())),
                ("$c", Value::Array(vec![Value::Int32(1), Value::Int32(2)])),
                ("d_1", doc(&[])),
            ])
        );
        assert_eq!(
            value("{ /* before */ a: 1, // after\n b: null, c: true, d: false }"),
            doc(&[
                ("a", Value::Int32(1)),
                ("b", Value::Null),
                ("c", Value::Bool(true)),
                ("d", Value::Bool(false)),
            ])
        );
        assert_eq!(
            value("{名前: 'héllo 日本 😀'}"),
            doc(&[("名前", Value::String("héllo 日本 😀".into()))])
        );
        assert_eq!(
            value("{a: 1, a: 2}"),
            doc(&[("a", Value::Int32(1)), ("a", Value::Int32(2))])
        );
        assert_eq!(literal_fails("[1,,2]"), "An array has an empty slot here");
        assert_eq!(literal_fails("[,]"), "An array has an empty slot here");
        assert!(literal_fails("{1: 'a'}").contains("field name"));
    }

    #[test]
    fn string_escapes_read_as_javascript_reads_them() {
        let string = |literal: &str| match value(literal) {
            Value::String(text) => text,
            other => panic!("{other:?}"),
        };
        assert_eq!(string(r#""a\nb\tc\rd""#), "a\nb\tc\rd");
        assert_eq!(string(r"'it\'s'"), "it's");
        assert_eq!(string(r#""say \"hi\"""#), "say \"hi\"");
        assert_eq!(string(r#""back\\slash\/""#), "back\\slash/");
        assert_eq!(string(r#""\x41\u00e9\u{1F600}""#), "Aé😀");
        assert_eq!(string(r#""\uD83D\uDE00""#), "😀");
        assert_eq!(string("\"one \\\ntwo\""), "one two");
        assert_eq!(string(r#""\b\f\v\0""#), "\u{8}\u{c}\u{b}\0");
        assert_eq!(string(r#""\q""#), "q");
        assert_eq!(string(r#""a // b /* c */""#), "a // b /* c */");
        assert_eq!(string(r#""""#), "");
        assert!(literal_fails(r#""\uD83D""#).contains("surrogate"));
        assert!(literal_fails(r#""\12""#).contains("octal"));
        assert_eq!(literal_fails(r#""\8""#), r"`\8` is not a valid escape");
        assert_eq!(
            value("`one\r\ntwo\rthree`"),
            Value::String("one\ntwo\nthree".into())
        );
        assert_eq!(value("`kept\\r`"), Value::String("kept\r".into()));
        fails("db.c.insertOne({a: 'open})");
    }

    #[test]
    fn numbers_follow_mongoshs_int32_rule() {
        assert_eq!(value("1"), Value::Int32(1));
        assert_eq!(value("2147483647"), Value::Int32(i32::MAX));
        assert_eq!(value("2147483648"), Value::Double(2147483648.0));
        assert_eq!(value("-2147483648"), Value::Int32(i32::MIN));
        assert_eq!(value("-2147483649"), Value::Double(-2147483649.0));
        assert_eq!(value("1.0"), Value::Int32(1));
        assert_eq!(value("1e3"), Value::Int32(1000));
        assert_eq!(value("1.5"), Value::Double(1.5));
        assert_eq!(value(".5"), Value::Double(0.5));
        assert_eq!(value("+7"), Value::Int32(7));
        assert_eq!(value("1_000"), Value::Int32(1000));
        assert_eq!(value("0x1F"), Value::Int32(31));
        assert_eq!(value("0b101"), Value::Int32(5));
        assert_eq!(value("0o17"), Value::Int32(15));
        assert_eq!(value("1e300"), Value::Double(1e300));
        assert_eq!(value("Infinity"), Value::Double(f64::INFINITY));
        assert_eq!(value("-Infinity"), Value::Double(f64::NEG_INFINITY));
        assert!(matches!(value("NaN"), Value::Double(n) if n.is_nan()));
        let Value::Double(zero) = value("-0") else {
            panic!()
        };
        assert!(zero == 0.0 && zero.is_sign_negative());
        assert!(literal_fails("017").contains("`017`"));
        assert!(literal_fails("5n").contains("`5n`"));
        fails("db.c.insertOne(-'5')");
        fails("db.c.insertOne(!1)");
    }

    #[test]
    fn regex_literals_read_classes_escapes_and_flags() {
        assert_eq!(
            value(r"/a\/b[/]c;d/im"),
            Value::Regex {
                pattern: r"a\/b[/]c;d".into(),
                flags: "im".into()
            }
        );
        assert_eq!(
            value("RegExp('^a', 'i')"),
            Value::Regex {
                pattern: "^a".into(),
                flags: "i".into()
            }
        );
        assert!(literal_fails("/a/g").contains("`g`"));
        assert_eq!(
            value("/x/"),
            Value::Regex {
                pattern: "x".into(),
                flags: String::new()
            }
        );
    }

    #[test]
    fn shell_constructors_build_their_types() {
        let oid = hex::decode(OID).unwrap().try_into().unwrap();
        assert_eq!(
            value(&format!("ObjectId('{}')", OID.to_uppercase())),
            Value::ObjectId(Some(oid))
        );
        assert_eq!(
            value(&format!("new ObjectId(\"{OID}\")")),
            Value::ObjectId(Some(oid))
        );
        assert_eq!(value("ObjectId()"), Value::ObjectId(None));
        assert!(literal_fails("ObjectId('xyz')").contains("24 hex digits"));

        assert_eq!(
            value("ISODate('2024-01-15T09:30:00.123Z')"),
            Value::Date(1_705_311_000_123)
        );
        assert_eq!(
            value("new Date('2024-01-15T09:30:00.123Z')"),
            Value::Date(1_705_311_000_123)
        );
        assert_eq!(value("new Date(0)"), Value::Date(0));
        assert!(matches!(value("new Date"), Value::Date(n) if n > 1_700_000_000_000));
        assert!(matches!(value("ISODate()"), Value::Date(n) if n > 1_700_000_000_000));
        assert!(literal_fails("Date()").contains("without `new`"));
        assert_eq!(
            literal_fails("new Date('2024-01-15T09:30:00')"),
            "`2024-01-15T09:30:00` has a time and no UTC offset, which `new Date` reads in the machine's own time zone"
        );
        assert!(literal_fails("new Date('2024-01-15 09:30')").contains("no UTC offset"));
        assert_eq!(
            value("new Date('2024-01-15')"),
            Value::Date(1_705_276_800_000)
        );
        assert_eq!(
            value("new Date('2024-01-15T10:30:00+01:00')"),
            Value::Date(1_705_311_000_000)
        );
        assert_eq!(
            value("ISODate('2024-01-15T09:30:00')"),
            Value::Date(1_705_311_000_000)
        );
        assert_eq!(
            value("{$date: '2024-01-15T09:30:00'}"),
            Value::Date(1_705_311_000_000)
        );
        assert!(literal_fails("ISODate('soon')").contains("ISO-8601"));

        assert_eq!(value("NumberInt(5)"), Value::Int32(5));
        assert_eq!(value("Int32('-7')"), Value::Int32(-7));
        assert!(literal_fails("NumberInt(2147483648)").contains("32 bits"));
        assert_eq!(
            value("NumberLong('9223372036854775807')"),
            Value::Int64(i64::MAX)
        );
        assert_eq!(value("Long(42)"), Value::Int64(42));
        assert!(literal_fails("NumberLong(1.5)").contains("64 bits"));
        assert_eq!(
            value("NumberDecimal('1.10')"),
            Value::Decimal128("1.10".into())
        );
        assert_eq!(
            value("Decimal128('-1.5E+3')"),
            Value::Decimal128("-1.5E+3".into())
        );
        assert!(literal_fails("NumberDecimal('1.2.3')").contains("not a decimal"));
        assert_eq!(value("Double(1)"), Value::Double(1.0));
        assert_eq!(
            value("UUID('0e5b3c4a-1f2d-4e8a-9b7c-6d5e4f3a2b1c')"),
            Value::Binary {
                subtype: 4,
                bytes: hex::decode("0e5b3c4a1f2d4e8a9b7c6d5e4f3a2b1c").unwrap()
            }
        );
        assert!(literal_fails("UUID('0e5b')").contains("32 hex digits"));
        assert_eq!(
            value("BinData(0, 'AQID')"),
            Value::Binary {
                subtype: 0,
                bytes: vec![1, 2, 3]
            }
        );
        assert_eq!(
            value("HexData(5, '0a0b')"),
            Value::Binary {
                subtype: 5,
                bytes: vec![10, 11]
            }
        );
        assert!(literal_fails("BinData(256, 'AQID')").contains("0 to 255"));
        assert!(literal_fails("BinData(0, '!!')").contains("base64"));
        assert_eq!(
            value("Timestamp(1700000000, 3)"),
            Value::Timestamp {
                t: 1_700_000_000,
                i: 3
            }
        );
        assert_eq!(
            value("Timestamp({t: 4294967295, i: 1})"),
            Value::Timestamp { t: u32::MAX, i: 1 }
        );
        assert!(literal_fails("Timestamp(-1, 0)").contains("whole numbers"));
        assert_eq!(value("MinKey()"), Value::MinKey);
        assert_eq!(value("MaxKey()"), Value::MaxKey);
        assert_eq!(
            value("Code('function () { return 1 }')"),
            Value::Code("function () { return 1 }".into())
        );
        assert_eq!(
            literal_fails("Frobnicate(1)"),
            "`Frobnicate` is not a constructor DBDelve reads"
        );
        assert_eq!(
            literal_fails("MinKey(1)"),
            "`MinKey` takes no arguments, and was given an int"
        );
        assert_eq!(
            literal_fails("Double(NumberLong(5))"),
            "`Double` takes one number, and was given a long"
        );
        assert_eq!(
            literal_fails("NumberInt(1, 2)"),
            "`NumberInt` takes one whole number, and was given 2 arguments"
        );
        assert_eq!(
            literal_fails("Timestamp('x')"),
            "`Timestamp` takes `t` and `i`, or `{ t: …, i: … }`, and was given a string"
        );
        assert_eq!(
            value("NumberDecimal(Infinity)"),
            Value::Decimal128("Infinity".into())
        );
        assert_eq!(
            value("NumberDecimal(-Infinity)"),
            Value::Decimal128("-Infinity".into())
        );
    }

    #[test]
    fn iso_dates_take_offsets_and_reject_impossible_dates() {
        let date = |text: &str| iso_millis(text).map(|(millis, _)| millis);
        assert_eq!(date("1970-01-01"), Some(0));
        assert_eq!(date("2024-02-29T00:00:00Z"), Some(1_709_164_800_000));
        assert_eq!(date("2024-01-15 09:30"), Some(1_705_311_000_000));
        assert_eq!(date("2024-01-15T10:30:00+01:00"), Some(1_705_311_000_000));
        assert_eq!(date("2024-01-15T04:00:00-0530"), Some(1_705_311_000_000));
        assert_eq!(date("2024-01-15T11:30+02"), Some(1_705_311_000_000));
        assert_eq!(date("2024-01-15t09:30:00z"), Some(1_705_311_000_000));
        assert_eq!(date("1969-12-31T23:59:59.9995Z"), Some(-1));
        assert_eq!(date("2024-01-15T09:30:00.1Z"), Some(1_705_311_000_100));
        assert_eq!(date("2024-01-15T09:30:00.123456Z"), Some(1_705_311_000_123));
        assert_eq!(date("1969-12-31T23:59:59.999Z"), Some(-1));
        assert_eq!(date("2023-02-29"), None);
        assert_eq!(date("2024-13-01"), None);
        assert_eq!(date("2024-01-15T24:00"), None);
        assert_eq!(date("2024-01-15T09:30:00+"), None);
        assert_eq!(date("yesterday"), None);
    }

    #[test]
    fn extended_json_wrappers_read_back_as_their_values() {
        let oid = value(&format!("ObjectId('{OID}')"));
        assert_eq!(value(&format!(r#"{{"$oid": "{OID}"}}"#)), oid);
        assert_eq!(
            value(r#"{"$date": "2024-01-15T09:30:00.123Z"}"#),
            Value::Date(1_705_311_000_123)
        );
        assert_eq!(
            value(r#"{"$date": {"$numberLong": "1705311000123"}}"#),
            Value::Date(1_705_311_000_123)
        );
        assert_eq!(value(r#"{"$numberLong": "-5"}"#), Value::Int64(-5));
        assert_eq!(value(r#"{"$numberInt": "5"}"#), Value::Int32(5));
        assert_eq!(value(r#"{"$numberDouble": "5"}"#), Value::Double(5.0));
        assert_eq!(
            value(r#"{"$numberDouble": "-Infinity"}"#),
            Value::Double(f64::NEG_INFINITY)
        );
        assert_eq!(
            value(r#"{"$numberDecimal": "0.1"}"#),
            Value::Decimal128("0.1".into())
        );
        assert_eq!(
            value(r#"{"$binary": {"base64": "AQID", "subType": "80"}}"#),
            Value::Binary {
                subtype: 0x80,
                bytes: vec![1, 2, 3]
            }
        );
        assert_eq!(
            value(r#"{"$binary": "AQID", "$type": "00"}"#),
            Value::Binary {
                subtype: 0,
                bytes: vec![1, 2, 3]
            }
        );
        assert_eq!(
            value(r#"{"$uuid": "0e5b3c4a-1f2d-4e8a-9b7c-6d5e4f3a2b1c"}"#),
            value("UUID('0e5b3c4a1f2d4e8a9b7c6d5e4f3a2b1c')")
        );
        assert_eq!(
            value(r#"{"$regularExpression": {"pattern": "^a", "options": "i"}}"#),
            value("/^a/i")
        );
        assert_eq!(
            value(r#"{"$timestamp": {"t": 1, "i": 2}}"#),
            Value::Timestamp { t: 1, i: 2 }
        );
        assert_eq!(value(r#"{"$minKey": 1}"#), Value::MinKey);
        assert_eq!(value(r#"{"$maxKey": 1}"#), Value::MaxKey);
        assert_eq!(value(r#"{"$code": "x"}"#), Value::Code("x".into()));
        assert_eq!(
            value(&format!("{{_id: {{$oid: '{OID}'}}}}")),
            doc(&[("_id", oid)])
        );

        assert!(literal_fails(r#"{"$oid": "nope"}"#).contains("24 hex digits"));
        for malformed in [
            format!(r#"{{"$oid": "{OID}", "x": 1}}"#),
            r#"{"$numberInt": "2147483648"}"#.into(),
            r#"{"$minKey": 2}"#.into(),
            r#"{"$code": "x", "$scope": {}}"#.into(),
            r#"{"$binary": {"base64": "AQID"}}"#.into(),
            r#"{"x": 1, "$date": 0}"#.into(),
        ] {
            assert!(
                literal_fails(&malformed).contains("malformed"),
                "{malformed}"
            );
        }

        // Query operators are not wrappers, whatever they resemble.
        assert_eq!(
            value("{$regex: '^a', $options: 'i'}"),
            doc(&[
                ("$regex", Value::String("^a".into())),
                ("$options", Value::String("i".into())),
            ])
        );
        assert_eq!(
            value("{$type: 'string'}"),
            doc(&[("$type", Value::String("string".into()))])
        );
    }

    #[test]
    fn statements_end_at_semicolons_and_at_line_breaks_after_complete_expressions() {
        let text = "db.a.find()\ndb.b.find({x: 1});db.c.find()\n\nshow dbs; db.d.find()";
        assert_eq!(
            texts(text, &statements(text)),
            [
                "db.a.find()",
                "db.b.find({x: 1})",
                "db.c.find()",
                "show dbs",
                "db.d.find()"
            ]
        );
    }

    #[test]
    fn a_chain_continues_across_lines_and_comments() {
        let text = "db.a.find(\n  {x: 1}\n)\n  // sorted\n  .sort({x: 1})\n  .limit(5)\ndb\n  .b\n  .find()";
        assert_eq!(
            texts(text, &statements(text)),
            [
                "db.a.find(\n  {x: 1}\n)\n  // sorted\n  .sort({x: 1})\n  .limit(5)",
                "db\n  .b\n  .find()"
            ]
        );
        assert_eq!(statements("db.a.\nfind()").len(), 1);
        // JavaScript inserts no `;` before a `(`, so this is one call.
        assert_eq!(statements("db.a.drop\n()").len(), 1);
    }

    #[test]
    fn semicolons_in_strings_regexes_and_comments_end_nothing() {
        let text =
            "db.a.find({s: \";\", r: /;/}) // ; here\n/* ; and\n here */ db.b.find({s: ';'}); ";
        assert_eq!(
            texts(text, &statements(text)),
            ["db.a.find({s: \";\", r: /;/})", "db.b.find({s: ';'})"]
        );
        assert_eq!(
            statements("db.a.find() /* same line */ db.b.find()").len(),
            1
        );
    }

    #[test]
    fn show_stands_after_a_semicolon_or_a_comment_too() {
        let text = "db.a.find(); show dbs\nshow dbs; show collections\n/* c */ show dbs // all";
        assert_eq!(
            texts(text, &statements(text)),
            [
                "db.a.find()",
                "show dbs",
                "show dbs",
                "show collections",
                "show dbs"
            ]
        );
        assert_eq!(parse(text).unwrap().len(), 5);
        assert!(parse("db.a.find() /* c */ show dbs").is_err());
        assert!(parse("reshow dbs").is_err());
    }

    #[test]
    fn a_show_line_inside_a_statement_is_part_of_it() {
        let text = "db.a.find({\nshow dbs\n})";
        assert_eq!(texts(text, &statements(text)), [text]);
        assert_eq!(classify(text), unreadable());
    }

    #[test]
    fn a_buffer_of_thousands_of_statements_is_read_in_one_pass() {
        let text: String = (0..10_000)
            .map(|i| format!("db.c.insertOne({{_id: {i}, name: 'row {i}'}})\n"))
            .collect();
        let started = std::time::Instant::now();
        assert_eq!(classify(&text), Verdict::WRITE);
        assert_eq!(statements(&text).len(), 10_000);
        // A parse per statement took over 40 seconds here in a debug build; one
        // parse takes a fraction of one.
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn a_show_inside_a_comment_or_string_is_no_statement() {
        let text = "/*\nshow dbs\n*/\ndb.a.find({s: `\nshow dbs\n`})";
        assert_eq!(
            texts(text, &statements(text)),
            ["db.a.find({s: `\nshow dbs\n`})"]
        );
        assert_eq!(statements("db.a.find({\n  show: 1\n})").len(), 1);
    }

    #[test]
    fn a_broken_statement_keeps_the_ones_around_it() {
        let text = "db.a.find()\ndb.b.find({x: \ndb.c.find()\n";
        let ranges = statements(text);
        assert_eq!(
            texts(text, &ranges),
            ["db.a.find()", "db.b.find({x:", "db.c.find()"]
        );
        let parsed: Vec<_> = ranges.iter().map(|r| parse(&text[r.clone()])).collect();
        assert!(parsed[0].is_ok() && parsed[1].is_err() && parsed[2].is_ok());

        let unclosed = "db.a.find({s: 'oops\nshow collections";
        assert_eq!(
            texts(unclosed, &statements(unclosed)),
            ["db.a.find({s: 'oops", "show collections"]
        );
        let stray = "db.a.find(}) ;db.b.find()";
        assert_eq!(
            texts(stray, &statements(stray)),
            ["db.a.find(})", "db.b.find()"]
        );
        let swallowed = "db.a.find({x: ; db.b.drop()";
        assert_eq!(
            texts(swallowed, &statements(swallowed)),
            ["db.a.find({x:", "db.b.drop()"]
        );
    }

    #[test]
    fn empty_and_comment_only_buffers_hold_no_statements() {
        assert!(statements("").is_empty());
        assert!(statements(" ;; \n// nothing\n/* here */").is_empty());
        assert_eq!(parse("// nothing").unwrap(), vec![]);
        fails("/* never closed");
    }

    fn unreadable() -> Verdict {
        Verdict {
            mode: Mode::ReadWrite,
            destructive: vec![Destructive::Unreadable],
        }
    }

    fn destroys(kind: Destructive) -> Verdict {
        Verdict::destroys(kind)
    }

    #[test]
    fn explain_is_for_a_lone_read_with_nothing_after_it() {
        for text in [
            "db.c.find({a: 1}).sort({b: 1})",
            "db.c.aggregate([{$match: {}}])  ",
            "db.c.countDocuments({a: 1})",
            "db.c.distinct('a')\n",
        ] {
            assert_eq!(explainable(text), Ok(()), "{text}");
        }
        for text in [
            "",
            "db.c.insertOne({})",
            "db.c.updateMany({}, {$set: {a: 1}})",
            "db.c.deleteMany({})",
            "db.c.drop()",
            "db.c.findOne()",
            "db.c.aggregate([{$out: 'd'}])",
            "db.c.aggregate([{$merge: 'd'}])",
            "db.runCommand({find: 'c'})",
            "show dbs",
            "db.c.find().explain()",
            "db.c.find();",
            "db.c.find() // note",
            "db.c.find(); db.c.find()",
            "db.c.find({",
        ] {
            assert!(explainable(text).is_err(), "{text}");
        }
    }

    #[test]
    fn count_and_distinct_take_only_explain_after_them() {
        one("db.c.countDocuments({a: 1}).explain('queryPlanner')");
        one("db.c.distinct('a').explain('executionStats')");
        assert_eq!(
            fails("db.c.distinct('a').limit(1)").message,
            "`distinct` returns no cursor, so nothing can be chained after it"
        );
    }

    #[test]
    fn reads_classify_as_reads() {
        for text in [
            "show dbs",
            "show collections",
            "db.getCollectionNames()",
            "db.stats()",
            "db.c.find({a: 1}).sort({b: 1}).limit(5).explain('executionStats')",
            "db.c.findOne()",
            "db.c.aggregate([{$match: {}}, {$group: {_id: '$a'}}, {$sort: {_id: 1}}])",
            "db.c.aggregate([{$lookup: {from: 'd', pipeline: [{$match: {}}], as: 'x'}}])",
            "db.c.countDocuments({})",
            "db.c.estimatedDocumentCount()",
            "db.c.distinct('a')",
            "db.c.getIndexes()",
            "db.c.aggregate([], {}, )",
            "db.getSiblingDB('other').c.find()",
            "",
            "// nothing but a comment",
        ] {
            assert_eq!(classify(text), Verdict::READ, "{text}");
        }
    }

    #[test]
    fn writes_classify_as_writes() {
        for text in [
            "db.c.insertOne({a: 1})",
            "db.c.insertMany([{a: 1}, {a: 2}])",
            "db.c.updateOne({}, {$set: {a: 1}})",
            "db.c.updateMany({a: 1}, {$set: {b: 2}})",
            "db.c.replaceOne({_id: 1}, {a: 1})",
            "db.c.deleteOne({})",
            "db.c.deleteOne({_id: 1})",
            "db.c.deleteMany({a: 1})",
            "db.c.findOneAndUpdate({}, {$set: {a: 1}})",
            "db.c.findOneAndReplace({}, {a: 1})",
            "db.c.findOneAndDelete({a: 1})",
            "db.c.findOneAndDelete({})",
            "db.c.updateMany({}, {$set: {a: 1}})",
            "db.c.replaceOne({}, {a: 1})",
            "db.c.createIndex({a: 1})",
            "db.c.createIndexes([{a: 1}])",
            "db.c.renameCollection('d')",
            "db.c.renameCollection('d', false)",
            "db.createCollection('c')",
            "db.createView('v', 'c', [])",
            "db.c.aggregate([{$merge: {into: 'd'}}])",
            "db.c.aggregate([{'$merge': 'd'}]).explain()",
            "db.c.aggregate([{$facet: {x: [{$merge: 'd'}]}}])",
            "db.runCommand({aggregate: 'c', pipeline: [{$merge: {into: 'd'}}]})",
        ] {
            assert_eq!(classify(text), Verdict::WRITE, "{text}");
        }
    }

    #[test]
    fn javascript_operators_need_full_at_any_depth_and_in_every_call_shape() {
        for text in [
            "db.c.find({$where: 'sleep(1000)'})",
            "db.c.aggregate([{$addFields: {x: {$function: {body: 'f', args: [], lang: 'js'}}}}])",
            "db.c.aggregate([{$group: {_id: 1, x: {$accumulator: {init: 'f', accumulate: 'g', accumulateArgs: [], merge: 'h', lang: 'js'}}}}])",
            "db.c.find({$and: [{a: {$or: [{$where: '1'}]}}]})",
            "db.c.aggregate([{$lookup: {from: 'o', pipeline: [{$match: {$where: '1'}}], as: 'z'}}])",
            "db.c.find({}).hint({$where: '1'})",
            "db.runCommand({find: 'c', filter: {$where: '1'}})",
            "db.runCommand({aggregate: 'c', pipeline: [{$match: {$where: '1'}}], cursor: {}})",
            "db.c.find({\"\\u0024where\": '1'})",
        ] {
            assert_eq!(classify(text), Verdict::FULL, "{text}");
        }
    }

    #[test]
    fn a_string_where_or_wants_documents_is_still_a_read_in_a_typed_statement() {
        for text in ["db.c.find({$or: 'x'})", "db.c.find({a: '$where'})"] {
            assert_eq!(classify(text), Verdict::READ, "{text}");
        }
    }

    #[test]
    fn drops_classify_as_destructive() {
        for text in [
            "db.c.aggregate([{$match: {}}, {$out: 'd'}])",
            "db.c.aggregate([{\"\\u0024out\": 'd'}])",
            "db.c.aggregate([{$facet: {x: [{$out: 'd'}]}}])",
            "db.c.aggregate([{$merge: 'e'}, {$out: 'd'}])",
            "db.runCommand({aggregate: 'c', pipeline: [{$out: 'd'}], cursor: {}})",
            "db.getSiblingDB('x').runCommand({aggregate: 'c', pipeline: [{$out: 'd'}]})",
            "db.c.drop()",
            "db.dropDatabase()",
            "db.getSiblingDB('prod').dropDatabase()",
            "db.c.dropIndex('a_1')",
            "db.c.dropIndexes()",
            "db.c.renameCollection('d', true)",
            "db.c.renameCollection('d', 1)",
            "db.c.renameCollection('d', {})",
        ] {
            assert_eq!(classify(text), destroys(Destructive::Drop), "{text}");
        }
    }

    #[test]
    fn a_delete_many_without_a_filter_is_destructive() {
        for text in [
            "db.c.deleteMany({})",
            "db.c.deleteMany({ /* everything */ })",
            "db.c.deleteMany({}, {w: 1})",
            "db.c.deleteMany(null)",
            "db.c.deleteMany([])",
            "db.c.deleteMany('')",
        ] {
            assert_eq!(
                classify(text),
                destroys(Destructive::UnfilteredDelete),
                "{text}"
            );
        }
    }

    #[test]
    fn run_command_reads_only_what_the_whitelist_names() {
        for command in READ_COMMANDS {
            let inner = match command {
                "explain" => "{find: 'c'}",
                _ => "1",
            };
            assert_eq!(
                classify(&format!("db.runCommand({{{command}: {inner}}})")),
                Verdict::READ,
                "{command}"
            );
        }
        assert_eq!(classify("db.adminCommand('listDatabases')"), Verdict::READ);
        assert_eq!(
            classify("db.adminCommand({ping: 1}, {comment: 'x'})"),
            Verdict::READ
        );
        assert_eq!(
            classify("db.runCommand({explain: {count: 'c'}, verbosity: 'queryPlanner'})"),
            Verdict::READ
        );
        for text in [
            "db.runCommand({killOp: 1, op: 5})",
            "db.runCommand({eval: 'db.c.drop()'})",
            "db.adminCommand({setParameter: 1, x: 1})",
            "db.runCommand({Ping: 1})",
            "db.runCommand({})",
            "db.runCommand(null)",
            "db.runCommand([{ping: 1}])",
            "db.runCommand({ping: 1, ping2: {$out: 'x'}})",
            "db.runCommand({explain: {delete: 'c', deletes: []}})",
            "db.runCommand({explain: 'drop'})",
            "db.runCommand({explain: {explain: {drop: 'c'}}})",
            "db.runCommand({explain: {aggregate: 'c', pipeline: [{$out: 'd'}]}})",
        ] {
            assert_eq!(classify(text), unreadable(), "{text}");
        }
    }

    #[test]
    fn an_out_in_any_argument_is_classified() {
        for text in [
            "db.accounts.countDocuments({}, { pipeline: [{ $match: { _id: null } }, { $out: \"accounts\" }] })",
            "db.c.find({$out: {$exists: true}}).limit(1)",
            "db.c.find({}, null, {pipeline: [{$out: 'd'}]})",
            "db.c.findOne({}, {}, {x: {$out: 'd'}})",
            "db.c.find().hint({$out: 'd'})",
            "db.c.aggregate([]).comment({$out: 'd'})",
            "db.c.distinct('a', {}, {x: [{$out: 'd'}]})",
            "db.c.estimatedDocumentCount({x: {$out: 'd'}})",
            "db.stats({x: {$out: 'd'}})",
        ] {
            let verdict = classify(text);
            assert_eq!(verdict, destroys(Destructive::Drop), "{text}");
            assert!(
                crate::sql::gate(&verdict, Mode::ReadOnly, &[]).is_some(),
                "{text}"
            );
        }
    }

    #[test]
    fn a_command_with_a_helper_classifies_as_its_helper_does() {
        for command in [
            "{drop: 'c'}",
            "{dropDatabase: 1}",
            "{dropIndexes: 'c', index: '*'}",
            "{deleteIndexes: 'c', index: 'a_1'}",
            "{dropUser: 'u'}",
            "{dropAllUsersFromDatabase: 1}",
            "{dropRole: 'r'}",
            "{dropAllRolesFromDatabase: 1}",
            "'shutdown'",
            "{renameCollection: 'd.a', to: 'd.b', dropTarget: true}",
            "{find: 'c'}); db.runCommand({drop: 'c'}",
        ] {
            assert_eq!(
                classify(&format!("db.adminCommand({command})")),
                destroys(Destructive::Drop),
                "{command}"
            );
        }
        for command in [
            "{delete: 'c', deletes: [{q: {}, limit: 0}]}",
            "{delete: 'c', deletes: [{q: {a: 1}, limit: 1}, {q: {$comment: 'x'}, limit: 0}]}",
            "{delete: 'c', deletes: [{limit: 0}]}",
        ] {
            assert_eq!(
                classify(&format!("db.runCommand({command})")),
                destroys(Destructive::UnfilteredDelete),
                "{command}"
            );
        }
        for command in [
            "{delete: 'c', deletes: [{q: {a: 1}, limit: 0}]}",
            "{delete: 'c', deletes: [{q: {}, limit: 1}]}",
            "{insert: 'c', documents: [{}]}",
            "{update: 'c', updates: [{q: {}, u: {$set: {a: 1}}, multi: true}]}",
            "{findAndModify: 'c', query: {}, remove: true}",
            "{createIndexes: 'c', indexes: []}",
            "{create: 'c'}",
            "{renameCollection: 'd.a', to: 'd.b'}",
            "{renameCollection: 'd.a', to: 'd.b', dropTarget: false}",
        ] {
            assert_eq!(
                classify(&format!("db.runCommand({command})")),
                Verdict::WRITE,
                "{command}"
            );
        }
    }

    #[test]
    fn a_comment_is_no_filter() {
        assert_eq!(
            classify("db.c.deleteMany({$comment: 'cleanup'})"),
            destroys(Destructive::UnfilteredDelete)
        );
        assert_eq!(
            classify("db.c.deleteMany({$comment: 'cleanup', a: 1})"),
            Verdict::WRITE
        );
    }

    #[test]
    fn anything_unparseable_is_unreadable() {
        for text in [
            "db.c.find(",
            "db.c.find() db.c.drop()",
            "db.c.remove({})",
            "db.c.find().forEach(d => db.c.deleteOne(d))",
            "db.c.find({}).deleteMany({})",
            "db['c'].drop()",
            "db.c.drоp()",
            "db.c.find({a: x})",
            "db.getCollection(name).drop()",
            "show tables",
            "use admin",
            "var c = db.c; c.drop()",
            "db.c.find(); garbage",
            "db.c.find(); db.c.drop(",
            "/* unclosed",
            "db.c.insertOne({$oid: 'nope'})",
        ] {
            assert_eq!(classify(text), unreadable(), "{text}");
        }
    }

    #[test]
    fn a_submission_is_as_dangerous_as_its_worst_statement() {
        assert_eq!(
            classify("db.a.find(); db.b.deleteMany({})"),
            destroys(Destructive::UnfilteredDelete)
        );
        assert_eq!(classify("db.a.insertOne({})\ndb.b.find()"), Verdict::WRITE);
        assert_eq!(
            classify("db.a.drop()\ndb.b.deleteMany({})"),
            Verdict {
                mode: Mode::Full,
                destructive: vec![Destructive::Drop, Destructive::UnfilteredDelete],
            }
        );
    }

    fn edited(sets: &[(&str, NewValue)], id: &str, types: &[(&str, &str)]) -> PendingRow {
        PendingRow {
            schema: "dbdelve_dev".into(),
            table: "accounts".into(),
            sets: sets
                .iter()
                .map(|(field, value)| (field.to_string(), value.clone()))
                .collect(),
            keys: vec![("_id".into(), id.into())],
            types: types
                .iter()
                .map(|(field, alias)| (field.to_string(), alias.to_string()))
                .collect(),
            held: Vec::new(),
            ..Default::default()
        }
    }

    fn typed_text(text: &str) -> NewValue {
        NewValue::Value(text.to_owned().into())
    }

    #[test]
    fn an_edit_becomes_an_update_by_id_that_sets_each_field_in_its_own_type() {
        let oid = "65a4f1c0ffffffffffffffff";
        let rows = [
            edited(
                &[
                    ("name", typed_text("Ada")),
                    ("seats", typed_text("12")),
                    ("note", NewValue::Null),
                ],
                &format!("ObjectId('{oid}')"),
                &[("_id", "objectId"), ("name", "string"), ("seats", "long")],
            ),
            edited(
                &[("tags", typed_text("['a', NumberLong(2)]"))],
                "7",
                &[("_id", "int"), ("tags", "array")],
            ),
        ];
        let batch = update_batch(&rows).unwrap();
        assert_eq!(
            batch,
            format!(
                "db.getCollection(\"accounts\").updateOne({{_id: ObjectId(\"{oid}\")}}, \
                 {{$set: {{\"name\": \"Ada\", \"seats\": NumberLong(\"12\"), \"note\": null}}}});\n\
                 db.getCollection(\"accounts\").updateOne({{_id: 7}}, \
                 {{$set: {{\"tags\": [\"a\", NumberLong(\"2\")]}}}});"
            )
        );
        assert!(is_generated_write(&batch), "{batch}");
        let parsed = parse(&batch).unwrap();
        let Target::Collection { call, .. } = &parsed[0].target else {
            panic!()
        };
        assert_eq!(
            call.args[1].value,
            Value::Document(vec![(
                "$set".into(),
                Value::Document(vec![
                    ("name".into(), Value::String("Ada".into())),
                    ("seats".into(), Value::Int64(12)),
                    ("note".into(), Value::Null),
                ])
            )])
        );
        assert!(update_batch(&[]).is_err());
    }

    #[test]
    fn text_that_does_not_read_as_its_cells_type_is_an_error_and_not_a_string() {
        for (field, alias, text) in [
            ("seats", "int", "twelve"),
            ("seats", "int", "3000000000"),
            ("seats", "long", "1.5"),
            ("joined", "date", "yesterday"),
            ("flag", "bool", "yes"),
            ("doc", "object", "[1]"),
            ("doc", "object", "{a: "),
        ] {
            let row = edited(
                &[(field, typed_text(text))],
                "1",
                &[("_id", "int"), (field, alias)],
            );
            let error = update_batch(&[row]).expect_err(text);
            assert!(error.starts_with(&format!("{field}: ")), "{error}");
        }
        let operator = edited(
            &[("doc", typed_text("{$where: 'sleep(1)'}"))],
            "1",
            &[("_id", "int"), ("doc", "object")],
        );
        assert!(update_batch(&[operator]).is_err());
        for field in ["a.b", "$x", ""] {
            let row = edited(&[(field, typed_text("1"))], "1", &[("_id", "int")]);
            assert!(update_batch(&[row]).is_err(), "{field}");
        }
        let default = edited(&[("a", NewValue::Default)], "1", &[("_id", "int")]);
        assert!(update_batch(&[default]).is_err());
    }

    #[test]
    fn each_type_reads_its_own_spellings_and_keeps_its_type() {
        let oid = [
            0x65, 0xa4, 0xf1, 0xc0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ];
        for (text, alias, value) in [
            ("42", "string", Value::String("42".into())),
            (" 42 ", "int", Value::Int32(42)),
            ("NumberInt(42)", "int", Value::Int32(42)),
            ("42", "long", Value::Int64(42)),
            ("9223372036854775807", "long", Value::Int64(i64::MAX)),
            ("2", "double", Value::Double(2.0)),
            ("Infinity", "double", Value::Double(f64::INFINITY)),
            ("42.50", "decimal", Value::Decimal128("42.50".into())),
            ("false", "bool", Value::Bool(false)),
            (
                "2024-01-15T09:30:00.123Z",
                "date",
                Value::Date(1_705_311_000_123),
            ),
            (
                "ISODate('2024-01-15')",
                "date",
                Value::Date(1_705_276_800_000),
            ),
            (
                "65a4f1c0ffffffffffffffff",
                "objectId",
                Value::ObjectId(Some(oid)),
            ),
            (
                "ObjectId('65a4f1c0ffffffffffffffff')",
                "objectId",
                Value::ObjectId(Some(oid)),
            ),
            (
                r#"{"n": {"$numberLong": "5"}, "d": {"$numberDouble": "2.0"}}"#,
                "object",
                Value::Document(vec![
                    ("n".into(), Value::Int64(5)),
                    ("d".into(), Value::Double(2.0)),
                ]),
            ),
            (
                "[1, 'x']",
                "array",
                Value::Array(vec![Value::Int32(1), Value::String("x".into())]),
            ),
            (
                "/a/i",
                "regex",
                Value::Regex {
                    pattern: "a".into(),
                    flags: "i".into(),
                },
            ),
            (
                "Timestamp(1, 2)",
                "timestamp",
                Value::Timestamp { t: 1, i: 2 },
            ),
            ("MinKey()", "minKey", Value::MinKey),
            // A null or missing field had no type: a literal if it reads as one.
            ("42", "null", Value::Int32(42)),
            (
                "{a: 1}",
                "missing",
                Value::Document(vec![("a".into(), Value::Int32(1))]),
            ),
            (
                "plain words",
                "missing",
                Value::String("plain words".into()),
            ),
            ("", "null", Value::String(String::new())),
        ] {
            assert_eq!(coerce(text, Some(alias)), Ok(value), "{text} as {alias}");
        }
        assert!(coerce("1.5", Some("int")).is_err());
        assert!(coerce("ObjectId('nope')", Some("objectId")).is_err());
        assert!(coerce("'x'", Some("regex")).is_err());
        assert!(coerce("x", Some("symbol")).is_err());
        // A literal stands alone: nothing can ride in after it.
        assert_eq!(
            coerce("1), db.c.drop(", None),
            Ok(Value::String("1), db.c.drop(".into()))
        );
        assert_eq!(coerce("1 // note", Some("int")), Ok(Value::Int32(1)));
    }

    #[test]
    fn every_value_is_spelled_so_it_reads_back_as_itself() {
        for value in [
            Value::Null,
            Value::Bool(true),
            Value::Int32(-5),
            Value::Int64(5),
            Value::Int64(i64::MIN),
            Value::Double(2.0),
            Value::Double(-0.0),
            Value::Double(0.1),
            Value::Double(1e300),
            Value::Double(f64::NEG_INFINITY),
            Value::Decimal128("1.50".into()),
            Value::String("quote \" and \\ and \u{2028}".into()),
            Value::ObjectId(Some([1; 12])),
            Value::Date(1_705_311_000_123),
            Value::Date(-5_000_000_000_000),
            Value::Date(i64::MAX / 2),
            Value::Binary {
                subtype: 4,
                bytes: vec![0, 255],
            },
            Value::Timestamp { t: 1, i: 2 },
            Value::Regex {
                pattern: "a/b\"".into(),
                flags: "im".into(),
            },
            Value::Code("return 'x';".into()),
            Value::MinKey,
            Value::MaxKey,
            Value::Document(Vec::new()),
            Value::Document(vec![(
                "we\"ird.key".into(),
                Value::Array(vec![Value::Int64(1)]),
            )]),
        ] {
            let spelling = spelled(&value);
            assert_eq!(read_literal(&spelling), Some(value), "{spelling}");
        }
        let nan = read_literal(&spelled(&Value::Double(f64::NAN)));
        assert!(matches!(nan, Some(Value::Double(n)) if n.is_nan()));
    }

    #[test]
    fn an_insert_leaves_out_what_the_form_left_empty() {
        let statement = insert_row(
            "accounts",
            &[
                ("_id", Some("")),
                ("name", Some("Ada")),
                ("seats", Some("3")),
                ("plan", None),
                ("meta", Some("{tier: 'gold'}")),
            ],
            &[
                ("_id".into(), "objectId".into()),
                ("name".into(), "string".into()),
                ("seats".into(), "int | null".into()),
                ("meta".into(), "object | string".into()),
            ],
        )
        .unwrap();
        assert_eq!(
            statement,
            r#"db.getCollection("accounts").insertOne({"name": "Ada", "seats": 3, "plan": null, "meta": {"tier": "gold"}})"#
        );
        assert!(is_generated_write(&statement), "{statement}");
        assert!(insert_row("accounts", &[("name", Some(""))], &[]).is_err());
        assert!(
            insert_row(
                "accounts",
                &[("seats", Some("x"))],
                &[("seats".into(), "int".into())]
            )
            .is_err()
        );
        assert!(insert_row("accounts", &[("$where", Some("1"))], &[]).is_err());
    }

    #[test]
    fn a_delete_names_one_document_by_its_id() {
        let statement = delete_row(
            "we\"ird",
            &[("_id", "{a: NumberLong(1)}")],
            &[("_id".into(), "object".into())],
        )
        .unwrap();
        assert_eq!(
            statement,
            r#"db.getCollection("we\"ird").deleteOne({_id: {"a": NumberLong("1")}})"#
        );
        assert!(is_generated_write(&statement));
        assert!(delete_matches_key(&statement, &["_id"]));
        assert!(!delete_matches_key(&statement, &["id"]));
        assert!(!delete_matches_key(&statement, &["_id", "a"]));
        assert!(!delete_matches_key("db.c.deleteMany({_id: 1})", &["_id"]));
        assert!(delete_row("c", &[], &[]).is_err());
    }

    /// A batch of several deletes says it is not one transaction, since a
    /// Delete row over selected documents has no draft to say so; one alone
    /// has nothing to add.
    #[test]
    fn several_generated_deletes_are_reviewed_as_not_atomic() {
        let engine = crate::db::Engine::MongoDb;
        let two = crate::sql::draft_batch(
            engine,
            &[draft_delete(&oid(1)), draft_delete(&oid(2))],
            &[],
            &[],
        )
        .expect("two deletes are written");
        assert_eq!(engine.review_notes(&two).len(), 1, "{two}");
        let one = crate::sql::draft_batch(engine, &[draft_delete(&oid(1))], &[], &[])
            .expect("one delete is written");
        assert!(engine.review_notes(&one).is_empty(), "{one}");
    }

    fn draft_delete(id: &str) -> crate::sql::DraftDelete {
        crate::sql::DraftDelete {
            schema: "dbdelve_dev".into(),
            table: "accounts".into(),
            keys: vec![("_id".into(), id.into())],
            null_keys: Vec::new(),
            types: vec![("_id".into(), "objectId".into())],
        }
    }

    fn draft_insert(columns: &[(&str, Option<&str>)]) -> crate::sql::DraftInsert {
        crate::sql::DraftInsert {
            schema: "dbdelve_dev".into(),
            table: "accounts".into(),
            columns: columns
                .iter()
                .map(|(field, value)| ((*field).to_owned(), value.map(str::to_owned)))
                .collect(),
            types: vec![
                ("name".into(), "string".into()),
                ("seats".into(), "int".into()),
            ],
        }
    }

    fn draft_update(id: &str, name: &str) -> PendingRow {
        edited(
            &[("name", typed_text(name))],
            id,
            &[("_id", "objectId"), ("name", "string")],
        )
    }

    fn oid(n: u8) -> String {
        format!("ObjectId('65a4f1c0ffffffffffffff{n:02x}')")
    }

    fn methods_of(batch: &str) -> Vec<Method> {
        parse(batch)
            .unwrap_or_else(|e| panic!("{batch}: {e:?}"))
            .iter()
            .map(|statement| match &statement.target {
                Target::Collection { call, .. } => call.method,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_mongo_draft_is_written_deletes_then_updates_then_inserts() {
        let deletes = [draft_delete(&oid(1)), draft_delete(&oid(2))];
        let updates = [draft_update(&oid(3), "Ada"), draft_update(&oid(4), "Bo")];
        let inserts = [
            draft_insert(&[("name", Some("Cy")), ("seats", Some("3"))]),
            draft_insert(&[("name", Some("Di"))]),
        ];
        let batch = draft_batch(&deletes, &updates, &inserts).unwrap();
        assert_eq!(
            methods_of(&batch),
            [
                Method::DeleteOne,
                Method::DeleteOne,
                Method::UpdateOne,
                Method::UpdateOne,
                Method::InsertOne,
                Method::InsertOne,
            ]
        );
        let lines: Vec<&str> = batch.lines().collect();
        assert_eq!(lines.len(), 6, "{batch}");
        assert!(
            lines
                .iter()
                .all(|line| line.ends_with(';') && !line.ends_with(";;"))
        );
        // Each group keeps the order it was given.
        let key = |n| delete_row("accounts", &[("_id", &oid(n))], &deletes[0].types).unwrap();
        assert_eq!(lines[0], format!("{};", key(1)));
        assert_eq!(lines[1], format!("{};", key(2)));
        assert!(lines[2].contains(&format!(
            "_id: ObjectId(\"65a4f1c0ffffffffffffff{:02x}\")",
            3
        )));
        assert!(lines[3].contains(&format!(
            "_id: ObjectId(\"65a4f1c0ffffffffffffff{:02x}\")",
            4
        )));
        assert!(lines[4].contains(r#""name": "Cy""#), "{}", lines[4]);
        assert!(lines[5].contains(r#""name": "Di""#), "{}", lines[5]);

        assert_eq!(
            draft_batch(&[], &[], &[]),
            Err("There are no edits to apply.".to_owned())
        );
        let one = draft_batch(&deletes[..1], &[], &[]).unwrap();
        assert_eq!(one, format!("{};", key(1)));
        let mut unnamed = draft_delete(&oid(1));
        unnamed.null_keys = vec!["_id".into()];
        assert_eq!(
            draft_batch(&[unnamed], &[], &[]),
            Err("dbdelve cannot name an edited row by its primary key.".to_owned())
        );
        assert!(draft_batch(&[], &[], &[draft_insert(&[("name", Some(""))])]).is_err());
    }

    #[test]
    fn a_mixed_mongo_draft_is_admitted_and_every_widened_shape_refused() {
        let delete = || vec![draft_delete(&oid(1))];
        let update = || vec![draft_update(&oid(3), "Ada")];
        let insert = || vec![draft_insert(&[("name", Some("Cy"))])];
        let shapes: [(&str, Vec<_>, Vec<_>, Vec<_>); 5] = [
            ("delete update insert", delete(), update(), insert()),
            (
                "delete delete",
                vec![draft_delete(&oid(1)), draft_delete(&oid(2))],
                vec![],
                vec![],
            ),
            (
                "insert insert",
                vec![],
                vec![],
                vec![
                    draft_insert(&[("name", Some("a"))]),
                    draft_insert(&[("name", Some("b"))]),
                ],
            ),
            ("update insert", vec![], update(), insert()),
            ("delete insert", delete(), vec![], insert()),
        ];
        for (case, deletes, updates, inserts) in shapes {
            let batch = draft_batch(&deletes, &updates, &inserts).unwrap();
            assert!(is_generated_write(&batch), "{case}: {batch}");
        }
        for single in [
            r#"db.c.insertOne({a: 1})"#,
            "db.c.insertMany([{a: 1}])",
            r#"db.c.deleteOne({_id: 1})"#,
            r#"db.c.updateOne({_id: 1}, {$set: {a: 1}})"#,
        ] {
            assert!(is_generated_write(single), "{single}");
        }

        let c = r#"db.getCollection("accounts")"#;
        for refused in [
            // Out of order: the draft writes deletes, then updates, then inserts.
            "{c}.insertOne({a: 1});\n{c}.deleteOne({_id: 1});",
            "{c}.updateOne({_id: 1}, {$set: {a: 1}});\n{c}.deleteOne({_id: 2});",
            "{c}.insertOne({a: 1});\n{c}.updateOne({_id: 1}, {$set: {a: 1}});",
            // Methods that can reach more than one document, or replace one.
            "{c}.deleteOne({_id: 1});\n{c}.deleteMany({});",
            "{c}.deleteOne({_id: 1});\n{c}.updateMany({_id: 1}, {$set: {a: 1}});",
            "{c}.deleteOne({_id: 1});\n{c}.replaceOne({_id: 2}, {a: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.findOneAndDelete({_id: 2});",
            "{c}.deleteOne({_id: 1});\n{c}.insertMany([{a: 1}]);",
            // A filter that is not exactly `{_id: <literal>}`.
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({_id: 2, a: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({a: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({});",
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({_id: {$ne: 1}});",
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({_id: /./});",
            "{c}.deleteOne({_id: 1});\n{c}.deleteOne({_id: 2}, {collation: {}});",
            "{c}.deleteOne({_id: 1});\n{c}.updateOne({a: 1}, {$set: {a: 1}});",
            "{c}.deleteOne({_id: 1});\n{c}.updateOne({_id: 2}, {$set: {a: 1}}, {upsert: true});",
            "{c}.deleteOne({_id: 1});\n{c}.updateOne({_id: 2}, {$unset: {a: 1}});",
            // One collection of the connected database, and nothing chained.
            "{c}.deleteOne({_id: 1});\ndb.getCollection(\"other\").deleteOne({_id: 2});",
            "{c}.deleteOne({_id: 1});\ndb.getSiblingDB(\"x\").accounts.deleteOne({_id: 2});",
            "{c}.find({}).limit(1);\n{c}.deleteOne({_id: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.find({});",
            "{c}.deleteOne({_id: 1});\ndb.dropDatabase();",
            // An operator riding in a value.
            "{c}.deleteOne({_id: 1});\n{c}.insertOne({\"$where\": \"1\"});",
            "{c}.deleteOne({_id: 1});\n{c}.insertOne({a: {\"$set\": {b: 1}}});",
            "{c}.deleteOne({_id: 1});\n{c}.insertOne({});",
            "{c}.deleteOne({_id: 1});\n{c}.insertOne({a: 1}, {writeConcern: {w: 0}});",
            "{c}.deleteOne({_id: 1});\n{c}.updateOne({_id: 2}, {$set: {a: {$where: \"1\"}}});",
        ] {
            let refused = refused.replace("{c}", c);
            assert!(!is_generated_write(&refused), "{refused} passed the gate");
        }
    }

    #[test]
    fn the_key_check_of_a_mongo_draft_reads_methods_and_collection_from_the_parse() {
        let deletes = [draft_delete(&oid(1)), draft_delete(&oid(2))];
        let updates = [draft_update(&oid(3), "Ada")];
        let inserts = [draft_insert(&[("name", Some("Cy"))])];
        let mixed = draft_batch(&deletes, &updates, &inserts).unwrap();
        assert_eq!(draft_deletes_match(&mixed, &["_id"], "accounts"), Some(2));
        // The keys are read as a set, and the collection by name.
        assert_eq!(
            draft_deletes_match(&mixed, &["_id", "email"], "accounts"),
            None
        );
        assert_eq!(draft_deletes_match(&mixed, &["email"], "accounts"), None);
        assert_eq!(draft_deletes_match(&mixed, &[], "accounts"), None);
        assert_eq!(draft_deletes_match(&mixed, &["_id"], "other"), None);
        // An `updateOne` that names `_id` is not a delete and is not counted.
        let no_deletes = draft_batch(&[], &updates, &inserts).unwrap();
        assert_eq!(
            draft_deletes_match(&no_deletes, &["_id"], "accounts"),
            Some(0)
        );
        // Another collection, or another database, is not the marked document.
        let c = r#"db.getCollection("accounts")"#;
        let on_other = format!(
            r#"{c}.deleteOne({{_id: 1}});{}"#,
            "\ndb.getCollection(\"other\").deleteOne({_id: 2});"
        );
        assert_eq!(draft_deletes_match(&on_other, &["_id"], "accounts"), None);
        let sibling = r#"db.getSiblingDB("x").accounts.deleteOne({_id: 1});"#;
        assert_eq!(draft_deletes_match(sibling, &["_id"], "accounts"), None);
        // Methods are read from the parse: only the three a draft holds.
        for text in [
            "{c}.deleteOne({_id: 1});\n{c}.deleteMany({});",
            "{c}.deleteMany({_id: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.updateMany({_id: 1}, {$set: {a: 1}});",
            "{c}.deleteOne({_id: 1});\n{c}.replaceOne({_id: 2}, {a: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.findOneAndDelete({_id: 2});",
            "{c}.deleteOne({_id: 1});\n{c}.insertMany([{a: 1}]);",
            "{c}.deleteOne({_id: 1});\n{c}.find({});",
            "{c}.deleteOne({_id: 1, a: 2});",
            "{c}.deleteOne({});",
            "{c}.deleteOne({_id: 1}, {_id: 1});",
            "{c}.deleteOne({_id: 1});\ndb.dropDatabase();",
            // An update or insert is pinned to the collection, an update to the key.
            "{c}.deleteOne({_id: 1});\ndb.getCollection(\"other\").updateOne({_id: 2}, {$set: {a: 1}});",
            "{c}.deleteOne({_id: 1});\ndb.getCollection(\"other\").insertOne({a: 1});",
            "{c}.deleteOne({_id: 1});\n{c}.updateOne({a: 2}, {$set: {a: 1}});",
        ] {
            let text = text.replace("{c}", c);
            assert_eq!(
                draft_deletes_match(&text, &["_id"], "accounts"),
                None,
                "{text}"
            );
        }
        // Text that does not parse, or holds no statement, is not a draft.
        assert_eq!(
            draft_deletes_match("db.accounts.deleteOne({_id: ", &["_id"], "accounts"),
            None
        );
        assert_eq!(draft_deletes_match("", &["_id"], "accounts"), None);
        // Each statement is read for what it is, not for where it stands.
        let one = r#"db.accounts.deleteOne({_id: 1})"#;
        assert_eq!(draft_deletes_match(one, &["_id"], "accounts"), Some(1));
    }

    #[test]
    fn the_write_gate_admits_the_four_generated_shapes_and_nothing_else() {
        for admitted in [
            r#"db.getCollection("c").updateOne({_id: 1}, {$set: {"a": 1}})"#,
            r#"db.getCollection("c").updateOne({_id: 1}, {$set: {"a": 1}}); db.getCollection("c").updateOne({_id: "x"}, {$set: {b: {c: [1]}}});"#,
            r#"db.c.updateOne({_id: ObjectId('65a4f1c0ffffffffffffffff')}, {$set: {a: null}})"#,
            r#"db.getCollection("c").insertOne({"a": 1, b: {c: 2}})"#,
            "db.c.insertMany([{a: 1}])",
            r#"db.getCollection("c").deleteOne({_id: {a: 1}}) // why"#,
        ] {
            assert!(is_generated_write(admitted), "{admitted}");
        }
        for refused in [
            "",
            "db.c.find({_id: 1})",
            // An operator smuggled in through a value, at any depth.
            "db.c.updateOne({_id: 1}, {$set: {a: {$where: 'sleep(1000)'}}})",
            "db.c.updateOne({_id: 1}, {$set: {a: [{$gt: 1}]}})",
            "db.c.insertOne({a: {$where: 'x'}})",
            "db.c.insertOne({$where: 'x'})",
            "db.c.deleteOne({_id: {$ne: 1}})",
            "db.c.deleteOne({$where: 'true'})",
            // The filter has to be exactly `_id`, and a value only it equals.
            "db.c.deleteOne({_id: 1, a: 2})",
            "db.c.deleteOne({a: 1})",
            "db.c.deleteOne({})",
            "db.c.deleteOne({_id: /./})",
            "db.c.deleteOne({_id: null})",
            "db.c.deleteOne({_id: [1]})",
            "db.c.deleteOne({_id: ObjectId()})",
            "db.c.updateOne({_id: {$exists: true}}, {$set: {a: 1}})",
            "db.c.updateOne({a: 1}, {$set: {a: 1}})",
            // The update has to be exactly a `$set` of plain fields.
            "db.c.updateOne({_id: 1}, {$unset: {a: ''}})",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}, $inc: {b: 1}})",
            "db.c.updateOne({_id: 1}, {a: 1})",
            "db.c.updateOne({_id: 1}, [{$set: {a: 1}}])",
            "db.c.updateOne({_id: 1}, {$set: {}})",
            "db.c.updateOne({_id: 1}, {$set: {'a.b': 1}})",
            "db.c.updateOne({_id: 1}, {$set: {'$x': 1}})",
            "db.c.updateOne({_id: 1}, {$set: {_id: 2}})",
            "db.c.updateOne({_id: 1}, {$set: {a: 1, a: 2}})",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}}, {upsert: true})",
            // Other methods, other collections, other databases, more statements.
            "db.c.updateMany({_id: 1}, {$set: {a: 1}})",
            "db.c.replaceOne({_id: 1}, {a: 1})",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}}); db.d.updateOne({_id: 1}, {$set: {a: 1}})",
            "db.getSiblingDB('admin').c.updateOne({_id: 1}, {$set: {a: 1}})",
            // Two inserts or two deletes are a draft, admitted in `a_mixed_mongo_draft_is_admitted_and_every_widened_shape_refused`.
            "db.c.insertOne({})",
            "db.c.insertOne({a: 1}, {writeConcern: {w: 0}})",
            "db.c.deleteOne({_id: 1}); db.c.drop()",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}}); db.c.drop()",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}}); db.c.deleteOne({_id: 1})",
            "db.c.drop()",
            "db.dropDatabase()",
            "db.runCommand({delete: 'c', deletes: [{q: {}, limit: 0}]})",
            "show dbs",
            "db.c.updateOne({_id: 1}, {$set: {a: 1}}) db.c.drop()",
        ] {
            assert!(!is_generated_write(refused), "{refused} passed the gate");
        }
    }

    #[test]
    fn the_gate_admits_one_insert_many_of_literal_documents() {
        assert!(is_generated_write(
            r#"db.getCollection("c").insertMany([{"a": 1}, {"b": "x", "n": {"d": [1, 2]}}])"#
        ));
    }

    #[test]
    fn the_gate_refuses_an_insert_many_with_an_operator_or_anything_else() {
        for refused in [
            r#"db.getCollection("c").insertMany([{"$where": "1"}])"#,
            r#"db.getCollection("c").insertMany([{"a": {"$gt": 1}}])"#,
            r#"db.getCollection("c").insertMany([])"#,
            r#"db.getCollection("c").insertMany([{}])"#,
            r#"db.getCollection("c").insertMany([{"a": 1}], {ordered: false})"#,
            r#"db.getCollection("c").insertMany([1])"#,
            r#"db.getCollection("c").insertMany({"a": 1})"#,
            r#"db.getCollection("c").insertMany([{"a": 1, "a": 2}])"#,
            "db.getCollection(\"c\").insertMany([{\"a\": 1}]);\ndb.getCollection(\"c\").insertMany([{\"a\": 2}])",
        ] {
            assert!(!is_generated_write(refused), "{refused} passed the gate");
        }
    }

    /// Format Query's answer for `text`, checked to read back as the same
    /// statements and to be its own answer.
    fn formatted(text: &str) -> String {
        let format = |text: &str| crate::sql::format(crate::db::Engine::MongoDb, text);
        let once = format(text).unwrap_or_else(|refusal| panic!("{text}: {refusal}"));
        assert_eq!(classify(&once), classify(text), "{once}");
        assert_eq!(statements(&once).len(), statements(text).len(), "{once}");
        assert_eq!(
            format(&once).as_deref(),
            Ok(once.as_str()),
            "not idempotent"
        );
        once
    }

    #[test]
    fn a_date_minted_now_reads_back_as_the_same_statement() {
        // Each parse once read the clock afresh, and about one format in five
        // was refused as a different statement.
        for _ in 0..50 {
            assert!(format("db.c.insertOne({at:  new Date(), on: ISODate()})").is_ok());
        }
        assert_eq!(HELD_NOW.get(), None);
    }

    #[test]
    fn a_regex_comes_through_formatting_as_written() {
        // sqlformat made this `/ John Smith /`: another pattern.
        let once = formatted("db.users.find({name: /John  Smith/i})");
        assert_eq!(once, "db.users.find({ name: /John  Smith/i })");
    }

    #[test]
    fn a_comment_never_becomes_code_when_formatted() {
        // sqlformat broke both of these onto lines where the comment's text
        // ran: a live `db.c.drop()`, and a statement made of a note.
        let trailing = "db.c.find({}) // ; db.c.drop()";
        assert_eq!(formatted(trailing), trailing);
        let leading = "// note: drop later\ndb.c.find({})";
        assert_eq!(formatted(leading), leading);
    }

    #[test]
    fn a_long_statement_goes_one_item_per_line() {
        let once = formatted(
            r#"db.orders.aggregate([{$match:{status:"A"}},{$group:{_id:"$cust_id",total:{$sum:"$amount"}}},{$sort:{total:-1}}])"#,
        );
        assert_eq!(
            once,
            "db.orders.aggregate([\n  { $match: { status: \"A\" } },\n  \
             { $group: { _id: \"$cust_id\", total: { $sum: \"$amount\" } } },\n  \
             { $sort: { total: -1 } }\n])"
        );
        let once = formatted(
            "db.c.updateOne({ _id: 1 }, { $set: { name: 'x', tags: ['a', 'b', 'c'], nested: { deep: true } } })",
        );
        assert_eq!(
            once,
            "db.c.updateOne(\n  { _id: 1 },\n  \
             { $set: { name: 'x', tags: ['a', 'b', 'c'], nested: { deep: true } } }\n)"
        );
    }

    #[test]
    fn formatting_keeps_every_comment_and_whatever_stands_between_statements() {
        let text = "db.c.find({\n  a: 1, // the a\n      /* b */ b: 2,\n})\n.sort({ a: -1 })\n\n\
                    show dbs\n  db.c.insertOne({x: new Date(\"2024-01-01T00:00:00Z\")});db.c.countDocuments()";
        assert_eq!(
            formatted(text),
            "db.c.find({\n  a: 1, // the a\n  /* b */ b: 2,\n})\n  .sort({ a: -1 })\n\n\
             show dbs\n  db.c.insertOne({ x: new Date(\"2024-01-01T00:00:00Z\") });db.c.countDocuments()"
        );
    }

    #[test]
    fn a_half_typed_buffer_is_refused_rather_than_formatted() {
        let format = |text: &str| crate::sql::format(crate::db::Engine::MongoDb, text);
        for text in [
            "db.c.find({a:",
            "db.c.find({}).sort(",
            "db.c.insertOne({a: 1}",
        ] {
            let refusal = format(text).expect_err(text);
            assert!(!refusal.contains("dollar"), "{refusal}");
        }
        // Valid JavaScript, but not a statement DBDelve reads.
        assert!(format("db.c.find().count()").is_err());
    }

    #[test]
    fn every_value_reads_back_from_its_extended_json() {
        let values = [
            Value::Null,
            Value::Bool(false),
            Value::Int32(-7),
            Value::Int64(5),
            Value::Double(2.0),
            Value::Double(0.1),
            Value::Double(1e300),
            Value::Double(f64::NEG_INFINITY),
            Value::Decimal128("12345678901234567890.5".into()),
            Value::String("$oid".into()),
            Value::ObjectId(Some([7; 12])),
            Value::Date(-1),
            Value::Binary {
                subtype: 0x80,
                bytes: vec![0, 255],
            },
            Value::Timestamp { t: u32::MAX, i: 1 },
            Value::Regex {
                pattern: "a/b".into(),
                flags: "i".into(),
            },
            Value::Code("x => x".into()),
            Value::MinKey,
            Value::MaxKey,
            Value::Document(vec![(
                "a".into(),
                Value::Array(vec![Value::Int64(1), Value::Document(Vec::new())]),
            )]),
        ];
        for value in values {
            let json = extended(&value).unwrap();
            assert_eq!(from_json(&json), Ok(value), "{json}");
            let row = [Some(crate::import_rows::Value::Json(json))];
            let insert = insert_many("c", &["v"], &[row.iter().map(Option::as_ref).collect()]);
            assert!(is_generated_write(&insert.unwrap()), "{row:?}");
        }
        assert_eq!(extended(&Value::ObjectId(None)), None);
    }

    #[test]
    fn an_imported_number_is_stored_exactly_or_refused() {
        use crate::import_rows::Value as V;
        let number = |text: &str| imported(&V::Number(text.into()));
        assert_eq!(number("7"), Ok(Value::Int32(7)));
        assert_eq!(number("12345678901"), Ok(Value::Int64(12_345_678_901)));
        for double in ["0.1", "1.50", "-2.5e3", "1e22", "-0.0"] {
            assert!(matches!(number(double), Ok(Value::Double(_))), "{double}");
        }
        for decimal in [
            "12345678901234567890",
            "0.12345678901234567890123",
            "123456789012345678901234567890",
            "1e400",
        ] {
            assert_eq!(number(decimal), Ok(Value::Decimal128(decimal.into())));
        }
        assert!(number("1234567890123456789012345678901234567").is_err());
        let json: Json = serde_json::from_str("[12345678901234567890]").unwrap();
        assert_eq!(
            imported(&V::Json(json)),
            Ok(Value::Array(vec![Value::Decimal128(
                "12345678901234567890".into()
            )]))
        );
    }

    #[test]
    fn insert_many_types_each_value_and_leaves_absent_fields_out() {
        use crate::import_rows::Value as V;
        let (n, d, j, b) = (
            V::Number("2.5".into()),
            V::Date {
                text: "2024-02-29".into(),
                millis: 1_709_164_800_000,
            },
            V::Json(serde_json::from_str(r#"{"k": [1]}"#).unwrap()),
            V::Bool(true),
        );
        let s = insert_many(
            "c",
            &["n", "d", "j", "b"],
            &[
                vec![Some(&n), Some(&d), Some(&j), Some(&b)],
                vec![None, None, None, Some(&V::Null)],
            ],
        )
        .unwrap();
        assert_eq!(
            s,
            "db.getCollection(\"c\").insertMany([{\"n\": 2.5, \"d\": ISODate(\"2024-02-29T00:00:00.000Z\"), \"j\": {\"k\": [1]}, \"b\": true},\n{\"b\": null}])"
        );
        assert!(is_generated_write(&s));
    }

    #[test]
    fn find_and_modify_removes_unless_remove_is_literally_false() {
        for text in [
            r#"db.runCommand({findAndModify: "c", query: {a: 1}, remove: true})"#,
            r#"db.runCommand({findAndModify: "c", query: {a: 1}, remove: 1})"#,
            r#"db.adminCommand({findAndModify: "c", remove: "yes"})"#,
        ] {
            assert!(removes(text), "{text}");
        }
        for text in [
            r#"db.runCommand({findAndModify: "c", query: {a: 1}, remove: false, update: {$set: {a: 2}}})"#,
            r#"db.runCommand({findAndModify: "c", query: {a: 1}, update: {$set: {a: 2}}})"#,
            r#"db.runCommand({find: "c", filter: {remove: true}})"#,
        ] {
            assert!(!removes(text), "{text}");
        }
    }

    #[test]
    fn every_remove_call_is_a_removal_wherever_its_collection_comes_from() {
        for text in [
            "db.c.remove({})",
            "db.c.remove({a: 1})",
            "db.c.remove({a: 1}, true)",
            "db.c.remove({a: 1}, {justOne: true})",
            r#"db.getCollection("c").remove({})"#,
            r#"db.getSiblingDB("x").c.remove({})"#,
            "db.c.remove({}); db.c.find()",
            "db.c.deleteOne({_id: 1})",
            "db.c.deleteMany({})",
            "db.c.findOneAndDelete({a: 1})",
            r#"db.runCommand({delete: "c", deletes: [{q: {a: 1}, limit: 1}]})"#,
            r#"db.adminCommand({delete: "c", deletes: [{q: {a: 1}, limit: 0}]})"#,
        ] {
            assert!(removes(text), "{text}");
        }
        for text in [
            "db.c.find({remove: 1})",
            r#"db.c.find({a: "remove()"})"#,
            "db.c.find() // remove()",
            "db.c.find({a: 1})",
            "db.c.insertOne({a: 1})",
            "show collections",
            "",
        ] {
            assert!(!removes(text), "{text}");
        }
        // The human path still cannot read a `remove`.
        assert_eq!(
            classify("db.c.remove({})").destructive,
            [Destructive::Unreadable]
        );
    }

    #[test]
    fn a_javascript_operator_at_any_depth_of_any_argument_runs_a_script() {
        for text in [
            r#"db.c.find({$where: "1"})"#,
            r#"db.c.find({$expr: {$function: {body: "1", args: [], lang: "js"}}})"#,
            r#"db.c.aggregate([{$group: {_id: 1, n: {$accumulator: {init: "1", accumulate: "1", accumulateArgs: [], merge: "1", lang: "js"}}}}])"#,
            r#"db.c.find({a: 1}).sort({$where: "1"})"#,
            r#"db.runCommand({find: "c", filter: {$where: "1"}})"#,
        ] {
            assert!(runs_script(text), "{text}");
        }
        for text in [
            "db.c.find({a: 1})",
            r#"db.c.find({a: "$where"})"#,
            "db.c.aggregate([{$match: {a: 1}}])",
            "garbage(",
        ] {
            assert!(!runs_script(text), "{text}");
        }
    }

    #[test]
    fn a_comment_is_metadata_and_holds_no_script() {
        for text in [
            r#"db.runCommand({find: "c", filter: {a: 1}, comment: {$where: "1"}})"#,
            r#"db.c.find({a: 1}).comment({$where: "1"})"#,
        ] {
            assert!(!runs_script(text), "{text}");
            assert_eq!(classify(text), Verdict::READ, "{text}");
        }
        // The command's own filter is still read.
        let filtered = r#"db.runCommand({find: "c", filter: {$where: "1"}, comment: "why"})"#;
        assert!(runs_script(filtered));
        assert_eq!(classify(filtered), Verdict::FULL);
    }

    #[test]
    fn a_literal_document_spelled_like_javascript_is_data() {
        for text in [
            r#"db.c.aggregate([{$project: {x: {$literal: {$where: "sleep(1)"}}}}])"#,
            r#"db.c.aggregate([{$addFields: {x: {$literal: [{$function: "f"}]}}}])"#,
        ] {
            assert!(!runs_script(text), "{text}");
            assert_eq!(classify(text), Verdict::READ, "{text}");
        }
        // Beside a `$literal`, or in a filter, the operator is still code.
        for text in [
            r#"db.c.aggregate([{$project: {x: {$literal: 1}}}, {$match: {$where: "1"}}])"#,
            r#"db.c.find({$where: "1", a: {$literal: 1}})"#,
        ] {
            assert!(runs_script(text), "{text}");
            assert_eq!(classify(text), Verdict::FULL, "{text}");
        }
    }

    #[test]
    fn only_current_op_and_connection_status_with_privileges_disclose() {
        for text in [
            "db.adminCommand({currentOp: 1})",
            "db.adminCommand({currentOp: 1, $all: true})",
            "db.runCommand({currentOp: 1})",
            "db.adminCommand('currentOp')",
            "db.getSiblingDB('admin').adminCommand({currentOp: 1})",
            "db.runCommand({explain: {currentOp: 1}})",
            "db.adminCommand({aggregate: 1, pipeline: [{$currentOp: {allUsers: true}}], cursor: {}})",
            "db.c.aggregate([{$currentOp: {}}])",
            "db.runCommand({connectionStatus: 1, showPrivileges: true})",
            "db.runCommand({connectionStatus: 1, showPrivileges: 1})",
            "db.adminCommand({connectionStatus: 1, showPrivileges: true})",
        ] {
            assert!(discloses(text), "{text}");
        }
        for text in [
            "db.runCommand({connectionStatus: 1})",
            "db.runCommand({connectionStatus: 1, showPrivileges: false})",
            "db.c.find({currentOp: 1})",
            "db.runCommand({ping: 1, currentOp: 1})",
            "db.runCommand({ping: 1})",
            "garbage(",
            "show dbs",
        ] {
            assert!(!discloses(text), "{text}");
        }
    }
}
