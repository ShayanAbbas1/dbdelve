use std::borrow::Cow;
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext, ClickEvent, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};
use gpui_component::{
    InteractiveElementExt,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, PopupMenu, PopupMenuItem},
    table::TableEvent,
    table::{Column, TableDelegate, TableState},
    tooltip::Tooltip,
};

use crate::{
    ShowReferences, Workspace,
    choices::{Choice, Choices},
    date_card::{self, DateCard, DateCardEvent, holds_keyboard},
    db::{self, EditTarget, QueryResult},
    export::{self, ExportFormat, FixedCopy},
    icons::icon,
    sql::{Mode, SortKey},
    store::{GRID_ROW_CAP, StoredGrid, captured_at},
    theme::{
        ConnectionColor,
        color::{Rgba, Srgb},
        fonts, layout, theme,
    },
    ui::{Control, Tone, choices_text, clipped_line, icon_button},
};

pub use crate::export::COPIED_ROWS_TEXT_LIMIT;

/// `text` for the clipboard, with `rows` beside it for a paste back into
/// DBDelve ([`export::CopiedRows`]), under a `text` that may not start with a
/// header.
pub fn copied_row_slice(
    text: String,
    header: bool,
    columns: &[db::Column],
    rows: &[db::Row],
    cell_types: &[Vec<&str>],
) -> ClipboardItem {
    if text.len() > COPIED_ROWS_TEXT_LIMIT {
        return ClipboardItem::new_string_with_json_metadata(
            text,
            export::CopiedRows::columns_only(columns, header),
        );
    }
    ClipboardItem::new_string_with_json_metadata(
        text,
        export::CopiedRows::new(columns, rows, cell_types),
    )
}

/// What a copy puts on the clipboard: `item`, whose text is also offered as
/// HTML where `html` says it is a table, for what makes one of it on paste.
pub struct Copied {
    pub item: ClipboardItem,
    pub html: bool,
}

/// `result` as a copy in `format`, which the caller has made
/// [`ExportFormat::effective`].
pub fn copied_as(
    format: ExportFormat,
    engine: db::Engine,
    target: &export::InsertTarget,
    result: &QueryResult,
) -> Result<Copied, String> {
    let text = format.render(engine, target, result)?;
    Ok(Copied {
        item: copied_row_slice(
            text,
            format.has_header(true),
            &result.columns,
            &result.rows,
            &result.cell_types,
        ),
        html: format == ExportFormat::Html,
    })
}

/// ponytail: a column is a few hundred pixels wide, so shaping more than this is
/// work nobody can see -- and `db` deliberately keeps whole values, which run to
/// megabytes for JSONB and PostGIS. The row inspector is where a whole value
/// gets read; this is the visual-only clip the spec's §4.4 allows.
const CELL_DISPLAY_LIMIT: usize = 300;
/// How far `clip` reads into a value with line breaks before giving up on
/// finding the rest of what it would show. Generous next to the limit, so an
/// indented document still fills its cell.
const CLIP_SCAN_LIMIT: usize = 16 * CELL_DISPLAY_LIMIT;

/// ponytail: the inspector shows the value, not a column's worth of it -- but
/// "the value" has to stop somewhere, because a multi-megabyte document laid
/// out as wrapped text stalls the frame it is laid out in. `cmd+c` on the cell
/// still copies all of it. Raise this if a real value gets cut.
pub(crate) const FIELD_DISPLAY_LIMIT: usize = 4_000;

/// How much of a row's name the cell menu's Open entry spells out.
const OPEN_LABEL_CHARS: usize = 40;

/// What an absent value is called wherever one is shown.
pub const NULL_LABEL: SharedString = SharedString::new_static("NULL");

/// What a staged `DEFAULT` is called in the cell holding it. Its own word
/// rather than NULL's: the server resolves the two to different values, and a
/// cell that painted one of them for the other would be lying about the write.
pub const DEFAULT_LABEL: SharedString = SharedString::new_static("DEFAULT");

/// The narrowest a drag can leave a column, and the narrowest one is fitted to.
const MIN_COLUMN_WIDTH: f32 = 60.0;
/// The widest a column is fitted to, at the grid's default size. A JSON or a
/// long text column would otherwise take the screen to show one value, which
/// the row inspector shows better.
const MAX_FITTED_WIDTH: f32 = 400.0;
/// How wide a header's tooltip grows before it wraps, and how much of a
/// comment it holds, on one paragraph: a tooltip has no width of its own and
/// does not scroll, and a comment can be any length and any number of lines.
/// The Structure tab keeps all of it.
const TOOLTIP_MAX_WIDTH: f32 = 480.0;
const TOOLTIP_COMMENT_CHARS: usize = 300;
/// How many of the first rows a column is fitted to: a screenful and then
/// some, so a column is sized by what is seen first, and fitting stops costing
/// anything once they are in.
const FITTED_ROWS: usize = 200;
/// A character's advance as a share of the font size in the bundled Lilex, a
/// monospaced face. What a grid is fitted with before the face it is drawn in
/// has been measured, which needs the text system (`fit_to_face`).
const ESTIMATED_ADVANCE: f32 = 0.6;

/// The table's column 0 is the row-number gutter, which is not part of the
/// result: every index the library hands the delegate is one past the result's
/// own, and every index the delegate hands back is put one past it.
const GUTTER: usize = 1;
/// One digit's advance in the grid's monospaced face, near enough to size the
/// row-number column to its widest number.
const DIGIT_WIDTH: f32 = 8.0;

/// A gutter cell: the row number's box, evenly padded. It draws no divider of
/// its own -- the library closes a fixed column with one.
fn gutter_cell() -> Div {
    div().flex().items_center().px(px(layout::SPACE_SM))
}

/// The relations pointing at a column: an index into the structure's
/// `referenced_by` and the label to show for it.
type ReferenceMenu = Rc<Vec<(usize, SharedString)>>;

/// A row's schema and table, its primary key as column/value pairs, and the
/// columns of a row named by every value that were NULL — what a one-row
/// `DELETE` needs and nothing else.
pub type RowKey = (String, String, Vec<(String, String)>, Vec<String>);

/// A row's key columns against the values the server sent, and the columns of a
/// row named by every value that were NULL.
type KeyValues = (Vec<(String, String)>, Vec<String>);

/// Which row of the grid a statement of the draft's batch is written for, in the
/// order [`crate::sql::draft_batch`] writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DraftRow {
    /// A `DELETE` of this fetched row.
    Marked(usize),
    /// An `UPDATE` of this fetched row.
    Updated(usize),
    /// An `INSERT` of this added row, counted from 0 among the added rows.
    Added(usize),
}

/// Which row of the draft a statement of a verified apply was written for, by
/// what names it and not by where it sits: a marked or edited document by the
/// key values it was fetched with (a sort in memory moves the fetched rows while
/// an apply is out), an added row by its place among the added rows, which a
/// sort never moves. A key value is held with its cell's type: MongoDB draws
/// the integer `1` and the string `"1"` alike, and they are two documents.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum StepRow {
    Fetched(Vec<(String, String)>, Vec<Option<String>>),
    Added(usize),
}

/// What Delete row does on a grid, which turns on its tab, its view and its
/// target, none of which the grid can see: whether the row menu offers it, and
/// what the entry says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowDeletes {
    #[default]
    Not,
    /// One `DELETE`, of the active row, reviewed.
    One,
    /// One `DELETE` per selected row, reviewed as one batch.
    Selected,
    /// The selected rows' deletion marks toggled, in a Draft view.
    Marks,
}

/// A grid's schema and table, and the columns a new row of it fills as
/// column/type pairs — what the New row form is built from.
pub type InsertTarget = (String, String, Vec<(String, String)>);

/// A grid's selection, apart from the grid it was made in.
pub struct GridSelection {
    active: Option<(usize, usize)>,
    rows: std::collections::BTreeSet<usize>,
    anchor: Option<usize>,
    from_gutter: bool,
    row: Option<usize>,
    cells: Vec<CellPick>,
    columns: std::collections::BTreeSet<usize>,
    cell_anchor: Option<(usize, usize)>,
    column_anchor: Option<usize>,
    emptied: bool,
}

/// Cells picked by one click, as indices into `result.rows` and `columns`:
/// `rows` under each of `cols`.
#[derive(Clone, Debug, PartialEq)]
struct CellPick {
    rows: std::ops::RangeInclusive<usize>,
    cols: Vec<usize>,
}

/// The columns a grid hides and pins, and the binary ones it parses, by name,
/// carried from one result to the next in the same tab.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnView {
    hidden: Vec<ColumnKey>,
    pinned: Vec<ColumnKey>,
    parsed: Vec<(ColumnKey, BinaryForm)>,
}

/// What a binary column's bytes are drawn as. Drawn only: a copy, an export,
/// a sort, a filter and a written-back literal all read the server's own
/// spelling, which is the one form of the bytes every one of them can trust.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryForm {
    Hex,
    Text,
    Base64,
}

impl BinaryForm {
    pub const ALL: [Self; 3] = [Self::Hex, Self::Text, Self::Base64];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hex => "Hex",
            Self::Text => crate::i18n::t("result_grid.text_utf_8"),
            Self::Base64 => "Base64",
        }
    }

    /// A snapshot's spelling. A name rather than an index, and one this
    /// build does not know is dropped rather than failing the whole snapshot.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Hex => "hex",
            Self::Text => "text",
            Self::Base64 => "base64",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|form| form.slug() == slug)
    }

    /// The bytes `text` spells in this form, typed into a cell of `engine`'s,
    /// or why it spells none. Hex is the driver's own spelling, which is what
    /// the cell shows, or bare digits, so a NULL cell can be typed into; empty
    /// text is no bytes in every form.
    fn read(self, text: &str, engine: db::Engine) -> Result<Vec<u8>, &'static str> {
        use base64::Engine as _;
        match self {
            Self::Text => Ok(text.as_bytes().to_vec()),
            Self::Base64 => base64::engine::general_purpose::STANDARD
                .decode(text)
                .map_err(|_| crate::i18n::t("result_grid.this_is_not_base64_so_it_was")),
            Self::Hex => engine
                .bytes_of(text, usize::MAX)
                .or_else(|| hex::decode(text).ok())
                .ok_or(crate::i18n::t(
                    "result_grid.this_is_not_hex_pairs_of_digits",
                )),
        }
    }

    /// How many bytes it takes to fill `chars` characters.
    fn bytes_for(self, chars: usize) -> usize {
        match self {
            Self::Hex => chars.div_ceil(2),
            Self::Base64 => chars.div_ceil(4) * 3,
            Self::Text => chars * 4,
        }
    }

    /// `bytes` in this form, ending in `…` where `cut` says more followed.
    /// `None` for bytes that are not UTF-8, which are never shown as text
    /// with replacement characters standing in for what they hold.
    fn show(self, bytes: &[u8], cut: bool) -> Option<String> {
        use base64::Engine as _;
        let mut shown = match self {
            Self::Hex => hex::encode_upper(bytes),
            Self::Base64 => base64::engine::general_purpose::STANDARD.encode(bytes),
            Self::Text => match std::str::from_utf8(bytes) {
                Ok(text) => text.to_string(),
                // The read stopped inside a character, not on a byte that
                // was never part of one.
                Err(error) if cut && error.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()])
                        .ok()?
                        .to_string()
                }
                Err(_) => return None,
            },
        };
        if cut {
            shown.push('…');
        }
        Some(shown)
    }
}

/// A column by name, and which of the columns sharing that name it is:
/// `SELECT a, a` has two columns `a`, and hiding the second must not hide
/// the first on the next run.
type ColumnKey = (String, usize);

/// A column's width as carried to the next result with the same columns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnWidth {
    pub width: Pixels,
    /// Set by the user's drag rather than fitted, and so never fitted again.
    pub dragged: bool,
}

/// How a column came by its width.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sizing {
    /// Fitted to its header and values, and never narrower than `floor`: a
    /// width carried from an earlier result of the same columns, so a re-run
    /// does not snap its columns narrower.
    Fitted {
        floor: f32,
    },
    Dragged,
}

/// One character's advance in each face a column is fitted to: the values,
/// the header's name and its type label.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Advances {
    value: f32,
    name: f32,
    data_type: f32,
}

impl Advances {
    fn estimated() -> Self {
        Self {
            value: layout::grid(layout::BODY_FONT_SIZE) * ESTIMATED_ADVANCE,
            name: layout::grid(layout::TEXT_SM) * ESTIMATED_ADVANCE,
            data_type: layout::grid(layout::TEXT_XS) * ESTIMATED_ADVANCE,
        }
    }

    /// Measured in the grid's own family. A monospaced face is what the grid
    /// is drawn in, so one advance stands for every character.
    fn measured(family: &SharedString, cx: &App) -> Self {
        let text = cx.text_system();
        let advance = |size: f32, weight: gpui::FontWeight| {
            let font = text.resolve_font(&gpui::Font {
                weight,
                ..gpui::font(family.clone())
            });
            text.ch_advance(font, px(size))
                .map_or(size * ESTIMATED_ADVANCE, f32::from)
        };
        Self {
            value: advance(
                layout::grid(layout::BODY_FONT_SIZE),
                gpui::FontWeight::NORMAL,
            ),
            name: advance(layout::grid(layout::TEXT_SM), gpui::FontWeight::MEDIUM),
            data_type: advance(layout::grid(layout::TEXT_XS), gpui::FontWeight::NORMAL),
        }
    }
}

/// A fitted column's width: as wide as the wider of its header and its widest
/// value, each with its padding, between the drag minimum and `cap`, and never
/// narrower than a width carried over.
fn fitted_width(header: f32, value: f32, cap: f32, floor: f32) -> f32 {
    header
        .max(value)
        .ceil()
        .clamp(MIN_COLUMN_WIDTH, cap.max(MIN_COLUMN_WIDTH))
        .max(floor)
}

/// What a copy takes from the grid, picked when the copy is asked for. A
/// copy that waits for its table's fills renders this, and not whatever is
/// selected by the time the fills are known.
pub enum Picked {
    Rows(Box<QueryResult>),
    /// The active cell's value, as Copy Cell copies it.
    Value(String),
}

/// The live session and name resolution under which a grid was fetched.
/// Restored snapshots have no evidence of the original session.
#[derive(PartialEq, Eq)]
pub(crate) struct ResultScope {
    pub(crate) generation: u64,
    pub(crate) revision: u64,
    pub(crate) database: Option<String>,
    pub(crate) schema: Option<String>,
}

pub struct ResultGrid {
    pub(crate) fetched_in: Option<ResultScope>,
    /// Which rows sit at which index: new with every grid and every reorder,
    /// so whatever holds a row by its index can tell it now names another.
    rows_id: u64,
    /// Bumped when fetched values or their types change in place, which leaves
    /// `rows_id` as it was.
    replaced: u64,
    columns: Vec<Column>,
    /// Per column, how it came by its width.
    sizing: Vec<Sizing>,
    /// Per column, the most characters a value shows among the rows fitted so
    /// far. It only grows, so a column never narrows under rows already on
    /// screen as more arrive.
    widest: Vec<usize>,
    /// How many of the first rows `widest` has read.
    fitted_rows: usize,
    /// The grid's family and scale the widths were fitted in, or `None` while
    /// they are fitted to `Advances::estimated`.
    face: Option<(SharedString, f32)>,
    /// Whether the headers draw their column's type, as [`ShowColumnTypes`]
    /// was when the widths were last fitted.
    show_types: bool,
    advances: Advances,
    /// A fitted width changed since the table last read the widths, which it
    /// does only on a refresh.
    resized: bool,
    pub(crate) column_picker_open: bool,
    /// The columns as drawn, left to right: indices into `columns`, the pinned
    /// ones first. A column missing from it is hidden. Everything else in the
    /// grid -- `active`, the pending edits, the sort -- speaks in indices into
    /// `columns`, and only the library's side of `TableDelegate` speaks in
    /// these positions, so the translation lives where `GUTTER` is added and
    /// taken away and nowhere else.
    view: Vec<usize>,
    /// How many leading entries of `view` are pinned to the left edge.
    pinned: usize,
    /// Shared with the JSON view's background writers, which read it as it
    /// was when they were asked; a change here copies it first while one of
    /// them still holds it.
    result: Arc<QueryResult>,
    /// Per column, read for every visible cell on every frame, and
    /// `db::is_numeric_type` lowercases the type name to answer.
    numeric: Vec<bool>,
    /// The keys the rows are in order by, as column indices: a readout of the
    /// statement's `ORDER BY` when the server sorted them, or the view's own
    /// keys when `sort_in_memory` did.
    sort: Vec<(usize, bool)>,
    /// Whether a header click can sort this result at all. A control that does
    /// nothing is worse than no control.
    sortable: bool,
    /// Where each row held sat in the result the server sent, for a sort in
    /// memory to break ties by and to return to when its last key is clicked
    /// away. Empty means every row is where it was.
    fetched: Vec<usize>,
    /// The cell a keystroke acts on. dbdelve's, not the library's: gpui-component
    /// tracks a selected row *or* a selected column as mutually exclusive
    /// modes and never a cell, so a coordinate has to be assembled here or
    /// `Enter` has no target. A click sets it outright; the library's arrow
    /// keys reach it through `select_row` and `select_col`. Both paths end in
    /// `set_active`, so there is one answer to where the user is.
    active: Option<(usize, usize)>,
    /// How wide the scrolling columns were laid out last frame, for
    /// `keep_active_in_view`.
    laid_out_width: Pixels,
    /// The horizontal offset last frame, for selecting a fixed column to put
    /// back after the library scrolls it away.
    painted_x: Pixels,
    /// What the user has changed and not yet applied. No value in
    /// `result.rows` is ever written -- a sort in memory moves whole rows, and
    /// these with them -- so the grid can always show pending against
    /// as-fetched and discarding is dropping this.
    ///
    /// ponytail: a linear scan per visible cell per frame, over the handful of
    /// cells one person edits between applies. A map keyed by `(row, col)` is
    /// the upgrade path if that handful ever becomes thousands.
    pending: Vec<PendingEdit>,
    /// The one cell showing an input, if any. At most one: an input is a far
    /// heavier thing to draw than the text every other cell paints.
    editing: Option<Editing>,
    /// The row the ring last left while it held edits, until the workspace takes
    /// it ([`Self::take_left_row`]). The grid does not know the view's edit mode,
    /// so it only records.
    left_row: Option<usize>,
    /// The cell, and the input, a ring move closed without committing, until
    /// the workspace stages it ([`Self::commit_closed_input`]): what was typed
    /// in it is kept as a staged edit in every view, and a Row view sends it
    /// with its row.
    closed_input: Option<(usize, usize, OpenInput)>,
    /// The row whose send the server refused, and what it said, until that row
    /// is edited, reverted or sent.
    send_failure: Option<(usize, String)>,
    /// The row a Row send is out for, the columns it carries and the rows it
    /// was taken from ([`Self::rows_id`]), from [`Self::begin_send`] until
    /// [`Self::end_send`].
    sending: Option<(u64, usize, Vec<usize>)>,
    /// Set when `COMMIT` of an apply was sent and its answer was lost: whether
    /// the draft landed is not known. Only a read of the rows from the server
    /// clears it, and that replaces the grid whole (a new grid is never
    /// marked); a sort in memory and a discarded draft read nothing.
    outcome_unknown: bool,
    /// When these rows were snapshotted, for a grid that came off disk.
    ///
    /// Held here rather than on the tab because a completed run replaces the
    /// whole delegate: there is no field anyone has to remember to clear, and
    /// so no way for a live result to keep claiming it is a snapshot.
    captured: Option<u64>,
    /// Which of a run's result sets these rows are, while the run is still
    /// appending them (`db::Fed::set`). Dropped with the delegate, like
    /// `captured`, when the finished result replaces it.
    streamed: Option<usize>,
    /// When a streamed run's kept rows reached the limit, for its clock to
    /// stop at.
    filled: Option<std::time::Instant>,
    /// Whether a restored grid's edits wait on the user accepting that its rows
    /// may be stale. Session-only, and dropped with the delegate like
    /// `captured` is, so a run's own rows never ask.
    unconfirmed: bool,
    /// Which result columns carry a foreign key, as indices into `columns`.
    /// Empty until a relation's structure says otherwise, and empty forever on
    /// a query result: a statement can join as many relations as it likes, so
    /// there is no one relation whose keys these columns could be.
    foreign_keys: Vec<usize>,
    /// Which of this result's columns the server declared `NOT NULL`, and
    /// which it gave a default. Indices into `columns`, filled from a
    /// relation's structure the way `foreign_keys` is — so a column absent from
    /// both lists is one nothing has said anything about, which is every column
    /// of a query result.
    not_nullable: Vec<usize>,
    has_default: Vec<usize>,
    /// The values each enum column takes, by index into `columns`, for the
    /// list an input on one of its cells offers. Filled from a relation's
    /// structure like the lists above, so a query result offers none.
    choices: Vec<(usize, Vec<SharedString>)>,
    /// The columns a relation's structure names as booleans, by index into
    /// `columns`, each with its true and false. Beside the result's own type,
    /// which can say less: MySQL's is `tinyint` for a `tinyint(1)`.
    booleans: Vec<(usize, [&'static str; 2])>,
    /// The rows the user added in a Draft view, in the order they were added,
    /// after every fetched row: the display index of `added[i]` is
    /// `fetched_rows() + i`. Kept apart from `pending` because a `(row, col)`
    /// there would name a fetched row once `append_rows` extends `result.rows`,
    /// and `result.rows` is never written, so discarding the draft is dropping
    /// this and `pending`.
    added: Vec<AddedRow>,
    /// The fetched rows the user marked for deletion in a Draft view, by index
    /// into `result.rows`: remapped by a sort in memory as `pending`'s rows
    /// are, so a mark stays on the row it was put on. An added row is never
    /// marked, it is removed (`toggle_marks`).
    marked: std::collections::BTreeSet<usize>,
    /// The columns the server fills itself on an insert and refuses a value
    /// for (`Engine::generates`), by index into `columns`, marked where the
    /// structure arrives. An added row takes no value in them.
    generated: Vec<usize>,
    /// The enum columns, marked where the structure arrives, and `None` until
    /// it does. For showing only: `result.columns` keeps the type the driver
    /// gave, which filtering, editing and export read.
    enums: Option<Vec<(usize, EnumColumn)>>,
    /// What hovering a column's header says, by index into `columns`: its
    /// comment, clipped, then an enum's values. Marked where the structure
    /// arrives. Keep the sections separate so only the gap between them is styled.
    tooltips: Vec<(usize, Arc<[SharedString]>)>,
    /// The hover group each key column's cells share, one per key column and
    /// built where the keys are marked. `render_td` runs for every visible cell
    /// every frame, and a group named there would be a `format!` per cell per
    /// frame.
    follow_groups: Vec<SharedString>,
    /// For each column another relation points at, the menu of those relations:
    /// an index into the structure's `referenced_by` and the label to show.
    /// Built where the references are marked, for the reason `follow_groups`
    /// is, and shared into each cell's menu.
    reference_menus: Vec<(usize, ReferenceMenu)>,
    /// The result columns that make up the relation's primary key, marked
    /// where the structure arrives, by name for the reason `foreign_keys` is.
    primary_key: Vec<usize>,
    /// The column naming what each row opens as a result of its own
    /// (`Engine::opened_column`), marked where the structure arrives.
    opened: Option<usize>,
    /// The rows picked out by clicks in the gutter or cells, for a multi-row copy.
    /// Separate from `active`, which is the single cell the keyboard and the
    /// single-cell gestures act on.
    selected_rows: std::collections::BTreeSet<usize>,
    /// The row a plain click lands on, which a shift-click
    /// extends a range from.
    row_selection_anchor: Option<usize>,
    /// Whether the gutter made the row selection. A click on a cell selects
    /// its row too, and `cmd+c` there means the cell.
    rows_from_gutter: bool,
    /// The cells picked, one click each: a cell alone or a shift-click's
    /// rectangle, never one entry per cell, so a rectangle down a whole
    /// result costs what one cell does. Their rows are `selected_rows` too,
    /// which every row action reads, so a cell selection changes what a copy
    /// cuts to and nothing else ([`Self::covered`]).
    cell_picks: Vec<CellPick>,
    /// The columns `cell_picks` are in, kept beside them: every drawn cell
    /// asks whether it is covered on every frame.
    cell_cols: std::collections::BTreeSet<usize>,
    /// The whole columns picked from the header, by index into `columns`. A
    /// column selection selects no row: it is for copying.
    selected_cols: std::collections::BTreeSet<usize>,
    /// The cell a shift-click on a cell extends a rectangle from.
    cell_anchor: Option<(usize, usize)>,
    /// The column a shift-click on a header extends a span from.
    column_anchor: Option<usize>,
    /// Set when a toggle took out the last row, cell or column picked, until
    /// the ring moves: the ring is then on what the user took out, and a copy
    /// or a row action takes nothing rather than it.
    emptied: bool,
    /// What the server fills itself of the table behind the rows: its
    /// computed columns and its numbered ones, by their real names. Read once
    /// by the workspace, on a session of its own, before a copy as INSERTs,
    /// which leaves them out as a file export does. `None` until then.
    table_fills: Option<(Vec<String>, Vec<String>)>,
    /// A row the pointer has just selected itself. Telling the library about
    /// it echoes back as `TableEvent::SelectRow`, which must not collapse the
    /// range or toggle the click just made the way a keyboard move does.
    pointer_row: Option<usize>,
    /// The row the library last selected, until it clears its selection: what
    /// the row panel shows. Kept here because the library reports its own only
    /// while it is selecting rows, and `left`, `right`, `tab` and a header
    /// click switch it to selecting a column, which keeps the row.
    selected_row: Option<usize>,
    /// Where the pointer last went down on a reference arrow, for the popup it
    /// opens to hang from.
    reference_anchor: Option<Point<Pixels>>,
    /// The connection's mode, cached because `editable` is asked by the grid's
    /// own double-click handler, which has no route back to the profile.
    /// `Workspace::set_mode` is the only thing that writes it after construction.
    mode: Mode,
    /// Whether a row holding a staged cell, an added row or a delete mark is
    /// washed as a whole. A Classic view paints the per-cell edited wash alone,
    /// and the grid cannot see its tab's mode, so the completion handler,
    /// `hydrate_tab` and `Workspace::set_edit_mode` write it here.
    row_washes: bool,
    /// Asked, never matched on, which of the column types is bytes.
    engine: db::Engine,
    /// The binary columns drawn as something other than what the server
    /// sent, as indices into `columns`. A handful at most, scanned per cell.
    binary_forms: Vec<(usize, BinaryForm)>,
    /// Whether the target writes a binary cell back
    /// ([`db::Target::edits_bytes`]), which the engine alone cannot say.
    edits_bytes: bool,
    /// Whether the rows are a table's that Import Rows writes into, marked the
    /// way the structure's keys are, so the cell menu offers a paste.
    takes_imports: bool,
    /// What Delete row does here, written by the workspace beside
    /// `row_washes`, so the row menu can offer it under the right name.
    row_deletes: RowDeletes,
    /// The table's own focus handle, recorded by the right click that opens the
    /// row menu. The menu dispatches its action into whatever holds focus, and
    /// `context_menu` is handed the delegate alone -- the table is mid-update
    /// there, so its handle cannot be read back out of the entity.
    focus: Option<FocusHandle>,
}

/// What a pending edit will write. Both keywords are their own states,
/// because they are writes dbdelve cannot spell as a value: `'NULL'` and
/// `'DEFAULT'` are the words, and the column's own default is a thing only the
/// server knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewValue {
    /// Quoted as the characters it is. A user who types `DEFAULT` into a cell
    /// means the seven-character string; the keyword has its own arm.
    Value(SharedString),
    Null,
    Default,
    /// What was typed into a binary cell, read back to bytes by its column's
    /// form and written as the engine's literal of them
    /// ([`db::Engine::binary_literal`]), never as the text it was typed as.
    Bytes(Vec<u8>),
}

/// What a non-NULL cell sorts as. Numbers rank ahead of text, so a document
/// field holding both, or a number column holding a value that does not read
/// as one, still has one order to be put in.
enum SortValue<'a> {
    Number(f64),
    Text(&'a str),
}

impl SortValue<'_> {
    /// Total, as `sort_by` needs: `total_cmp` places NaN rather than refusing
    /// to compare it.
    fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            // Case folded, so a column of names does not put every capital
            // ahead of every lowercase letter.
            (Self::Text(a), Self::Text(b)) => text_order(a, b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
        }
    }
}

/// Most comparisons stop in an ASCII prefix. At the first non-ASCII byte,
/// compare both remaining strings as before: a lowercase mapping can expand
/// to several characters or even match an ASCII letter (K and k).
fn text_order(a: &str, b: &str) -> Ordering {
    for (i, (x, y)) in a.bytes().zip(b.bytes()).enumerate() {
        if !x.is_ascii() || !y.is_ascii() {
            return a[i..]
                .chars()
                .flat_map(char::to_lowercase)
                .cmp(b[i..].chars().flat_map(char::to_lowercase));
        }
        if !x.eq_ignore_ascii_case(&y) {
            return x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        }
    }
    a.len().cmp(&b.len())
}

/// One changed cell, held beside the fetched value rather than over it.
#[derive(Clone)]
struct PendingEdit {
    row: usize,
    col: usize,
    /// What will be written. Whole, because this is what the `UPDATE` carries.
    value: NewValue,
    /// What the column paints, clipped the way a fetched value is, and absent
    /// for either keyword for the same reason a fetched NULL is: the cell
    /// already paints the keyword in italics, and a second spelling of it on
    /// screen is one too many.
    shown: Option<SharedString>,
}

/// One row added in a Draft view. Only the cells the user touched are held: a
/// column left out is one the server's default fills, which is a different
/// write from `''` or `NULL`.
#[derive(Clone)]
struct AddedRow {
    /// The touched cells by column index. Never `NewValue::Default`: staging
    /// that takes the cell back out, since leaving it out is what it means.
    cells: Vec<(usize, NewValue)>,
}

struct Editing {
    row: usize,
    col: usize,
    /// Built on the first render of the cell, because an input needs a window
    /// and opening an edit deliberately does not.
    input: Option<OpenInput>,
}

/// A cell's input and the text it opened with. Untouched text is compared
/// against that seed, not the cell's current one: a Row send landing under
/// an open input changes the cell, and the old text would read as typed.
#[derive(Clone)]
struct OpenInput {
    input: Entity<InputState>,
    seed: SharedString,
    /// The values offered under the input, where the column has any.
    choices: Option<Choices>,
    /// The calendar and time field under it, where the column holds dates or
    /// times.
    date_card: Option<Entity<DateCard>>,
}

impl OpenInput {
    /// The text the edit takes from the input.
    fn text(&self, cx: &App) -> SharedString {
        date_card::taken(&self.date_card, self.input.read(cx).value(), cx)
    }
}

/// One row's worth of pending edits, resolved to real column names and ready
/// for `sql::update_row`. Alias resolution happens here so the caller does none.
#[derive(Default)]
pub struct PendingRow {
    pub schema: String,
    pub table: String,
    /// Real column name and its new value, one per changed column.
    pub sets: Vec<(String, NewValue)>,
    /// The key columns' real names against their **as-fetched** values: the row
    /// is identified by what the server holds, not by what the user has typed.
    pub keys: Vec<(String, String)>,
    /// The columns of a row named by every value that read NULL, which `keys`
    /// leaves out; always empty for a row named by a unique key.
    pub null_keys: Vec<String>,
    /// How the row's update is written.
    pub update: db::UpdateSpelling,
    /// Real column name against its type, where the result says it.
    pub types: Vec<(String, String)>,
    /// Each changed column's as-fetched value, where it has one: what an edit
    /// that writes only its differences is diffed against.
    pub held: Vec<(String, String)>,
}

fn numeric_columns(engine: db::Engine, columns: &[db::Column]) -> Vec<bool> {
    columns
        .iter()
        .map(|column| {
            column
                .data_type
                .as_deref()
                .is_some_and(|data_type| engine.is_numeric_type(data_type))
        })
        .collect()
}

fn next_rows_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl ResultGrid {
    /// An empty grid never has an edit target, so `editable` refuses on that
    /// alone -- the mode it starts with cannot matter, and callers that build
    /// one before a profile is known (`new_grid`) have no mode to give it.
    pub fn empty() -> Self {
        Self::new(QueryResult::default(), Mode::default())
    }

    /// A second visible view needs its own TableState for column bounds and
    /// scrolling. Share the fetched rows, but never mount the live input twice.
    pub(crate) fn preview(&self) -> Self {
        Self {
            result: self.shared_result(),
            columns: self.columns.clone(),
            sizing: self.sizing.clone(),
            widest: self.widest.clone(),
            fitted_rows: self.fitted_rows,
            face: self.face.clone(),
            show_types: self.show_types,
            advances: self.advances,
            view: self.view.clone(),
            pinned: self.pinned,
            numeric: self.numeric.clone(),
            sort: self.sort.clone(),
            pending: self.pending.clone(),
            send_failure: self.send_failure.clone(),
            added: self.added.clone(),
            marked: self.marked.clone(),
            primary_key: self.primary_key.clone(),
            enums: self.enums.clone(),
            tooltips: self.tooltips.clone(),
            engine: self.engine,
            binary_forms: self.binary_forms.clone(),
            ..Self::empty()
        }
    }

    pub fn new(result: QueryResult, mode: Mode) -> Self {
        let numeric = result
            .columns
            .iter()
            .map(|column| column.data_type.as_deref().is_some_and(db::is_numeric_type))
            .collect();
        let columns = result
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                Column::new(index.to_string(), column.name.clone())
                    .width(px(MIN_COLUMN_WIDTH))
                    .min_width(px(MIN_COLUMN_WIDTH))
                    // The library stops a drag at 1200px by default, and a
                    // long value is worth dragging wider than that.
                    .max_width(px(f32::MAX))
                    .resizable(true)
                    .movable(false)
                    // The cell padding is dbdelve's, applied in `render_td` and
                    // `render_th`. Taking the library's as well indents every
                    // value twice and leaves a column's width unknowable here.
                    .p_0()
            })
            .collect();

        let mut grid = Self {
            fetched_in: None,
            rows_id: next_rows_id(),
            replaced: 0,
            column_picker_open: false,
            view: (0..result.columns.len()).collect(),
            pinned: 0,
            columns,
            sizing: vec![Sizing::Fitted { floor: 0. }; result.columns.len()],
            widest: vec![0; result.columns.len()],
            fitted_rows: 0,
            face: None,
            show_types: true,
            advances: Advances::estimated(),
            resized: false,
            sort: Vec::new(),
            sortable: false,
            fetched: Vec::new(),
            result: Arc::new(result),
            numeric,
            active: None,
            laid_out_width: Pixels::ZERO,
            painted_x: Pixels::ZERO,
            pending: Vec::new(),
            editing: None,
            left_row: None,
            closed_input: None,
            send_failure: None,
            sending: None,
            outcome_unknown: false,
            captured: None,
            streamed: None,
            filled: None,
            unconfirmed: false,
            foreign_keys: Vec::new(),
            not_nullable: Vec::new(),
            has_default: Vec::new(),
            choices: Vec::new(),
            booleans: Vec::new(),
            added: Vec::new(),
            marked: std::collections::BTreeSet::new(),
            generated: Vec::new(),
            enums: None,
            tooltips: Vec::new(),
            follow_groups: Vec::new(),
            reference_menus: Vec::new(),
            primary_key: Vec::new(),
            opened: None,
            selected_rows: std::collections::BTreeSet::new(),
            row_selection_anchor: None,
            rows_from_gutter: false,
            cell_picks: Vec::new(),
            cell_cols: std::collections::BTreeSet::new(),
            selected_cols: std::collections::BTreeSet::new(),
            cell_anchor: None,
            column_anchor: None,
            emptied: false,
            table_fills: None,
            pointer_row: None,
            selected_row: None,
            reference_anchor: None,
            mode,
            row_washes: true,
            engine: db::Engine::default(),
            binary_forms: Vec::new(),
            edits_bytes: false,
            takes_imports: false,
            row_deletes: RowDeletes::Not,
            focus: None,
        };
        grid.refit();
        grid
    }

    /// [`Self::with_engine`], and what only the driver says: whether a binary
    /// cell is written back.
    pub fn with_target(mut self, target: db::Target) -> Self {
        self.edits_bytes = target.edits_bytes();
        self.with_engine(target.engine)
    }

    /// Turns the whole-row washes (updated, added, deleted) on or off; see
    /// the field.
    pub fn set_row_washes(&mut self, on: bool) {
        self.row_washes = on;
    }

    #[cfg(test)]
    pub fn row_washes(&self) -> bool {
        self.row_washes
    }

    pub fn with_engine(mut self, engine: db::Engine) -> Self {
        self.engine = engine;
        self.numeric = numeric_columns(engine, &self.result.columns);
        // A restored grid is fitted before it learns its engine, which is
        // what reads its parsed columns' bytes.
        if !self.binary_forms.is_empty() {
            self.refit_from_the_top();
        }
        self
    }

    /// The sort the statement asked the server for, so the headers can say
    /// which columns the rows are ordered by and in which direction, and
    /// whether asking for another one is possible at all.
    pub fn with_sort(mut self, sort: Vec<(usize, bool)>, sortable: bool) -> Self {
        self.sort = sort;
        self.sortable = sortable;
        self
    }

    /// A view's sort in memory, applied to rows that have just arrived. The
    /// keys name columns as `filter::sort_expression` writes them, so each
    /// finds its column in this result by name, and a key whose column is gone
    /// orders nothing. `None` is a view the server sorts, which keeps the
    /// readout `with_sort` gave it.
    pub fn with_client_sort(mut self, keys: Option<&[SortKey]>) -> Self {
        if let Some(keys) = keys {
            let order = crate::filter::sort_columns(self.engine, keys, &self.result.columns);
            self.sort_in_memory(order);
        }
        self
    }

    pub fn sort(&self) -> &[(usize, bool)] {
        &self.sort
    }

    /// A grid read back from a snapshot.
    ///
    /// The edit target and column types come back with it, so it can be
    /// edited -- but only once the user has said the rows are fresh enough to
    /// edit against (see [`ResultGrid::confirm_stale`]). A snapshot written
    /// before those were kept has neither, and stays read-only until a run.
    pub fn restored(stored: &StoredGrid, mode: Mode) -> Self {
        let mut grid = Self::new(
            QueryResult {
                columns: stored
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(index, name)| db::Column {
                        name: name.clone(),
                        data_type: stored.data_types.get(index).cloned().flatten(),
                    })
                    .collect(),
                rows: stored.rows.clone(),
                empty_document_rows: stored.empty_document_rows,
                ambiguous_json: stored.ambiguous_json,
                capped_from: (stored.total_rows > stored.rows.len()).then_some(stored.total_rows),
                stopped: stored.stopped,
                // All or none: a snapshot naming a type this build does not
                // know is read as having none, never as rows out of step.
                cell_types: stored
                    .cell_types
                    .iter()
                    .map(|types| types.iter().map(|name| db::cell_type(name)).collect())
                    .collect::<Option<_>>()
                    .unwrap_or_default(),
                edit: stored.edit.clone(),
                ..QueryResult::default()
            },
            mode,
        );
        // The headers say what the rows are ordered by. `sortable` stays false:
        // whether a header click can do anything is a fact about the statement,
        // and a snapshot is not a statement -- the next run settles it.
        let widths: Vec<ColumnWidth> = stored
            .widths
            .iter()
            .enumerate()
            .map(|(col, &width)| ColumnWidth {
                width: px(width),
                dragged: stored.dragged.get(col) == Some(&true),
            })
            .collect();
        grid.carry_widths(&widths);
        grid.sort = stored.sort.clone();
        grid = grid.with_column_view(&ColumnView {
            hidden: stored.hidden.clone(),
            pinned: stored.pinned.clone(),
            parsed: stored
                .parsed
                .iter()
                .filter_map(|(name, nth, slug)| {
                    Some(((name.clone(), *nth), BinaryForm::from_slug(slug)?))
                })
                .collect(),
        });
        let (rows, columns) = (grid.result.rows.len(), grid.columns.len());
        // A snapshot is capped, so the cell that was active may be past the
        // rows that came back with it -- and that is not a cell.
        grid.active = stored
            .active
            .filter(|(row, col)| *row < rows && *col < columns && grid.position_of(*col).is_some());
        grid.captured = Some(stored.captured);
        grid.unconfirmed = stored.edit.is_some();
        grid
    }

    /// When a restored grid's rows were snapshotted, or `None` for rows a run
    /// put here.
    pub fn captured(&self) -> Option<u64> {
        self.captured
    }

    /// A grid for result set `set` of a run's rows to arrive in.
    pub fn streaming(mut self, set: usize) -> Self {
        self.streamed = Some(set);
        self
    }

    pub fn streamed_set(&self) -> Option<usize> {
        self.streamed
    }

    /// The columns' types, learned while their rows are still arriving. The
    /// rows are kept; what is worked out from the types is worked out again.
    /// Their values are rendered apart, off the frame thread
    /// ([`db::unrendered`]).
    pub fn set_column_types(&mut self, columns: Vec<db::Column>) {
        self.numeric = numeric_columns(self.engine, &columns);
        Arc::make_mut(&mut self.result).columns = columns;
        self.replaced += 1;
        self.refit_from_the_top();
    }

    /// Put values rendered off the frame thread in place, each only where the
    /// cell still holds what was rendered: a sort or a new run in between has
    /// moved or replaced it, and a value written there would be another
    /// row's.
    pub fn apply_rendered(&mut self, mut rendered: Vec<(usize, usize, String, String)>) {
        rendered.sort_by_key(|(row, ..)| *row);
        for cells in rendered.chunk_by(|a, b| a.0 == b.0) {
            let Some(row) = self.result.rows.get(cells[0].0) else {
                continue;
            };
            let edits: Vec<_> = cells
                .iter()
                .filter(|(_, column, was, _)| row.get(*column) == Some(was.as_str()))
                .map(|(_, column, _, now)| (*column, Some(now.as_str())))
                .collect();
            if !edits.is_empty() {
                Arc::make_mut(&mut self.result).rows[cells[0].0].replace(&edits);
                self.replaced += 1;
            }
        }
        self.refit_from_the_top();
    }

    pub fn fill(&mut self, at: Option<std::time::Instant>) {
        self.filled = at;
    }

    pub fn filled(&self) -> Option<std::time::Instant> {
        self.filled
    }

    pub fn append_rows(&mut self, rows: Vec<db::Row>) {
        Arc::make_mut(&mut self.result).rows.extend(rows);
        self.ring_onto_picked_column();
        if self.fitted_rows < FITTED_ROWS {
            self.refit();
        }
    }

    /// The rows streamed in, for the finished result to be built around.
    pub fn take_rows(&mut self) -> Vec<db::Row> {
        self.fetched = Vec::new();
        std::mem::take(&mut Arc::make_mut(&mut self.result).rows)
    }

    /// Whether an edit here has to be confirmed against stale rows first.
    pub fn unconfirmed(&self) -> bool {
        self.unconfirmed
    }

    pub fn confirm_stale(&mut self) {
        self.unconfirmed = false;
    }

    /// How many rows the result behind this grid had. More than the grid holds
    /// when the row limit or a snapshot's cap trimmed it.
    pub fn total_rows(&self) -> usize {
        self.result.total_rows()
    }

    /// What a snapshot of this grid keeps. The tab's own fields -- the
    /// statement, the row limit -- are the caller's to fill in: the grid does
    /// not know which kind of tab it is in.
    ///
    /// `pending` and `editing` are deliberately absent. An unapplied edit is
    /// against rows this session fetched, and a restored grid is not those rows.
    pub fn stored(&self) -> StoredGrid {
        let view = self.column_view();
        StoredGrid {
            empty_document_rows: self.result.empty_document_rows,
            ambiguous_json: self.result.ambiguous_json,
            columns: self
                .result
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            // Capped here rather than in `write_grid`, which would have to
            // clone the whole vector to keep the front of it.
            rows: self
                .result
                .rows
                .iter()
                .take(GRID_ROW_CAP)
                .cloned()
                .collect(),
            // The result's own size, which a restored grid knows and does not
            // hold: recomputing it from the capped rows is what collapsed a
            // 20,000-row snapshot to 5,000 on the next save.
            total_rows: self.total_rows(),
            stopped: self.result.stopped,
            sort: self.sort.clone(),
            order_by: Vec::new(),
            client_sort: None,
            widths: self
                .columns
                .iter()
                .map(|column| f32::from(column.width))
                .collect(),
            dragged: self
                .sizing
                .iter()
                .map(|sizing| *sizing == Sizing::Dragged)
                .collect(),
            hidden: view.hidden,
            pinned: view.pinned,
            parsed: view
                .parsed
                .into_iter()
                .map(|((name, nth), form)| (name, nth, form.slug().to_string()))
                .collect(),
            active: self.active,
            last_query: None,
            queued_slot: None,
            batch_save: None,
            limit: None,
            filter: String::new(),
            // A snapshot that is written back unchanged keeps its own age: it
            // is still the rows it was, and restamping it would make every
            // restart claim the cache was just taken.
            captured: self.captured.unwrap_or_else(captured_at),
            edit: self.result.edit.clone(),
            cell_types: self
                .result
                .cell_types
                .iter()
                .take(GRID_ROW_CAP)
                .map(|types| types.iter().map(|alias| alias.to_string()).collect())
                .collect(),
            data_types: self
                .result
                .columns
                .iter()
                .map(|column| column.data_type.clone())
                .collect(),
            plan: None,
            messages: Vec::new(),
        }
    }

    /// The widths as the table draws them, one per drawn column in drawn
    /// order, which is how a drag reports them: the library resizes its own
    /// copy of the columns, and reports every column's width when one moves.
    fn set_drawn_widths(&mut self, widths: &[gpui::Pixels]) {
        for (&col, width) in self.view.iter().zip(widths) {
            if self.columns[col].width != *width {
                self.columns[col].width = *width;
                self.sizing[col] = Sizing::Dragged;
            }
        }
    }

    /// Widths an earlier grid of the same columns had: a dragged one stays as
    /// it was, and a fitted one is the least it can be fitted to.
    fn carry_widths(&mut self, widths: &[ColumnWidth]) {
        for (col, carried) in widths.iter().enumerate().take(self.columns.len()) {
            let width = f32::from(carried.width).max(MIN_COLUMN_WIDTH);
            self.columns[col].width = px(width);
            self.sizing[col] = match carried.dragged {
                true => Sizing::Dragged,
                false => Sizing::Fitted { floor: width },
            };
        }
        self.refit();
    }

    /// Read the rows not yet fitted to, up to [`FITTED_ROWS`], and widen the
    /// fitted columns to what they now have to show.
    fn refit(&mut self) {
        let rows = self.result.rows.len().min(FITTED_ROWS);
        for row in self.fitted_rows..rows {
            for col in 0..self.columns.len() {
                let shows = match self.shown(row, col) {
                    Some(shown) => crate::selectable::value_chars(&shown),
                    None if self.missing(row, col) => 0,
                    None => NULL_LABEL.len(),
                };
                self.widest[col] = self.widest[col].max(shows);
            }
        }
        self.fitted_rows = self.fitted_rows.max(rows);

        let cap = layout::grid(MAX_FITTED_WIDTH);
        for col in 0..self.columns.len() {
            let Sizing::Fitted { floor } = self.sizing[col] else {
                continue;
            };
            let width = px(fitted_width(
                self.header_width(col),
                self.value_width(col),
                cap,
                floor,
            ));
            if self.columns[col].width != width {
                self.columns[col].width = width;
                self.resized = true;
            }
        }
    }

    /// Read the first rows again for what they show: their types or their
    /// rendering changed what that is. `widest` keeps what it had, so nothing
    /// narrows.
    fn refit_from_the_top(&mut self) {
        self.fitted_rows = 0;
        self.refit();
    }

    /// Everything a header draws across its column, at `advances`: its
    /// padding, the key icon, the name, the type label, and the sort control,
    /// whose room is kept whether or not the column can be sorted so sorting
    /// it moves nothing.
    fn header_width(&self, col: usize) -> f32 {
        let icon = layout::grid(12.) + layout::SPACE_XS;
        let key = match self.primary_key.contains(&col) {
            true => icon,
            false => 0.,
        };
        let data_type = self
            .type_label(col)
            .filter(|_| self.show_types)
            .map_or(0., |data_type| {
                layout::SPACE_XS + self.data_type_width(&data_type.to_uppercase())
            });
        // `data_th`'s own padding, and the room the library keeps on the right
        // of every header for a sort icon of its own.
        let padding = 2. * layout::SPACE_SM
            + 1.
            + f32::from(gpui_component::Size::Medium.table_cell_padding().right);
        padding
            + key
            + self.columns[col].name.chars().count() as f32 * self.advances.name
            + data_type
            + icon
    }

    /// A width carried over was fitted with the type labels' room in it, and
    /// as a floor it would keep that room after they are hidden. Called on the
    /// toggle only: a grid built for a rerun starts out showing types, so its
    /// first draw cannot tell a toggle from a setting that was already off.
    /// Refitted now rather than at the next draw, so a rerun landing on a tab
    /// not drawn since carries the narrow widths.
    pub(crate) fn hide_types(&mut self) {
        self.show_types = false;
        for sizing in &mut self.sizing {
            if let Sizing::Fitted { floor } = sizing {
                *floor = 0.;
            }
        }
        self.refit();
    }

    fn data_type_width(&self, label: &str) -> f32 {
        label.chars().count() as f32 * self.advances.data_type
    }

    /// The widest value fitted to so far, with the cell's padding and border
    /// and whichever arrows the column's cells carry.
    fn value_width(&self, col: usize) -> f32 {
        let follow = match self.follows_a_key(col) {
            true => layout::grid(gpui_component::Size::Medium.table_row_height().into()),
            false => 0.,
        };
        let references = match self.reference_menu(col) {
            Some(_) => Control::Inline.height(),
            None => 0.,
        };
        2. * layout::SPACE_SM
            + 2.
            + self.widest[col] as f32 * self.advances.value
            + follow
            + references
    }

    /// Where a column is drawn, counting from the first after the gutter, or
    /// `None` while it is hidden.
    fn position_of(&self, col: usize) -> Option<usize> {
        self.view.iter().position(|&shown| shown == col)
    }

    /// The column drawn at a position, counting from the first after the gutter.
    fn column_at(&self, position: usize) -> Option<usize> {
        self.view.get(position).copied()
    }

    /// The library's column index for a column: its position, past the gutter.
    pub(crate) fn table_col(&self, col: usize) -> Option<usize> {
        self.position_of(col).map(|position| position + GUTTER)
    }

    /// The cell a step lands on from the ring, across the columns as drawn so a
    /// column step goes to the one on screen beside it, not the next fetched.
    fn step_from_active(&self, step: &Step, rows: usize) -> Option<(usize, usize)> {
        self.active
            .and_then(|(row, col)| Some((row, self.position_of(col)?)))
            .and_then(|from| step_target(from, step, rows, self.view.len()))
            .and_then(|(row, position)| Some((row, self.column_at(position)?)))
    }

    /// Take a column out of the drawn ones. The last one stays: a grid with
    /// rows and no columns reads as a broken grid, not a choice.
    pub fn hide_column(&mut self, col: usize) {
        let Some(position) = self.position_of(col) else {
            return;
        };
        if self.view.len() == 1 {
            return;
        }
        self.view.remove(position);
        if position < self.pinned {
            self.pinned -= 1;
        }
        self.leave_hidden_columns(|active| active == col);
    }

    fn leave_hidden_columns(&mut self, hidden: impl Fn(usize) -> bool) {
        // The ring on a hidden column would act on a cell nobody can see, and
        // an input there would keep the keyboard for a cell nobody can see.
        if self.active.is_some_and(|(_, active)| hidden(active)) {
            self.active = None;
        }
        if self
            .editing
            .as_ref()
            .is_some_and(|editing| hidden(editing.col))
        {
            self.editing = None;
        }
    }

    /// Where the library's column selection belongs once the columns are laid
    /// out again: on the ring's column at its new position, or nowhere when
    /// the ring went with a hidden column. The library keeps that selection as
    /// a drawn position, so left alone it stays on whatever column moved in.
    fn ring_table_col(&self) -> Option<usize> {
        self.table_col(self.active?.1)
    }

    /// Put a hidden column back where it sits among the columns as fetched.
    pub fn show_column(&mut self, col: usize) {
        if col >= self.columns.len() || self.position_of(col).is_some() {
            return;
        }
        let at = self.view[self.pinned..]
            .iter()
            .position(|&shown| shown > col)
            .map_or(self.view.len(), |offset| self.pinned + offset);
        self.view.insert(at, col);
    }

    /// Hide Column drops the ring and any open input on that column. Refuse
    /// Choose Columns while a cell is being edited, a draft is waiting, or a
    /// Row send is out, so the picker cannot hide the cell those still name.
    pub(crate) fn can_choose_columns(&self) -> bool {
        !self.input_open() && !self.has_pending() && self.sending_row().is_none()
    }

    pub(crate) fn toggle_picker_column(&mut self, index: usize) {
        // An edit can start after the picker opened.
        if !self.can_choose_columns() {
            return;
        }
        if self.position_of(index).is_some() {
            self.hide_column(index);
        } else {
            self.show_column(index);
        }
    }

    /// Replace the visible set in one pass, preserving the order of any
    /// matching pinned columns and restoring the rest in fetched order.
    pub(crate) fn show_only_columns(&mut self, indices: &[usize]) {
        if !self.can_choose_columns() {
            return;
        }
        let mut wanted = vec![false; self.columns.len()];
        for &index in indices {
            if let Some(slot) = wanted.get_mut(index) {
                *slot = true;
            }
        }
        if !wanted.contains(&true) {
            return;
        }
        self.leave_hidden_columns(|col| !wanted[col]);
        self.view.truncate(self.pinned);
        self.view.retain(|&col| std::mem::take(&mut wanted[col]));
        self.pinned = self.view.len();
        self.view.extend(
            wanted
                .into_iter()
                .enumerate()
                .filter_map(|(i, show)| show.then_some(i)),
        );
    }

    pub fn show_all_columns(&mut self) {
        let pinned: Vec<usize> = self.view[..self.pinned].to_vec();
        self.view = pinned
            .iter()
            .copied()
            .chain((0..self.columns.len()).filter(|col| !pinned.contains(col)))
            .collect();
    }

    /// How wide a row's cells run: the gutter and the columns drawn.
    pub(crate) fn content_width(&self) -> f32 {
        self.gutter_width()
            + self
                .view
                .iter()
                .map(|&col| f32::from(self.columns[col].width))
                .sum::<f32>()
    }

    pub(crate) fn visible_columns(&self) -> Vec<bool> {
        let mut visible = vec![false; self.columns.len()];
        for &index in &self.view {
            visible[index] = true;
        }
        visible
    }

    pub fn hidden_columns(&self) -> usize {
        self.columns.len() - self.view.len()
    }

    pub fn is_pinned(&self, col: usize) -> bool {
        self.position_of(col)
            .is_some_and(|position| position < self.pinned)
    }

    /// Pin a column to the left edge, after the ones pinned before it, or let
    /// a pinned one go back to its place among the rest.
    pub fn toggle_pinned(&mut self, col: usize) {
        let Some(position) = self.position_of(col) else {
            return;
        };
        self.view.remove(position);
        if position < self.pinned {
            self.pinned -= 1;
            let at = self.view[self.pinned..]
                .iter()
                .position(|&shown| shown > col)
                .map_or(self.view.len(), |offset| self.pinned + offset);
            self.view.insert(at, col);
        } else {
            self.view.insert(self.pinned, col);
            self.pinned += 1;
        }
    }

    /// A column's name, and how many before it share that name.
    fn column_key(&self, col: usize) -> ColumnKey {
        let name = &self.result.columns[col].name;
        let earlier = self.result.columns[..col]
            .iter()
            .filter(|c| c.name == *name)
            .count();
        (name.clone(), earlier)
    }

    fn column_keyed(&self, (name, nth): &ColumnKey) -> Option<usize> {
        self.result
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name == *name)
            .nth(*nth)
            .map(|(col, _)| col)
    }

    fn hide_columns(&mut self, hidden: &[ColumnKey]) {
        // As in column_view, avoid an index for just a few keys.
        if hidden.len() <= 32 {
            for key in hidden {
                if let Some(col) = self.column_keyed(key) {
                    self.hide_column(col);
                }
            }
            return;
        }

        // Names repeat in joins. Resolve occurrences in fetch order, then
        // compact the drawn columns once, without disturbing the pins.
        let mut positions =
            std::collections::HashMap::<_, Vec<usize>>::with_capacity(self.result.columns.len());
        for (col, column) in self.result.columns.iter().enumerate() {
            positions.entry(column.name.as_str()).or_default().push(col);
        }
        let mut visible = vec![false; self.result.columns.len()];
        for &col in &self.view {
            visible[col] = true;
        }
        // The new result may have lost every column we used to show.
        // Keep the same last survivor as successive hide_column calls.
        let mut left = self.view.len();
        for (name, nth) in hidden {
            if left <= 1 {
                break;
            }
            if let Some(&col) = positions.get(name.as_str()).and_then(|cols| cols.get(*nth))
                && visible[col]
            {
                visible[col] = false;
                left -= 1;
            }
        }
        self.pinned = self.view[..self.pinned]
            .iter()
            .filter(|&&col| visible[col])
            .count();
        self.view.retain(|&col| visible[col]);
        self.leave_hidden_columns(|col| visible.get(col) == Some(&false));
    }

    /// What a later result keeps of this one's hidden, pinned and parsed
    /// columns, by name, so a refresh or the next page does not undo them.
    pub fn column_view(&self) -> ColumnView {
        // For a few keys, scanning prefixes is cheaper than indexing every
        // name. For many keys, count duplicate names once in fetch order.
        let keys = self.hidden_columns() + self.pinned + self.binary_forms.len();
        let occurrences = (keys > 32).then(|| {
            let mut counts = std::collections::HashMap::new();
            self.result
                .columns
                .iter()
                .map(|column| {
                    let count = counts.entry(column.name.as_str()).or_insert(0);
                    let earlier = *count;
                    *count += 1;
                    earlier
                })
                .collect::<Vec<_>>()
        });
        let key = |col: usize| match &occurrences {
            Some(earlier) => (self.result.columns[col].name.clone(), earlier[col]),
            None => self.column_key(col),
        };
        // Pins can put the view out of order. Mark it once instead of
        // searching it for every column on the frame thread.
        let mut hidden = Vec::with_capacity(self.hidden_columns());
        if self.hidden_columns() != 0 {
            let mut visible = vec![false; self.columns.len()];
            for &col in &self.view {
                visible[col] = true;
            }
            for (col, shown) in visible.into_iter().enumerate() {
                if !shown {
                    hidden.push(key(col));
                }
            }
        }
        ColumnView {
            hidden,
            pinned: self.view[..self.pinned]
                .iter()
                .map(|&col| key(col))
                .collect(),
            parsed: self
                .binary_forms
                .iter()
                .map(|&(col, form)| (key(col), form))
                .collect(),
        }
    }

    /// Hide, pin and parse this result's columns as an earlier one had them,
    /// by name. A column the earlier result did not have -- one just added to
    /// the `SELECT` -- is drawn, and a name no longer here is let go.
    pub fn with_column_view(mut self, view: &ColumnView) -> Self {
        for key in &view.pinned {
            if let Some(col) = self.column_keyed(key)
                && !self.is_pinned(col)
            {
                self.toggle_pinned(col);
            }
        }
        self.hide_columns(&view.hidden);
        self.binary_forms = view
            .parsed
            .iter()
            .filter_map(|(key, form)| Some((self.column_keyed(key)?, *form)))
            .collect();
        if !self.binary_forms.is_empty() {
            self.refit_from_the_top();
        }
        self
    }

    pub fn columns(&self) -> &[crate::db::Column] {
        &self.result.columns
    }

    /// The grid column that shows the relation's column `name`, as Structure
    /// lists it. The source column comes first: a `SELECT body AS note` shows
    /// `note`, but Structure says `body`. The header is the fallback, for a
    /// result with no edit target behind it.
    pub fn column_named(&self, name: &str) -> Option<usize> {
        self.result
            .edit
            .as_ref()
            .and_then(|edit| {
                edit.columns
                    .iter()
                    .position(|source| source.as_deref() == Some(name))
            })
            .or_else(|| {
                self.result
                    .columns
                    .iter()
                    .position(|column| column.name == name)
            })
    }

    pub fn layout(&self) -> (Vec<String>, Vec<ColumnWidth>) {
        (
            self.result
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            self.columns
                .iter()
                .zip(&self.sizing)
                .map(|(column, sizing)| ColumnWidth {
                    width: column.width,
                    dragged: *sizing == Sizing::Dragged,
                })
                .collect(),
        )
    }

    pub fn with_layout(mut self, names: &[String], widths: &[ColumnWidth]) -> Self {
        let same = self.result.columns.len() == names.len()
            && self
                .result
                .columns
                .iter()
                .zip(names)
                .all(|(column, name)| column.name == *name);
        if same {
            self.carry_widths(widths);
        }
        self
    }

    /// Record which of this result's columns carry a foreign key, given the
    /// column names the relation's structure says do.
    ///
    /// ponytail: matched by name, not by position. A preview is `SELECT *` of
    /// one relation, so its column names are the relation's; an aliased or
    /// computed projection therefore matches nothing and offers no arrow. That
    /// is the right failure — an arrow placed by position would filter the
    /// referenced relation by a value from some other column.
    pub fn mark_foreign_keys(&mut self, columns: &[String]) {
        self.foreign_keys = self.columns_named(columns);
        self.follow_groups = self
            .foreign_keys
            .iter()
            .map(|col| SharedString::from(format!("follow-key-{col}")))
            .collect();
        self.refit();
    }

    /// Record which of this result's columns other relations point at, given
    /// the references from the structure and the schema the relation lives in.
    /// Matched by name for the reason [`ResultGrid::mark_foreign_keys`] is. A
    /// reference is labelled `table.column`, with the schema in front when it is
    /// not this relation's own.
    pub fn mark_references(&mut self, references: &[db::Reference], schema: &str) {
        self.reference_menus = self
            .result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(col, column)| {
                let menu: Vec<(usize, SharedString)> = references
                    .iter()
                    .enumerate()
                    .filter(|(_, reference)| reference.referenced_column == column.name)
                    .map(|(index, reference)| {
                        let label = match reference.schema == schema {
                            true => format!("{}.{}", reference.table, reference.column),
                            false => format!(
                                "{}.{}.{}",
                                reference.schema, reference.table, reference.column
                            ),
                        };
                        (index, SharedString::from(label))
                    })
                    .collect();
                (!menu.is_empty()).then(|| (col, Rc::new(menu)))
            })
            .collect();
        self.refit();
    }

    /// Wide enough for the last row's number and no wider, padded the same on
    /// both sides.
    fn gutter_width(&self) -> f32 {
        let digits = self.rows_total().max(1).to_string().len() as f32;
        layout::grid(digits * DIGIT_WIDTH) + 2.0 * layout::SPACE_SM
    }

    /// Cells and the gutter share one anchor, so Shift can be pressed after
    /// the first click and a range can be extended from either surface.
    fn click_row(&mut self, row: usize, shift: bool, toggle: bool) {
        self.rows_from_gutter = false;
        self.clear_cell_selection();
        if shift {
            let anchor = *self.row_selection_anchor.get_or_insert(row);
            let (start, end) = (anchor.min(row), anchor.max(row));
            if !toggle {
                self.selected_rows.clear();
            }
            self.selected_rows.extend(start..=end);
            return;
        }
        if toggle {
            if !self.selected_rows.remove(&row) {
                self.selected_rows.insert(row);
            }
            self.row_selection_anchor = Some(row);
            self.emptied = self.selected_rows.is_empty();
            return;
        }
        self.selected_rows.clear();
        self.selected_rows.insert(row);
        self.row_selection_anchor = Some(row);
    }

    /// A click on a cell. A plain click picks the cell alone; `toggle` (cmd,
    /// Ctrl elsewhere) adds or removes it; `shift` picks the rectangle from the
    /// anchor to it, added to what is picked when `toggle` is held too. The
    /// rows the cells are in become the row selection, so a row action acts
    /// on the rows the user sees picked.
    ///
    /// A toggle on a painted cell takes it out, never adds it, and a cell
    /// still covered where a picked row meets a picked column takes its row
    /// out with it ([`Self::unpick`]). Picked whole columns are dropped first,
    /// so under them a toggle starts a cell pick from the ring instead. Rows the gutter picked stay
    /// rows: a modified click there toggles or extends them, as it did
    /// before cells could be picked.
    ///
    /// Moves the ring itself, after reading it: a modified click with nothing
    /// picked starts from the cell the ring is on, so it adds to what the
    /// user already had rather than starting over.
    fn click_cell(&mut self, row: usize, col: usize, shift: bool, toggle: bool) {
        // Not once the gutter took its last row out: a cmd-click then starts
        // picking cells, as it would with nothing picked.
        if (shift || toggle) && self.rows_from_gutter && !self.selected_rows.is_empty() {
            self.set_active(row, col);
            self.click_row(row, shift, toggle);
            self.rows_from_gutter = true;
            return;
        }
        self.selected_cols.clear();
        self.column_anchor = None;
        if !toggle || self.cell_picks.is_empty() {
            self.cell_picks.clear();
            self.cell_cols.clear();
            self.selected_rows.clear();
            if shift || toggle {
                self.cell_anchor = self.cell_anchor.or(self.active);
            }
            // Not a ring a toggle emptied: it is on the cell the user took out.
            if toggle
                && !self.emptied
                && let Some((row, col)) = self.active
            {
                self.pick(row..=row, vec![col]);
            }
        }
        let ring = self.active;
        let mut removed = false;
        if shift {
            let (from_row, from_col) = *self.cell_anchor.get_or_insert((row, col));
            let cols = self.view_span(from_col, col);
            self.pick(from_row.min(row)..=from_row.max(row), cols);
        } else {
            removed = toggle && self.covers(row, col);
            match removed {
                true => self.unpick(row, col),
                false => self.pick(row..=row, vec![col]),
            }
            self.cell_anchor = Some((row, col));
        }
        self.rows_from_gutter = false;
        self.row_selection_anchor = self.cell_anchor.map(|(row, _)| row);
        if !removed {
            self.set_active(row, col);
            return;
        }
        // The ring stays on a cell still picked, or goes to the nearest one,
        // so a copy of one cell is a copy of what is shown picked.
        match ring
            .filter(|&(row, col)| self.covers(row, col))
            .or_else(|| self.nearest_picked(ring.unwrap_or((row, col))))
        {
            Some((row, col)) => self.set_active(row, col),
            None => self.emptied = true,
        }
    }

    fn pick(&mut self, rows: std::ops::RangeInclusive<usize>, cols: Vec<usize>) {
        self.selected_rows.extend(rows.clone());
        self.cell_cols.extend(cols.iter().copied());
        self.cell_picks.push(CellPick { rows, cols });
    }

    /// Uncovers the cell at `row`, `col`: every pick holding it loses it, a
    /// pick of one row the column and a taller one the row. Where the cell
    /// is still covered after that, by a row of one pick crossing a column of
    /// another, every pick holding its row loses the row instead, or the
    /// toggle would change nothing the user can see.
    fn unpick(&mut self, row: usize, col: usize) {
        let picks = self.cell_picks.clone();
        self.take_out(row, Some(col));
        if self.covers(row, col) {
            self.cell_picks = picks;
            self.take_out(row, None);
        }
    }

    /// Takes `row` out of every pick holding it, or with `col`, the one cell
    /// out of every pick holding that.
    fn take_out(&mut self, row: usize, col: Option<usize>) {
        for pick in std::mem::take(&mut self.cell_picks) {
            if !(pick.rows.contains(&row) && col.is_none_or(|col| pick.cols.contains(&col))) {
                self.cell_picks.push(pick);
                continue;
            }
            let (top, bottom) = (*pick.rows.start(), *pick.rows.end());
            if let Some(col) = col
                && top == bottom
            {
                let cols: Vec<usize> = pick.cols.into_iter().filter(|&c| c != col).collect();
                if !cols.is_empty() {
                    self.cell_picks.push(CellPick { cols, ..pick });
                }
                continue;
            }
            if top < row {
                self.cell_picks.push(CellPick {
                    rows: top..=row - 1,
                    cols: pick.cols.clone(),
                });
            }
            if row < bottom {
                self.cell_picks.push(CellPick {
                    rows: row + 1..=bottom,
                    cols: pick.cols,
                });
            }
        }
        match self.cell_picks.iter().any(|pick| pick.rows.contains(&row)) {
            true => self.selected_rows.insert(row),
            false => self.selected_rows.remove(&row),
        };
        self.cell_cols = self
            .cell_picks
            .iter()
            .flat_map(|pick| pick.cols.iter().copied())
            .collect();
    }

    /// The drawn cell still picked nearest `row`, `col`: in its column, else in
    /// its row, else the first.
    fn nearest_picked(&self, (row, col): (usize, usize)) -> Option<(usize, usize)> {
        if self.cell_cols.contains(&col) && self.position_of(col).is_some() {
            let above = self.selected_rows.range(..row).next_back();
            let below = self.selected_rows.range(row..).next();
            let nearest = match (above, below) {
                (Some(&above), Some(&below)) => match row - above <= below - row {
                    true => above,
                    false => below,
                },
                (above, below) => *above.or(below)?,
            };
            return Some((nearest, col));
        }
        let mut drawn = self
            .view
            .iter()
            .enumerate()
            .filter(|(_, col)| self.cell_cols.contains(col));
        if self.selected_rows.contains(&row) {
            let at = self.position_of(col).unwrap_or(0);
            let (_, &col) = drawn.min_by_key(|(position, _)| position.abs_diff(at))?;
            return Some((row, col));
        }
        let (_, &col) = drawn.next()?;
        Some((*self.selected_rows.first()?, col))
    }

    /// A cmd-click (Ctrl elsewhere) or shift-click on a column's header, the
    /// way [`Self::click_cell`] picks cells. A plain header click sorts, so it
    /// never comes here. Picking a column picks no row: the copy covers every
    /// row, and a row action still acts on the ring's.
    fn click_column(&mut self, col: usize, shift: bool, toggle: bool) {
        self.selected_rows.clear();
        self.row_selection_anchor = None;
        self.rows_from_gutter = false;
        self.cell_picks.clear();
        self.cell_cols.clear();
        self.cell_anchor = None;
        if shift {
            let from = *self
                .column_anchor
                .get_or_insert(self.active.map_or(col, |(_, col)| col));
            if !toggle {
                self.selected_cols.clear();
            }
            self.selected_cols.extend(self.view_span(from, col));
        } else {
            if !self.selected_cols.remove(&col) {
                self.selected_cols.insert(col);
            }
            self.column_anchor = Some(col);
        }
        // A column picked again on a result with no rows yet leaves the ring
        // where it is, so the marker cannot wait for the ring to move.
        self.emptied = self.selected_cols.is_empty();
        if self.emptied {
            return;
        }
        // Onto the column, as a sorting header click moves it: the copies the
        // palette offers are asked of the ring, which a sort in memory drops.
        if self.rows_total() > 0 {
            self.set_active(self.active.map_or(0, |(row, _)| row), col);
        }
    }

    /// A column picked before any row came had no cell for the ring, which
    /// the palette's copies are asked of: once rows are here, the ring lands
    /// on it as a header click would have put it.
    fn ring_onto_picked_column(&mut self) {
        if self.active.is_none()
            && !self.emptied
            && self.rows_total() > 0
            && let Some(col) = self
                .column_anchor
                .filter(|col| self.selected_cols.contains(col))
                .into_iter()
                .chain(self.selected_cols.iter().copied())
                .find(|&col| self.position_of(col).is_some())
        {
            self.set_active(0, col);
        }
    }

    /// The shown columns from `from` to `to` in the order they are drawn, or
    /// `to` alone when `from` is hidden now.
    fn view_span(&self, from: usize, to: usize) -> Vec<usize> {
        match (self.position_of(from), self.position_of(to)) {
            (Some(a), Some(b)) => self.view[a.min(b)..=a.max(b)].to_vec(),
            _ => vec![to],
        }
    }

    /// Whether the user picked cells or columns rather than rows: a copy then
    /// cuts to them ([`Self::covered`]) and they are painted one by one. One
    /// cell is the ring's, which is a row selection as it always was.
    fn picks_cells(&self) -> bool {
        self.picks_columns()
            || (!self.cell_picks.is_empty()
                && (self.selected_rows.len() > 1 || self.cell_cols.len() > 1))
    }

    /// Whether a whole column is picked, which covers every row fetched so far
    /// rather than rows the user chose.
    pub(crate) fn picks_columns(&self) -> bool {
        !self.selected_cols.is_empty()
    }

    /// Whether a cell is in what a copy takes ([`Self::covered`]), so what is
    /// painted picked is exactly what is copied: a cell nobody clicked is
    /// covered where a picked cell's row meets another picked cell's column.
    fn cell_picked(&self, row: usize, col: usize) -> bool {
        self.picks_cells() && self.covers(row, col)
    }

    /// [`Self::cell_picked`] for one cell picked too.
    fn covers(&self, row: usize, col: usize) -> bool {
        self.selected_cols.contains(&col)
            || (self.cell_cols.contains(&col) && self.selected_rows.contains(&row))
    }

    /// The rows and the columns a cell or column selection covers, each in
    /// the order the grid shows them: every row holding a picked cell, or
    /// every row once a whole column is picked, under every shown column that
    /// holds a picked cell. A copy takes the values where they cross, so two
    /// cells in different rows and columns copy two rows of two fields.
    /// `None` where the selection is whole rows. An added row is left out,
    /// being no row of the result.
    pub fn covered(&self) -> Option<(Vec<usize>, Vec<usize>)> {
        if !self.picks_cells() {
            return None;
        }
        let rows = match self.selected_cols.is_empty() {
            true => self
                .selected_rows
                .range(..self.fetched_rows())
                .copied()
                .collect(),
            false => (0..self.fetched_rows()).collect(),
        };
        let cols = self
            .view
            .iter()
            .copied()
            .filter(|col| self.selected_cols.contains(col) || self.cell_cols.contains(col))
            .collect();
        Some((rows, cols))
    }

    /// A shift-click on row `row`'s gutter, for a test that picks several rows.
    #[cfg(test)]
    pub(crate) fn extend_row_selection(&mut self, row: usize) {
        self.click_row(row, true, false);
    }

    /// A cmd-click on row `row`'s gutter, which leaves the ring where it was.
    #[cfg(test)]
    pub(crate) fn toggle_row_selection(&mut self, row: usize) {
        self.click_row(row, false, true);
    }

    /// What a right click does to the selection: a row already in it is left
    /// untouched, so the menu acts on the selection the user made; a row
    /// outside it becomes the whole selection, the way a plain left click
    /// would -- so "Copy Row(s) As" never copies a selection the click
    /// landed nowhere near.
    fn right_click_cell(&mut self, row: usize, col: usize) {
        let kept = match self.picks_cells() {
            true => self.cell_picked(row, col),
            false => self.selected_rows.contains(&row),
        };
        if !kept {
            self.click_cell(row, col, false, false);
        }
    }

    /// What the user has picked out, to be carried onto the finished result
    /// of the rows it was picked from.
    pub fn selection(&self) -> GridSelection {
        GridSelection {
            active: self.active,
            rows: self.selected_rows.clone(),
            anchor: self.row_selection_anchor,
            from_gutter: self.rows_from_gutter,
            row: self.selected_row,
            cells: self.cell_picks.clone(),
            columns: self.selected_cols.clone(),
            cell_anchor: self.cell_anchor,
            column_anchor: self.column_anchor,
            emptied: self.emptied,
        }
    }

    /// Take `selection` back if every row and cell it names is still here:
    /// `false`, with nothing taken, otherwise or when it picks nothing.
    pub fn select(&mut self, selection: GridSelection) -> bool {
        let (rows, columns) = (self.result.rows.len(), self.columns.len());
        // A ring on a column hidden since it was picked would act unseen.
        let fits = selection.active.is_none_or(|(row, col)| {
            row < rows && col < columns && self.position_of(col).is_some()
        }) && selection.rows.iter().all(|row| *row < rows)
            && selection.anchor.is_none_or(|row| row < rows)
            && selection.row.is_none_or(|row| row < rows)
            && selection
                .cells
                .iter()
                .all(|pick| *pick.rows.end() < rows && pick.cols.iter().all(|&col| col < columns))
            && selection
                .cell_anchor
                .is_none_or(|(row, col)| row < rows && col < columns)
            && selection
                .columns
                .iter()
                .chain(&selection.column_anchor)
                .all(|&col| col < columns);
        if !fits
            || (selection.active.is_none()
                && selection.rows.is_empty()
                && selection.columns.is_empty())
        {
            return false;
        }
        self.active = selection.active;
        self.selected_rows = selection.rows;
        self.row_selection_anchor = selection.anchor;
        self.rows_from_gutter = selection.from_gutter;
        self.selected_row = selection.row;
        self.cell_cols = selection
            .cells
            .iter()
            .flat_map(|pick| pick.cols.iter().copied())
            .collect();
        self.cell_picks = selection.cells;
        self.selected_cols = selection.columns;
        self.cell_anchor = selection.cell_anchor;
        self.column_anchor = selection.column_anchor;
        self.emptied = selection.emptied;
        self.ring_onto_picked_column();
        true
    }

    /// Drops the rows, cells and columns picked: each names a position.
    pub fn clear_row_selection(&mut self) {
        self.selected_rows.clear();
        self.row_selection_anchor = None;
        self.rows_from_gutter = false;
        self.emptied = false;
        self.clear_cell_selection();
    }

    fn clear_cell_selection(&mut self) {
        self.cell_picks.clear();
        self.cell_cols.clear();
        self.selected_cols.clear();
        self.cell_anchor = None;
        self.column_anchor = None;
    }

    pub fn mark_takes_imports(&mut self, takes: bool) {
        self.takes_imports = takes;
    }

    pub fn takes_imports(&self) -> bool {
        self.takes_imports
    }

    pub fn set_row_deletes(&mut self, deletes: RowDeletes) {
        self.row_deletes = deletes;
    }

    /// The row menu's Delete entry for the rows picked, or `None` where Delete
    /// row is not offered: rows written back nowhere, a surface that takes no
    /// delete, or several rows picked where only one is deleted at a time. A
    /// Draft view's counts the fetched rows it marks or unmarks; the added rows
    /// picked with them are removed, and named only when they are all it does.
    pub fn delete_label(&self) -> Option<String> {
        self.result.edit.as_ref()?;
        Some(match self.row_deletes {
            RowDeletes::Not => return None,
            RowDeletes::One | RowDeletes::Selected => {
                match (self.row_deletes, self.selected_row_indices().len()) {
                    (_, 0) | (RowDeletes::One, 2..) => return None,
                    (_, 1) => crate::i18n::t("result_grid.delete_row").into(),
                    (_, n) => crate::i18n::tf("result_grid.delete_rows", &[("n", &(n))]),
                }
            }
            RowDeletes::Marks => {
                let picked = self.selected_draft_rows();
                let (fetched, added): (Vec<usize>, Vec<usize>) = picked
                    .into_iter()
                    .partition(|&row| row < self.fetched_rows());
                match (fetched.len(), added.len()) {
                    (0, 0) => return None,
                    (0, 1) => crate::i18n::t("result_grid.remove_added_row").into(),
                    (0, n) => crate::i18n::tf("result_grid.remove_added_rows", &[("n", &n)]),
                    (1, _) if self.all_marked(&fetched) => {
                        crate::i18n::t("result_grid.unmark_row_for_deletion").into()
                    }
                    (n, _) if self.all_marked(&fetched) => {
                        crate::i18n::tf("result_grid.unmark_rows_for_deletion", &[("n", &n)])
                    }
                    (1, _) => crate::i18n::t("result_grid.mark_row_for_deletion").into(),
                    (n, _) => crate::i18n::tf("result_grid.mark_rows_for_deletion", &[("n", &n)]),
                }
            }
        })
    }

    pub fn mark_primary_key(&mut self, columns: &[String]) {
        self.primary_key = self.columns_named(columns);
        self.refit();
    }

    /// Record which column names what a row opens, by name for the reason
    /// [`ResultGrid::mark_foreign_keys`] is. Its cells carry the follow arrow
    /// once it is marked as a key too; this is what lets the rest of the row
    /// open it, from the cell menu and by a double-click on a cell that cannot
    /// be edited.
    pub fn mark_opened(&mut self, column: Option<&str>) {
        self.opened = column.and_then(|name| {
            self.result
                .columns
                .iter()
                .position(|column| column.name == name)
        });
    }

    fn key_icon(&self, col: usize, color: Srgb) -> Option<impl IntoElement> {
        self.primary_key.contains(&col).then(|| {
            icon(icon::PRIMARY_KEY)
                .size(px(layout::grid(12.)))
                .flex_shrink_0()
                .text_color(color)
        })
    }

    /// Where the arrow just pressed sits, once: `None` is the keyboard asking.
    pub fn take_reference_anchor(&mut self) -> Option<Point<Pixels>> {
        self.reference_anchor.take()
    }

    /// Whether the cell has relations pointing at its value: a key, and not a
    /// NULL, which nothing references. Where the arrow is drawn.
    pub fn is_referenced(&self, row: usize, col: usize) -> bool {
        self.cell(row, col).is_some() && self.reference_menu(col).is_some()
    }

    /// The relations pointing at this column, as an index into the structure's
    /// `referenced_by` and the label to show for each.
    pub fn reference_choices(&self, col: usize) -> Vec<(usize, SharedString)> {
        self.reference_menu(col)
            .map(|menu| menu.as_ref().clone())
            .unwrap_or_default()
    }

    fn reference_menu(&self, col: usize) -> Option<&ReferenceMenu> {
        self.reference_menus
            .iter()
            .find(|(column, _)| *column == col)
            .map(|(_, menu)| menu)
    }

    /// Record which of this result's columns the server declared `NOT NULL`
    /// and which it gave a default, so the cell menu can drop an entry that
    /// would only ever be refused.
    ///
    /// Matched by name for the reason [`ResultGrid::mark_foreign_keys`] is, and
    /// degrading the same way: a column in neither list is one nothing has been
    /// said about, and every entry is offered there rather than none.
    ///
    /// The lists are the caller's, not read off a structure here, because
    /// `has_default` is not purely a fact about the column — see
    /// `Workspace::mark_columns`.
    pub fn mark_columns(&mut self, not_nullable: &[String], has_default: &[String]) {
        self.not_nullable = self.columns_named(not_nullable);
        self.has_default = self.columns_named(has_default);
    }

    /// Tell the grid which columns the server fills itself on an insert
    /// (`Engine::generates`), by name for the reason `mark_columns` is: an
    /// added row takes no value in them. A `GENERATED BY DEFAULT` identity is
    /// not among them, so the user can type that one.
    pub fn mark_generated(&mut self, generated: &[String]) {
        self.generated = self.columns_named(generated);
    }

    /// Tell the grid the values each enum column takes, by name for the
    /// reason `mark_columns` is.
    pub fn mark_choices(&mut self, choices: &[(String, Vec<String>)]) {
        self.choices = self
            .result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(index, column)| {
                let (_, values) = choices.iter().find(|(name, _)| *name == column.name)?;
                Some((
                    index,
                    values.iter().cloned().map(SharedString::from).collect(),
                ))
            })
            .collect();
    }

    /// Tell the grid which columns the relation declares as booleans, by name
    /// for the reason `mark_columns` is.
    pub fn mark_booleans(&mut self, columns: &[db::ColumnDefinition]) {
        self.booleans = self
            .result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(index, column)| {
                let defined = columns.iter().find(|defined| defined.name == column.name)?;
                Some((index, self.engine.boolean_values(&defined.data_type)?))
            })
            .collect();
    }

    /// The list an input on a cell of `col` offers, opened on `seed`: the
    /// column's values, and `NULL` and `DEFAULT` where the cell's own menu
    /// offers them. `None` for a column that is neither an enum nor a boolean.
    pub fn choices_for(&self, col: usize, seed: SharedString) -> Option<Choices> {
        let (null, default) = (self.offers_null(col), self.offers_default(col));
        if let Some((_, values)) = self.choices.iter().find(|(index, _)| *index == col) {
            return Choices::new(values, null, default, seed);
        }
        let marked = self.booleans.iter().find(|(index, _)| *index == col);
        let values = marked.map(|(_, values)| *values).or_else(|| {
            let data_type = self.result.columns.get(col)?.data_type.as_deref()?;
            self.engine.boolean_values(data_type)
        })?;
        Choices::boolean(values, null, default, seed)
    }

    /// What the card under an input on this cell picks: a date, a time or
    /// both. `None` for a cell of any other type.
    pub fn temporal(&self, row: usize, col: usize) -> Option<db::Temporal> {
        self.cell_type(row, col)
            .and_then(|data_type| self.engine.temporal(data_type))
            .or_else(|| {
                self.column_type(col)
                    .and_then(|ty| self.engine.temporal(ty))
            })
    }

    /// What the text editor opens this cell as, as far as its type says.
    /// `None` for a cell of any other type, and for one with a list of values.
    pub fn text_kind(&self, row: usize, col: usize) -> Option<db::TextKind> {
        let listed = self.choices.iter().any(|(index, _)| *index == col);
        if listed || self.holds_binary(row, col) {
            return None;
        }
        // A JSON column can hold ordinary text and a NULL carries no editor type.
        self.column_type(col)
            .and_then(|ty| self.engine.text_kind(ty))
            .or_else(|| {
                self.cell_type(row, col)
                    .and_then(|ty| self.engine.text_kind(ty))
            })
    }

    /// What the input open on this cell holds, and what it opened with.
    pub(crate) fn input_text(
        &self,
        row: usize,
        col: usize,
        cx: &App,
    ) -> Option<(SharedString, SharedString)> {
        let editing = self.editing.as_ref()?;
        let open = editing.input.as_ref()?;
        ((editing.row, editing.col) == (row, col)).then(|| (open.text(cx), open.seed.clone()))
    }

    /// Put `text` in the input open on this cell, where one is.
    pub(crate) fn refill_input(
        &self,
        cell: (usize, usize),
        text: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(editing) = &self.editing
            && (editing.row, editing.col) == cell
            && let Some(open) = &editing.input
        {
            (open.input).update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    /// The open input's focus, where a cell has one open.
    pub(crate) fn input_focus(&self, cx: &App) -> Option<gpui::FocusHandle> {
        let open = self.editing.as_ref()?.input.as_ref()?;
        Some(open.input.focus_handle(cx))
    }

    /// Record which columns are enums and what they hold, by name for the
    /// reason [`ResultGrid::mark_foreign_keys`] is.
    pub fn mark_enums(&mut self, columns: &[db::ColumnDefinition]) {
        // Only the first definition with choices supplies the label and tooltip.
        let mut definitions = std::collections::HashMap::new();
        for column in columns {
            if !column.choices.is_empty() {
                definitions.entry(&column.name).or_insert(column);
            }
        }
        let enums = self
            .result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(col, column)| {
                let defined = definitions.get(&column.name)?;
                let shown = EnumColumn {
                    label: defined.enum_label(),
                    choices: choices_text(&defined.choices),
                };
                Some((col, shown))
            })
            .collect();
        self.enums = Some(enums);
        self.refit();
    }

    /// Whether the structure has marked this grid, and so whether its widths
    /// were fitted to an enum column's label.
    pub(crate) fn enums_marked(&self) -> bool {
        self.enums.is_some()
    }

    /// A width from before the structure was known was fitted to the type the
    /// driver spells out, values and all, and as a floor it would keep that
    /// room under the label. Called where the structure first arrives, and
    /// where a run lands that began over a grid it had not marked. Nowhere
    /// else: a grid marked from its start carries widths fitted to the label,
    /// which a rerun must not narrow.
    pub(crate) fn refit_enums(&mut self) {
        for (col, shown) in self.enums.iter().flatten() {
            if shown.label.is_some()
                && let Sizing::Fitted { floor } = &mut self.sizing[*col]
            {
                *floor = 0.;
            }
        }
        self.refit();
    }

    fn enum_column(&self, col: usize) -> Option<&EnumColumn> {
        self.enums
            .iter()
            .flatten()
            .find(|(column, _)| *column == col)
            .map(|(_, shown)| shown)
    }

    /// Record what each column's header says on hover, by name for the reason
    /// [`ResultGrid::mark_foreign_keys`] is.
    pub fn mark_tooltips(&mut self, columns: &[db::ColumnDefinition]) {
        let mut tooltips = std::collections::HashMap::new();
        for column in columns {
            let comment = column.comment.as_deref().unwrap_or_default();
            let comment = clipped_line(comment, TOOLTIP_COMMENT_CHARS);
            let choices = choices_text(&column.choices);
            if comment.is_empty() && choices.is_empty() {
                continue;
            }
            let sections: Arc<[SharedString]> = [SharedString::from(comment), choices]
                .into_iter()
                .filter(|section| !section.is_empty())
                .collect();
            tooltips.entry(&column.name).or_insert(sections);
        }
        self.tooltips = self
            .result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(col, column)| Some((col, tooltips.get(&column.name)?.clone())))
            .collect();
    }

    pub(crate) fn header_tooltip(&self, col: usize) -> Option<Arc<[SharedString]>> {
        let tooltip = self.tooltips.iter().find(|(index, _)| *index == col);
        tooltip.map(|(_, text)| text.clone())
    }

    /// The type to show for a column, never one to act on: see `enums`.
    pub(crate) fn type_label(&self, col: usize) -> Option<&str> {
        self.enum_column(col)
            .and_then(|shown| shown.label)
            .or_else(|| self.column_type(col))
    }

    fn columns_named(&self, names: &[String]) -> Vec<usize> {
        if names.is_empty() {
            return Vec::new();
        }
        // Short key lists are cheaper to scan than to index.
        let index = (names.len() > 32 && self.result.columns.len() > 32)
            .then(|| names.iter().collect::<std::collections::HashSet<_>>());
        self.result
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| match &index {
                Some(index) => index.contains(&column.name),
                None => names.contains(&column.name),
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The hover group a key column's cells share, and `None` for a column
    /// nothing can be followed from.
    fn follow_group(&self, col: usize) -> Option<&SharedString> {
        let key = self.foreign_keys.iter().position(|key| *key == col)?;
        self.follow_groups.get(key)
    }

    /// Whether this column's cells can be followed to the row they reference.
    pub fn follows_a_key(&self, col: usize) -> bool {
        self.foreign_keys.contains(&col)
    }

    pub(crate) fn can_preview_key(&self, row: usize, col: usize) -> bool {
        self.opened.is_none()
            && self.follows_a_key(col)
            && match self.pending_value(row, col) {
                Some(value) => matches!(value, NewValue::Value(_) | NewValue::Bytes(_)),
                None => self.cell(row, col).is_some(),
            }
    }

    /// A lookup uses the value the grid shows, including an unsaved edit,
    /// without the inspector's clipping or JSON formatting.
    pub(crate) fn key_value(&self, row: usize, col: usize) -> Option<NewValue> {
        match self.pending_value(row, col) {
            Some(NewValue::Null | NewValue::Default) => None,
            Some(value) => Some(value.clone()),
            None => {
                let value = self.cell(row, col)?;
                // A BLOB column can hold text identical to the driver's
                // spelling of bytes. The actual storage class takes priority.
                if self
                    .cell_type(row, col)
                    .is_some_and(|ty| self.engine.is_binary_type(ty))
                    && let Some(bytes) = self.engine.bytes_of(value, usize::MAX)
                {
                    return Some(NewValue::Bytes(bytes));
                }
                Some(NewValue::Value(value.to_string().into()))
            }
        }
    }

    /// What a row opens, by the name its opened column holds.
    pub fn opens(&self, row: usize) -> Option<&str> {
        self.opened.and_then(|opened| self.cell(row, opened))
    }

    /// The whole value behind a cell, not the clipped one the grid paints: a
    /// column is a couple of hundred pixels wide and a JSONB document is not,
    /// and copying what happens to fit would be the same bug as reading a value
    /// through the column.
    pub(crate) fn cell(&self, row_ix: usize, col_ix: usize) -> Option<&str> {
        self.result.rows.get(row_ix)?.get(col_ix)
    }

    /// What a fetched cell paints, worked out as it is drawn rather than kept:
    /// a clipped copy of every cell held a second copy of most of a result,
    /// and cost a pass over all of it before the first frame, when only the
    /// cells on screen are ever drawn.
    fn shown(&self, row_ix: usize, col_ix: usize) -> Option<SharedString> {
        self.painted(row_ix, col_ix).map(|(shown, _)| shown)
    }

    /// [`Self::shown`], and whether the cell's column is parsed and its bytes
    /// could not be: those are drawn as the server sent them, muted.
    fn painted(&self, row_ix: usize, col_ix: usize) -> Option<(SharedString, bool)> {
        let cell = self.cell(row_ix, col_ix)?;
        Some(
            match self.parsed(row_ix, col_ix, cell, CELL_DISPLAY_LIMIT) {
                Some(Some(parsed)) => (clip(&parsed).into(), false),
                unparsed => (clip(cell).into(), unparsed.is_some()),
            },
        )
    }

    /// A binary cell as its column's parsed form draws it, decoded no further
    /// than `chars` characters of that form need: `None` where the cell is
    /// drawn as the server sent it, `Some(None)` where its bytes have no such
    /// form or the text is not the engine's spelling of bytes.
    fn parsed(&self, row: usize, col: usize, value: &str, chars: usize) -> Option<Option<String>> {
        let form = self.parsed_as(col)?;
        if !self
            .cell_type(row, col)
            .is_some_and(|data_type| self.engine.is_binary_type(data_type))
        {
            return None;
        }
        let most = form.bytes_for(chars);
        Some(self.engine.bytes_of(value, most + 1).and_then(|bytes| {
            let cut = bytes.len() > most;
            form.show(&bytes[..bytes.len().min(most)], cut)
        }))
    }

    fn parsed_as(&self, col: usize) -> Option<BinaryForm> {
        self.binary_forms
            .iter()
            .find(|(parsed, _)| *parsed == col)
            .map(|&(_, form)| form)
    }

    /// The form a binary column is drawn in: `None` for one drawn as the
    /// server sent it where that is not hex.
    pub fn binary_form(&self, col: usize) -> Option<BinaryForm> {
        self.parsed_as(col)
            .or_else(|| self.engine.shows_bytes_as_hex().then_some(BinaryForm::Hex))
    }

    /// `true` when it closed an input open on the column, whose text was
    /// typed in the old form and would be read in the new one, as hiding or
    /// sorting closes one. The caller hands the keyboard back.
    pub fn set_binary_form(&mut self, col: usize, form: BinaryForm) -> bool {
        // The menu holds the index it opened on, and a result streamed in
        // since may have fewer columns, as the header's other entries allow.
        if col >= self.result.columns.len() {
            return false;
        }
        let closed = self
            .editing
            .as_ref()
            .is_some_and(|editing| editing.col == col);
        if closed {
            self.editing = None;
        }
        self.binary_forms.retain(|(parsed, _)| *parsed != col);
        if form != BinaryForm::Hex || !self.engine.shows_bytes_as_hex() {
            self.binary_forms.push((col, form));
        }
        let restaged: Vec<_> = self
            .pending
            .iter()
            .map(|edit| match &edit.value {
                NewValue::Bytes(bytes) if edit.col == col => {
                    Some(SharedString::from(clip(&self.bytes_text(col, bytes))))
                }
                _ => edit.shown.clone(),
            })
            .collect();
        for (edit, shown) in self.pending.iter_mut().zip(restaged) {
            edit.shown = shown;
        }
        self.refit_from_the_top();
        closed
    }

    /// Whether a column holds bytes: what offers to parse them. A binary type
    /// is not enough, since the name is matched loosely (ClickHouse's
    /// `Tuple(blob String)`), so one of its cells must also read back as
    /// bytes. Asked only as a menu opens, so the walk down the rows is paid
    /// once per right click.
    pub fn holds_bytes(&self, col: usize) -> bool {
        (0..self.result.rows.len()).any(|row| {
            self.cell_type(row, col)
                .is_some_and(|data_type| self.engine.is_binary_type(data_type))
                && self
                    .cell(row, col)
                    .is_some_and(|value| self.engine.bytes_of(value, 1).is_some())
        })
    }

    /// Whether the row has no such field at all: a document store's absent
    /// field, which paints as nothing rather than as a NULL it does not hold.
    fn missing(&self, row_ix: usize, col_ix: usize) -> bool {
        self.result.missing(row_ix, col_ix)
    }

    /// The columns a map can draw, by index in the result.
    pub(crate) fn spatial_columns(&self) -> impl Iterator<Item = usize> + '_ {
        self.result
            .columns
            .iter()
            .enumerate()
            .filter_map(|(col, column)| {
                column
                    .data_type
                    .as_deref()
                    .is_some_and(db::is_spatial_type)
                    .then_some(col)
            })
    }

    /// The fetched rows as the server sent them, shared rather than copied,
    /// for work done off the frame thread.
    pub(crate) fn shared_result(&self) -> Arc<QueryResult> {
        Arc::clone(&self.result)
    }

    pub(crate) fn has_json_rows(&self) -> bool {
        self.result.has_grid()
    }

    pub(crate) fn json_copy_warning(&self) -> Option<&'static str> {
        self.engine.json_copy_warning(&self.result)
    }

    /// The fetched rows in the grid's current order, including hidden columns.
    #[cfg(test)]
    pub(crate) fn json_rows(&self) -> String {
        self.json_snapshot().all_while(|| true).unwrap()
    }

    /// The fetched rows the JSON view writes, shared rather than copied so
    /// the writing can happen off the main thread at no cost to the frame.
    pub(crate) fn json_snapshot(&self) -> JsonRows {
        JsonRows {
            engine: self.engine,
            result: Arc::clone(&self.result),
        }
    }

    /// Every column of one row, named, typed where the type is known, and
    /// carrying the value itself rather than the string the column had room
    /// for -- the staged one where the cell has an edit pending, as the grid
    /// paints it. This is what the row inspector reads.
    pub fn fields(&self, row_ix: usize) -> Vec<Field> {
        if row_ix >= self.rows_total() {
            return Vec::new();
        }

        self.result
            .columns
            .iter()
            .enumerate()
            .map(|(col_ix, column)| {
                let edit = self.pending_value(row_ix, col_ix).cloned();
                let staged_bytes = match &edit {
                    Some(NewValue::Bytes(bytes)) => Some(self.bytes_text(col_ix, bytes)),
                    _ => None,
                };
                let cell = match &edit {
                    Some(NewValue::Value(value)) => Some(value.as_ref()),
                    Some(NewValue::Bytes(_)) => staged_bytes.as_deref(),
                    Some(NewValue::Null | NewValue::Default) => None,
                    None => self.cell(row_ix, col_ix),
                };
                let parsed = cell
                    .filter(|_| edit.is_none())
                    .and_then(|value| self.parsed(row_ix, col_ix, value, FIELD_DISPLAY_LIMIT));
                let cell = match &parsed {
                    Some(Some(parsed)) => Some(parsed.as_str()),
                    _ => cell,
                };
                let unparsed = matches!(parsed, Some(None));
                // The server's own spelling, shown as such rather than read as
                // a document because it happens to parse as one.
                let json = cell.filter(|_| !unparsed).and_then(indented_json);
                Field {
                    name: column.name.clone().into(),
                    // The cell's own type where it has one: the column's is `mixed`
                    // as soon as two documents disagree.
                    data_type: self
                        .result
                        .cell_types
                        .get(row_ix)
                        .and_then(|types| types.get(col_ix))
                        .map(|alias| SharedString::new_static(alias))
                        .or_else(|| {
                            self.type_label(col_ix)
                                .map(|label| label.to_string().into())
                        }),
                    choices: self.enum_column(col_ix).map(|shown| shown.choices.clone()),
                    // Staging anything on an absent field writes it.
                    missing: edit.is_none() && self.missing(row_ix, col_ix),
                    // Reformatted before it is clipped, never after: a document cut
                    // at 4,000 characters does not parse, and the inspector would
                    // fall back to the one long line for exactly the values big
                    // enough to need the help.
                    value: cell.map(|value| {
                        let value = json.as_deref().unwrap_or(value);
                        let clipped = clip_to(value, FIELD_DISPLAY_LIMIT);
                        // Whole lines only, so the highlighter never sees a
                        // document cut mid-string or mid-number.
                        match (json.is_some(), clipped.strip_suffix('…')) {
                            (true, Some(body)) => match body.rfind('\n') {
                                Some(newline) => format!("{}…", &body[..=newline]),
                                None => clipped,
                            },
                            _ => clipped,
                        }
                        .into()
                    }),
                    json: json.is_some(),
                    unparsed,
                    edit,
                }
            })
            .collect()
    }

    /// What a cell sorts as, `None` for a NULL or a missing field. A column
    /// the server typed as a number, or a document's numeric field, sorts by
    /// value; one typed as anything else sorts as its text, as the server's
    /// own `ORDER BY` would; one nothing typed sorts by value wherever the
    /// text reads as a number.
    ///
    /// Dates and times sort as text: every engine renders them year first and
    /// zero-padded, so text order is time order.
    ///
    /// ponytail: not for BC dates or a column mixing UTC offsets, and `f64`
    /// ties integers past 2^53 that differ only in their last digits (they
    /// keep the server's order). Parse those properly if anyone sorts them in
    /// memory.
    fn sort_value(&self, row: usize, col: usize) -> Option<SortValue<'_>> {
        let text = self.cell(row, col)?;
        let tag = self
            .result
            .cell_types
            .get(row)
            .and_then(|types| types.get(col));
        let numeric = match (tag, self.column_type(col)) {
            (Some(tag), _) => self.engine.is_numeric_type(tag),
            (None, Some(_)) => self.is_numeric_column(col),
            (None, None) => true,
        };
        if numeric && let Ok(number) = text.trim().parse() {
            return Some(SortValue::Number(number));
        }
        Some(SortValue::Text(text))
    }

    /// Where the server put the row this grid now holds at `row`.
    fn fetched_at(&self, row: usize) -> usize {
        self.fetched.get(row).copied().unwrap_or(row)
    }

    /// The rows in `keys`' order, as indices into the rows as they stand.
    /// Ties keep the order the server sent the rows in, and with no keys every
    /// row does, which is how a sort clicked away undoes itself.
    ///
    /// NULL goes last whichever way a key points: an absent value is not a
    /// small one, and a descending sort that opens on a screen of NULLs has
    /// buried what it was asked for.
    fn client_order(&self, keys: &[(usize, bool)]) -> Vec<usize> {
        let rows = self.result.rows.len();
        if keys.is_empty() {
            // Each row has a unique server position. Invert that permutation
            // directly, including any rows appended since the last sort.
            let mut order = vec![0; rows];
            for row in 0..rows {
                order[self.fetched_at(row)] = row;
            }
            return order;
        }
        // Parse numbers once per row. A buffer per key keeps the primary
        // values together and avoids a heap allocation for every row.
        let values: Vec<_> = keys
            .iter()
            .map(|&(col, ascending)| {
                let column: Vec<_> = (0..rows).map(|row| self.sort_value(row, col)).collect();
                (column, ascending)
            })
            .collect();
        let mut order: Vec<usize> = (0..rows).collect();
        order.sort_by(|&a, &b| {
            values
                .iter()
                .map(|(column, ascending)| match (&column[a], &column[b]) {
                    (None, None) => Ordering::Equal,
                    (None, Some(_)) => Ordering::Greater,
                    (Some(_), None) => Ordering::Less,
                    (Some(x), Some(y)) if *ascending => x.order(y),
                    (Some(x), Some(y)) => y.order(x),
                })
                .find(|ordering| ordering.is_ne())
                .unwrap_or_else(|| self.fetched_at(a).cmp(&self.fetched_at(b)))
        });
        order
    }

    pub fn rows_id(&self) -> u64 {
        self.rows_id
    }

    pub(crate) fn fetched_revision(&self) -> (u64, u64) {
        (self.rows_id, self.replaced)
    }

    /// Put the rows held here in `keys`' order. Nothing is fetched or run:
    /// this is a view sorted in memory, which a header click there and every
    /// result landing in it both come through.
    ///
    /// Pending edits, a refused row's mark and the row the ring left move with
    /// their rows, since they are what the user typed against those rows. The
    /// ring, the row selection and an open input are
    /// dropped, as a sort the server runs drops them by replacing the grid:
    /// each names a position, and a different row is there now.
    pub fn sort_in_memory(&mut self, keys: Vec<(usize, bool)>) {
        // A view in client mode also comes here on every fresh result with
        // no keys selected. Leave those rows shared with the JSON view.
        if self.result.rows.len() > 1 && (!keys.is_empty() || !self.fetched.is_empty()) {
            self.reorder_rows(&keys);
        }
        self.active = None;
        self.editing = None;
        self.pointer_row = None;
        self.clear_row_selection();
        self.rows_id = next_rows_id();
        self.sort = keys;
        // A sort in memory asks nothing of the statement, so every header
        // takes a click.
        self.sortable = true;
    }

    fn reorder_rows(&mut self, keys: &[(usize, bool)]) {
        let mut order = self.client_order(keys);
        if order.iter().copied().eq(0..order.len()) {
            if keys.is_empty() {
                self.fetched = Vec::new();
            }
            return;
        }
        let result = Arc::make_mut(&mut self.result);
        reorder(&mut result.rows, &order);
        if result.cell_types.len() == order.len() {
            reorder(&mut result.cell_types, &order);
        }
        // Reorder first, so the old row buffer is gone before we allocate
        // the inverse and we can reuse order for the next fetched positions.
        let moved_to = if keys.is_empty() {
            // Rows streamed since the last sort kept their original indices.
            std::mem::take(&mut self.fetched)
        } else {
            let mut moved_to = vec![0; order.len()];
            for (to, from) in order.iter_mut().enumerate() {
                moved_to[*from] = to;
                *from = self.fetched_at(*from);
            }
            self.fetched = order;
            moved_to
        };
        // Only a fetched row moves: an added row is past `moved_to`, and
        // stays where it was added.
        let moved = |row: usize| moved_to.get(row).copied().unwrap_or(row);
        for edit in &mut self.pending {
            edit.row = moved(edit.row);
        }
        self.marked = self.marked.iter().map(|&row| moved(row)).collect();
        // Every field that names a row by its index goes through the same
        // permutation: a refused row's mark and Esc's target would otherwise
        // sit on whichever row is now at the old position.
        if let Some((row, _)) = &mut self.send_failure {
            *row = moved(*row);
        }
        if let Some(row) = &mut self.left_row {
            *row = moved(*row);
        }
        if let Some((row, _, _)) = &mut self.closed_input {
            *row = moved(*row);
        }
    }
}

/// A grid's fetched rows as the JSON view writes them, as they were when it
/// was asked: rendered text and type tags, nothing that needs the grid or the
/// main thread.
pub(crate) struct JsonRows {
    engine: db::Engine,
    result: Arc<QueryResult>,
}

/// The leading whole rows of a result as a JSON array, and how many of how
/// many that is.
pub(crate) struct JsonPreview {
    pub(crate) text: String,
    pub(crate) shown: usize,
    pub(crate) total: usize,
}

/// ponytail: the JSON view's editor lays out and highlights everything it
/// holds on the main thread, so it is given at most this much of a result, in
/// whole rows. Copy JSON writes all of it. Raise this if reading past it in
/// the editor is ever worth a frame.
pub(crate) const JSON_PREVIEW_BYTES: usize = 1 << 20;

impl JsonRows {
    fn columns(&self) -> Vec<(String, db::JsonType<'_>)> {
        let columns = &self.result.columns;
        export::json_keys(columns)
            .into_iter()
            .zip(
                columns
                    .iter()
                    .map(|column| self.engine.json_type(column.data_type.as_deref())),
            )
            .collect()
    }

    /// Every row held, as one pretty-printed array.
    pub(crate) fn all_while(&self, current: impl Fn() -> bool) -> Option<String> {
        use serde::{Serializer, ser::SerializeSeq};

        let columns = self.columns();
        let mut json = Vec::new();
        let mut serializer = serde_json::Serializer::pretty(&mut json);
        let mut array = serializer
            .serialize_seq(Some(self.result.rows.len()))
            .unwrap();
        for row in 0..self.result.rows.len() {
            // A superseded copy can release its buffer and grid before the whole result is written.
            if row.is_multiple_of(256) && !current() {
                return None;
            }
            array
                .serialize_element(&JsonRow {
                    rows: self,
                    columns: &columns,
                    row,
                })
                .expect("writing to memory never fails");
        }
        array.end().expect("writing to memory never fails");
        Some(String::from_utf8(json).expect("JSON is UTF-8"))
    }

    /// The leading rows that fit in `budget` bytes once written, each whole
    /// and spelled as in [`JsonRows::all_while`], and the array closed after them.
    /// `[]` when not even the first row fits.
    ///
    /// However many rows the result holds, this reads at most a fifth of
    /// `budget` of them: even a row of nothing but absent fields is written
    /// as the five bytes `\n  {}`.
    pub(crate) fn preview(&self, budget: usize) -> JsonPreview {
        let columns = self.columns();
        let mut text = String::from("[");
        let mut shown = 0;
        for (row, held) in self.result.rows.iter().enumerate() {
            let comma = usize::from(shown > 0);
            // Room left for this row once its comma and the closing `\n]` are
            // counted.
            let Some(room) = budget.checked_sub(text.len() + comma + 2) else {
                break;
            };
            // Written out, a value takes the bytes of its text or more, so a
            // row whose text alone is over is refused before it is written. At
            // worst a document spaced more loosely than it prints shows one
            // row fewer than would have fit.
            if held.text_len() > room {
                break;
            }
            // Written as a one-row array, its row is indented as it is inside
            // the whole one; the brackets either side are the three extra bytes.
            let mut one = Bounded {
                bytes: Vec::new(),
                limit: room + 3,
            };
            let written = serde::Serializer::collect_seq(
                &mut serde_json::Serializer::pretty(&mut one),
                [JsonRow {
                    rows: self,
                    columns: &columns,
                    row,
                }],
            );
            if written.is_err() {
                break;
            }
            if comma == 1 {
                text.push(',');
            }
            let one = std::str::from_utf8(&one.bytes).expect("JSON is UTF-8");
            text.push_str(&one[1..one.len() - 2]);
            shown += 1;
        }
        text.push_str(if shown > 0 { "\n]" } else { "]" });
        JsonPreview {
            text,
            shown,
            total: self.result.rows.len(),
        }
    }
}

/// Memory that refuses to grow past `limit`, so a row too large to preview
/// stops being written as soon as it is known not to fit.
struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
}

impl std::io::Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + bytes.len() > self.limit {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct JsonRow<'a> {
    rows: &'a JsonRows,
    columns: &'a [(String, db::JsonType<'a>)],
    row: usize,
}

impl serde::Serialize for JsonRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rows = self.rows;
        let tags = rows.result.cell_types.get(self.row);
        let fields = self
            .columns
            .iter()
            .zip(rows.result.rows[self.row].iter())
            .enumerate()
            .filter_map(|(col, ((key, data_type), value))| {
                let tag = tags.and_then(|tags| tags.get(col)).copied();
                if tag == Some(db::MISSING) {
                    return None;
                }
                let value = value.map(|text| match tag {
                    Some(tag) => rows.engine.json_cell(text, Some(tag)),
                    None => data_type.cell(text),
                });
                Some((key, value))
            });
        serializer.collect_map(fields)
    }
}

/// The editing half of the grid: what the user has changed, and not one
/// statement of SQL. Generating and running that is the workspace's job, which
/// is why every one of these is computable without a window.
impl ResultGrid {
    /// The active cell's column when the grid has been laid out at a new
    /// `width`, scrolled `offset_x` (zero or negative), and the cell showed at
    /// least partly at the old one. `None` while the width holds, since
    /// scrolling on every frame would notify on every frame, and `None` for a
    /// cell already scrolled out of sight, which a resize must not jump back to.
    /// Both widths are the scrolling columns' viewport, the gutter excluded.
    fn relaid_out(&mut self, width: Pixels, offset_x: Pixels) -> Option<usize> {
        let was = std::mem::replace(&mut self.laid_out_width, width);
        if was == width {
            return None;
        }
        let (col, left, right) = self.active_span()?;
        (right + offset_x > Pixels::ZERO && left + offset_x < was).then_some(col)
    }

    fn active_span(&self) -> Option<(usize, Pixels, Pixels)> {
        let (_, col) = self.active?;
        // A pinned column never scrolls out of view, and the ones pinned
        // before a column take no room from the viewport it scrolls in.
        let position = self.position_of(col)?.checked_sub(self.pinned)?;
        let left: Pixels = self.view[self.pinned..][..position]
            .iter()
            .map(|&shown| self.columns[shown].width)
            .sum();
        Some((col, left, left + self.columns[col].width))
    }

    /// The panel already supplies the easing. Move the header, cells and thumb
    /// together before layout instead of chasing each new edge with a glide.
    pub(crate) fn follow_panel(&self, table: &TableState<Self>, width: Pixels, overflow: Pixels) {
        let handle = &table.horizontal_scroll_handle;
        let mut offset = handle.offset();
        // On close the header chooses its visible columns before the list
        // clamps the offset. Do that here so they agree on the first column.
        if offset.x < -overflow {
            offset.x = -overflow;
            handle.set_offset(offset);
        }
        let Some((_, left, right)) = self.active_span() else {
            return;
        };
        let old = handle.bounds().size.width;
        if left + offset.x >= old || right + offset.x <= Pixels::ZERO {
            return; // The user scrolled the active column away.
        }
        let pinned: Pixels = self.view[..self.pinned]
            .iter()
            .map(|&col| self.columns[col].width)
            .sum();
        let viewport = width - px(self.gutter_width()) - pinned;
        if viewport > Pixels::ZERO && viewport < old && right + offset.x > viewport {
            offset.x = (viewport - right).max(-left);
            handle.set_offset(offset);
        }
    }

    /// The row the row panel shows.
    pub fn selected_row(&self) -> Option<usize> {
        self.selected_row
    }

    /// The row the user is on: the selected one, else the active cell's.
    pub fn current_row(&self) -> Option<usize> {
        self.selected_row
            .or_else(|| self.active.map(|(row, _)| row))
    }

    /// The cell `Enter` acts on, if the user has reached one. `None` on a
    /// result set nobody has touched yet, and on every new one.
    pub fn active(&self) -> Option<(usize, usize)> {
        self.active
    }

    /// What the server returned, whole: the rows an export writes out, and not
    /// the clipped strings the columns had room for. Pending edits are
    /// not folded in, because this is the result set, not the grid's view of it.
    pub fn result(&self) -> &QueryResult {
        &self.result
    }

    /// The selected rows as text in `kind`'s shape: what "Copy Rows As" puts on
    /// the clipboard. The whole values, not the clipped ones the cells paint,
    /// in row order. Every row of a multi-row selection, or else the active
    /// cell's row alone -- so the entry works exactly as it did before there
    /// was a selection to make plural.
    ///
    /// Picked cells or columns cut it to the rows and columns they cover
    /// ([`Self::covered`]), but an `INSERT` takes its rows whole: one that
    /// names some of a table's columns fails on any other that takes no NULL
    /// and has no default.
    #[cfg(test)]
    pub fn rows_as(&self, kind: FixedCopy) -> Option<ClipboardItem> {
        self.render_rows_as(kind, &self.pick_rows_as(kind)?, None)
    }

    /// The rows [`Self::rows_as`] copies, picked now.
    pub fn pick_rows_as(&self, kind: FixedCopy) -> Option<QueryResult> {
        match self.covered() {
            Some((rows, _)) if kind.format().0 == ExportFormat::Inserts => self.rows_of(&rows),
            Some((rows, cols)) => self.cells_of(&rows, &cols),
            None => self.rows_of(&self.selected_row_indices()),
        }
    }

    /// `result`, picked by [`Self::pick_rows_as`], as [`Self::rows_as`]
    /// writes it, with what the grid knows of its table's fills by now.
    ///
    /// `relation` names the table of a result with no edit target of its own,
    /// a view, as the tab in front names it.
    pub fn render_rows_as(
        &self,
        kind: FixedCopy,
        result: &QueryResult,
        relation: Option<(String, String)>,
    ) -> Option<ClipboardItem> {
        let (format, header) = kind.format();
        let text = match kind {
            FixedCopy::Text => export::text_rows(&result.rows),
            _ => format
                .render_rows(
                    self.engine,
                    &self.export_target_of(&result.columns, relation),
                    &result.columns,
                    &result.rows,
                    &result.cell_types,
                    header,
                )
                .ok()?,
        };
        // Copy Rows As → INSERT SQL has always joined its statements with a
        // line break and ended on none; keymaps and pastes may lean on that.
        let text = match kind {
            FixedCopy::InsertSql => text.strip_suffix('\n').map(str::to_string).unwrap_or(text),
            _ => text,
        };
        Some(copied_row_slice(
            text,
            format.has_header(header),
            &result.columns,
            &result.rows,
            &result.cell_types,
        ))
    }

    /// Where the rows of this result are inserted back into, for a copy as
    /// INSERTs: nowhere for a result with no table, collection or key behind it.
    pub fn export_target(&self) -> export::InsertTarget {
        self.export_target_of(&self.result.columns, None)
    }

    /// [`Self::export_target`] for `columns`, naming `relation` where the
    /// result has no table of its own behind it.
    fn export_target_of(
        &self,
        columns: &[db::Column],
        relation: Option<(String, String)>,
    ) -> export::InsertTarget {
        let mut target = self
            .result
            .edit
            .as_ref()
            .map(|edit| export::InsertTarget::read_from(edit, columns))
            .unwrap_or_default();
        if target.relation.is_none() {
            target.relation = relation;
        }
        self.with_table_fills(target)
    }

    /// `target`, told what the server fills of the table, once that is known.
    pub fn with_table_fills(&self, target: export::InsertTarget) -> export::InsertTarget {
        match &self.table_fills {
            Some((computed, numbered)) => export::InsertTarget {
                computed: computed.clone(),
                numbered: numbered.clone(),
                ..target
            },
            None => target,
        }
    }

    /// Whether what the server fills of the table behind these rows is known.
    pub fn knows_table_fills(&self) -> bool {
        self.table_fills.is_some()
    }

    /// What the server fills of the table behind these rows, as
    /// [`export::InsertTarget::knowing`] read it.
    pub fn learn_table_fills(&mut self, computed: Vec<String>, numbered: Vec<String>) {
        self.table_fills = Some((computed, numbered));
    }

    /// What `cmd+c` copies: the selected rows in `format`, under a header
    /// where it has one, once the gutter has picked rows or more than one is
    /// selected; the active cell's raw value otherwise, as Copy Cell does.
    /// `Err` is a copy the clipboard cannot hold, with the reason.
    #[cfg(test)]
    pub fn copy_as(&self, format: ExportFormat) -> Option<Result<ClipboardItem, String>> {
        let picked = self.pick_copy(format)?;
        Some(
            self.render_copy(format, &picked, None)
                .map(|copied| copied.item),
        )
    }

    /// What [`Self::copy_as`] copies, picked now.
    pub fn pick_copy(&self, format: ExportFormat) -> Option<Picked> {
        if self.editing.is_some() || self.emptied {
            return None;
        }
        let format = format.effective(self.engine, &self.export_target());
        if let Some((rows, cols)) = self.covered() {
            // An INSERT takes its rows whole, as `rows_as` does.
            let result = match format {
                ExportFormat::Inserts => self.rows_of(&rows)?,
                _ => self.cells_of(&rows, &cols)?,
            };
            return Some(Picked::Rows(Box::new(result)));
        }
        if self.copies_rows() {
            let rows: Vec<usize> = self
                .selected_rows
                .iter()
                .copied()
                .filter(|&row| row < self.fetched_rows())
                .collect();
            return Some(Picked::Rows(Box::new(self.rows_of(&rows)?)));
        }
        self.active_value()
            .map(|value| Picked::Value(value.to_string()))
    }

    /// `picked`, from [`Self::pick_copy`], as [`Self::copy_as`] writes it,
    /// with what the grid knows of its table's fills by now.
    pub fn render_copy(
        &self,
        format: ExportFormat,
        picked: &Picked,
        relation: Option<(String, String)>,
    ) -> Result<Copied, String> {
        let result = match picked {
            Picked::Rows(result) => result,
            Picked::Value(value) => {
                return Ok(Copied {
                    item: ClipboardItem::new_string(value.clone()),
                    html: false,
                });
            }
        };
        let format = format.effective(self.engine, &self.export_target());
        let target = self.export_target_of(&result.columns, relation);
        copied_as(format, self.engine, &target, result)
    }

    /// [`Self::copy_as`] in TSV, which is where a tab starts.
    #[cfg(test)]
    pub fn copy(&self) -> Option<ClipboardItem> {
        self.copy_as(ExportFormat::Tsv)?.ok()
    }

    fn copies_rows(&self) -> bool {
        self.selected_rows.len() > 1 || (self.rows_from_gutter && !self.selected_rows.is_empty())
    }

    /// `rows` of the result under all of its columns, as a result of their own.
    fn rows_of(&self, rows: &[usize]) -> Option<QueryResult> {
        if rows.is_empty() {
            return None;
        }
        Some(QueryResult {
            columns: self.result.columns.clone(),
            rows: rows
                .iter()
                .filter_map(|&row| self.result.rows.get(row).cloned())
                .collect(),
            cell_types: rows
                .iter()
                .filter_map(|&row| self.result.cell_types.get(row).cloned())
                .collect(),
            ..QueryResult::default()
        })
    }

    /// `rows` of the result under `cols` alone, in that order, as a result of
    /// their own.
    fn cells_of(&self, rows: &[usize], cols: &[usize]) -> Option<QueryResult> {
        if rows.is_empty() || cols.is_empty() {
            return None;
        }
        let pick = |row: &db::Row| db::Row::new(cols.iter().map(|&col| row.get(col))).ok();
        Some(QueryResult {
            columns: cols
                .iter()
                .filter_map(|&col| self.result.columns.get(col).cloned())
                .collect(),
            rows: rows
                .iter()
                .filter_map(|&row| self.result.rows.get(row).and_then(pick))
                .collect(),
            cell_types: rows
                .iter()
                .filter_map(|&row| self.result.cell_types.get(row))
                .map(|types| {
                    cols.iter()
                        .map(|&col| types.get(col).copied().unwrap_or_default())
                        .collect()
                })
                .collect(),
            ..QueryResult::default()
        })
    }

    /// How many rows "Copy Rows As" copies, for its label.
    pub fn copied_row_count(&self) -> usize {
        if !self.picks_cells() {
            return self.selected_row_indices().len();
        }
        match self.selected_cols.is_empty() {
            true => self.selected_rows.range(..self.fetched_rows()).count(),
            false => self.fetched_rows(),
        }
    }

    /// The rows "Copy Rows As" works on: every row the user has selected in
    /// the gutter, in order, or the active cell's row alone when nothing has
    /// been. An added row is left out, being no row of the result.
    pub fn selected_row_indices(&self) -> Vec<usize> {
        self.selected_draft_rows()
            .into_iter()
            .filter(|&row| row < self.fetched_rows())
            .collect()
    }

    /// [`Self::selected_row_indices`] with the added rows kept: what Delete
    /// row acts on in a Draft view, where an added row is removed.
    pub fn selected_draft_rows(&self) -> Vec<usize> {
        if self.emptied {
            return Vec::new();
        }
        match self.row_selection_anchor.is_some() {
            true => self.selected_rows.iter().copied().collect(),
            false => self.active.map(|(row, _)| row).into_iter().collect(),
        }
    }

    /// The whole value behind the active cell, which is what `cmd+c` copies —
    /// not the clipped string the column had room for. `None` while an input is
    /// open, because there `cmd+c` is the input's own text selection, and on a
    /// NULL, which is an absent value rather than the word painted for one.
    pub fn active_value(&self) -> Option<&str> {
        if self.editing.is_some() {
            return None;
        }
        let (row, col) = self.active?;
        self.cell(row, col)
    }

    /// Fold the library's row selection into the active cell. Its own arrow-key
    /// actions move that selection, so folding the event here is what makes
    /// them move the ring, and there is no competing binding to fight.
    ///
    /// The column is kept: moving down a column is not moving out of it. With
    /// nothing active yet the first column drawn is the origin, because a
    /// keystroke on a grid has to leave the ring somewhere readable.
    ///
    /// Also folds into the row selection, exactly as a plain click on this
    /// row would: without it, arrow-key movement would leave a stale
    /// selection behind for "Copy Row(s) As" to copy and the gutter to tint,
    /// while the ring itself moved on. Not for the echo of a pointer
    /// selection, which has already chosen the rows.
    pub fn select_row(&mut self, row: usize) {
        // The table's selection outlives a removed added row, and a step from
        // it names a row that no longer exists.
        if row >= self.rows_total() {
            return;
        }
        self.selected_row = Some(row);
        if self.pointer_row.take() != Some(row) {
            self.click_row(row, false, false);
        }
        let first = self.view.first().copied().unwrap_or(0);
        self.set_active(row, self.active.map_or(first, |(_, col)| col));
    }

    /// The same fold for a column change, keeping the row. A header click lands
    /// here too, and is deliberately not special-cased: on a sortable result
    /// a sort drops the ring either way -- the server's by replacing this
    /// delegate wholesale, one in memory in `sort_in_memory` -- and on one
    /// that cannot be sorted the ring sitting at the top of the column the
    /// user just pointed at is where their last action was.
    pub fn select_col(&mut self, col: usize) {
        // A result with no rows has no cell for the ring to sit on, and every
        // reader of `active` takes its row to be one that exists.
        if self.rows_total() == 0 {
            return;
        }
        // An arrow, a tab or a sorting header click: each moves the ring off
        // the cells picked onto its own row, as `up` and `down` do. Rows the
        // gutter or a plain click picked stay picked. Rows a toggle emptied
        // leave no selection, so the ring's row is the one.
        let row = self.active.map_or(0, |(row, _)| row);
        if self.picks_cells() {
            self.selected_rows = std::collections::BTreeSet::from([row]);
            self.row_selection_anchor = Some(row);
        } else if self.selected_rows.is_empty() {
            self.row_selection_anchor = None;
            self.rows_from_gutter = false;
        }
        self.clear_cell_selection();
        self.set_active(row, col);
    }

    /// Move the ring to a cell. An input open on some other cell goes with it:
    /// one cell holding a focused input while another wears the ring `Enter`
    /// follows is two cells claiming the keyboard.
    ///
    /// The one place the ring moves, so it is also the one place a row is left:
    /// a ring that goes off a row holding edits, or an input, marks that row for
    /// the workspace ([`Self::take_left_row`]), which decides what the view's
    /// edit mode does about it.
    fn set_active(&mut self, row: usize, col: usize) {
        self.emptied = false;
        let closing = self
            .editing
            .as_ref()
            .is_some_and(|editing| (editing.row, editing.col) != (row, col));
        if let Some((old, _)) = self.active
            && old != row
            && self.left_row.is_none()
            && (self.row_has_pending(old)
                || self
                    .editing
                    .as_ref()
                    .is_some_and(|editing| closing && editing.row == old))
        {
            self.left_row = Some(old);
        }
        if closing {
            // Every move that closes the input records it, within the row too:
            // a click on another cell of the row is a click away like any
            // other, and the workspace stages what was typed.
            self.closed_input = self
                .editing
                .take()
                .and_then(|editing| Some((editing.row, editing.col, editing.input?)));
        }
        self.active = Some((row, col));
    }

    /// The row the ring left while it held edits, once: what the workspace asks
    /// after a ring move to decide whether a Row view sends it.
    pub(crate) fn take_left_row(&mut self) -> Option<usize> {
        self.left_row.take()
    }

    /// Whether a cell's input is open.
    pub(crate) fn input_open(&self) -> bool {
        self.editing.is_some()
    }

    /// Stage, once, the text of the input a ring move closed, by the rule every
    /// close commits with ([`Self::commit_text`]), and a mode that refuses the
    /// write stages nothing and says nothing, as the Row path always did.
    ///
    /// Text that spells nothing the cell holds ([`Self::staging_refusal`]) is
    /// not dropped: the input opens again on its cell, with the ring, and the
    /// row and the reason come back for the caller to say and to send nothing.
    pub(crate) fn commit_closed_input(&mut self, cx: &App) -> Option<(usize, &'static str)> {
        let (row, col, open) = self.closed_input.take()?;
        let text = open.text(cx);
        if text != open.seed
            && let Some(reason) = self.staging_refusal(row, col, &NewValue::Value(text.clone()))
        {
            self.editing = Some(Editing {
                row,
                col,
                input: Some(open),
            });
            self.active = Some((row, col));
            return Some((row, reason));
        }
        self.commit_text(row, col, text, &open.seed);
        None
    }

    /// The row whose send the server refused and the words it said, drawn on
    /// that row's gutter cell.
    pub fn send_failure(&self) -> Option<(usize, &str)> {
        self.send_failure
            .as_ref()
            .map(|(row, message)| (*row, message.as_str()))
    }

    /// Marks `row` as the one the server refused, until it is edited, reverted
    /// or sent.
    pub fn set_send_failure(&mut self, row: usize, message: String) {
        self.send_failure = Some((row, message));
    }

    /// Records that whether the last apply reached the server is not known,
    /// so nothing is sent from this grid again before its rows are read.
    pub(crate) fn mark_outcome_unknown(&mut self) {
        self.outcome_unknown = true;
    }

    pub(crate) fn outcome_unknown(&self) -> bool {
        self.outcome_unknown
    }

    /// `sort_in_memory` for rows a snapshot restored already in `keys`' order.
    /// The sort is then a no-op on positions, so the restored ring still names
    /// the cell it did.
    pub fn sort_restored_in_memory(&mut self, keys: Vec<(usize, bool)>) {
        let active = self.active;
        self.sort_in_memory(keys);
        self.active = active;
    }

    /// Called whenever the connection's mode changes, so a grid that was
    /// built before the change does not go on answering `editable` from a
    /// stale cache. See `Workspace::set_mode`.
    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    /// Whether any cell of the row can be edited: what the row panel's pencil
    /// and the "cannot be edited" refusal both ask.
    pub fn row_editable(&self, row: usize) -> bool {
        (0..self.columns.len()).any(|col| self.editable(row, col))
    }

    /// Whether this cell can be written back at all: the result has to be
    /// traceable to one table, the column has to exist in it, and it must not
    /// be part of the key — a key edit is the one edit whose result cannot be
    /// re-verified afterwards, so the spec's §3 refuses it. The exception is a
    /// key the engine edits as what the row is ([`db::Engine::edits_key_column`]).
    ///
    /// A binary cell only where [`Self::bytes_refusal`] has nothing to say: its
    /// text is read back to bytes and written as the engine's literal of them,
    /// since what the grid shows is a blob *literal* that [`db::Engine::writes_back`]
    /// would otherwise write as the text it looks like.
    pub fn editable(&self, row: usize, col: usize) -> bool {
        // Before every structural rule, and not in `set_pending`, whose `false`
        // reads as a mode refusal and raises the mode prompt: a marked row is
        // deleted, so a value staged on it would be written beside its `DELETE`.
        if self.is_marked(row) {
            return false;
        }
        // Structural only: the mode lives one step further in, on `set_pending`.
        // A Read-only connection still opens its cells, because an open input is
        // how a value is selected and copied out of one -- what it refuses is
        // recording the change, which is where the mode prompt belongs.
        let Some(edit) = &self.result.edit else {
            return false;
        };
        let Some(Some(name)) = edit.columns.get(col) else {
            return false;
        };
        let settable = match self.added_index(row) {
            // An added row's key is typed unless the server generates it: it
            // is a value the row is inserted with, where a fetched row's key
            // is what the row was found by, and an edit of it cannot be
            // re-verified afterwards.
            Some(added) => added < self.added.len() && !self.generated.contains(&col),
            None => match &edit.row_match {
                db::RowMatch::Key => {
                    !edit.keys.contains(&col) || self.engine.edits_key_column(name)
                }
                db::RowMatch::EveryColumn { fixed } => !fixed.contains(&col),
            },
        };
        settable
            && match self.holds_binary(row, col) {
                true => self.bytes_refusal(row, col).is_none(),
                false => self.engine.writes_back(
                    [self.column_type(col), self.cell_type(row, col)]
                        .into_iter()
                        .flatten(),
                ),
            }
    }

    /// Whether the cell is typed as bytes, by its column or itself.
    fn holds_binary(&self, row: usize, col: usize) -> bool {
        [self.column_type(col), self.cell_type(row, col)]
            .into_iter()
            .flatten()
            .any(|data_type| self.engine.is_binary_type(data_type))
    }

    /// Why a binary cell cannot be edited, `None` where it can be or is not
    /// binary. Asked by [`Self::editable`], and said when an edit is refused.
    pub fn bytes_refusal(&self, row: usize, col: usize) -> Option<&'static str> {
        let edit = self.result.edit.as_ref()?;
        if !self.holds_binary(row, col) {
            return None;
        }
        if !self.edits_bytes {
            return Some(crate::i18n::t(
                "result_grid.binary_values_cannot_be_edited_on_this",
            ));
        }
        // An added row is written by an `INSERT`, whose values the write gate
        // admits only as quoted text, never as the engine's bytes literal.
        if self.added_index(row).is_some() {
            return Some(crate::i18n::t(
                "result_grid.binary_values_cannot_be_set_in_an",
            ));
        }
        // ponytail: a row named by bytes would need the bytes' literal in its
        // predicate, which the write gate admits nowhere. Lift this with a
        // predicate term for bytes and its gate tests.
        let named_by_bytes = match &edit.row_match {
            db::RowMatch::Key => edit.keys.iter().any(|&key| self.holds_binary(row, key)),
            db::RowMatch::EveryColumn { .. } => true,
        };
        if named_by_bytes {
            return Some(crate::i18n::t("result_grid.this_row_is_named_by_a_binary"));
        }
        // The whole value, not the part a cell draws: an input holds all of it.
        // A staged one first, since that is what the input would be seeded with.
        let not_utf8 = |bytes: &[u8]| std::str::from_utf8(bytes).is_err();
        let not_text = self.binary_form(col) == Some(BinaryForm::Text)
            && match self.pending_value(row, col) {
                Some(NewValue::Bytes(bytes)) => not_utf8(bytes),
                Some(_) => false,
                None => self.cell(row, col).is_some_and(|value| {
                    self.engine
                        .bytes_of(value, usize::MAX)
                        .is_none_or(|bytes| not_utf8(&bytes))
                }),
            };
        not_text.then_some(crate::i18n::t("result_grid.these_bytes_are_not_utf_8_text"))
    }

    /// Which added row `row` is, when it is past the fetched rows: its place in
    /// `added`, which may still be past the end.
    fn added_index(&self, row: usize) -> Option<usize> {
        row.checked_sub(self.fetched_rows())
    }

    fn added_row(&self, row: usize) -> Option<&AddedRow> {
        self.added.get(self.added_index(row)?)
    }

    /// How many rows the server sent, which the rows added in the grid come
    /// after: an added row's index is this plus its place among them.
    pub fn fetched_rows(&self) -> usize {
        self.result.rows.len()
    }

    pub fn added_count(&self) -> usize {
        self.added.len()
    }

    /// Every row the grid draws: the fetched ones and the ones added after them.
    fn rows_total(&self) -> usize {
        self.fetched_rows() + self.added.len()
    }

    /// Add an empty row at the end of the grid and put the ring on its first
    /// column in view, which is its display index. `None` where nothing can be
    /// inserted: no edit target, rows awaiting the stale-rows prompt, or a mode
    /// below Read-write.
    pub fn add_row(&mut self) -> Option<usize> {
        if self.unconfirmed || self.mode < Mode::ReadWrite || self.result.edit.is_none() {
            return None;
        }
        self.added.push(AddedRow { cells: Vec::new() });
        let row = self.fetched_rows() + self.added.len() - 1;
        self.set_active(row, self.view.first().copied().unwrap_or(0));
        Some(row)
    }

    fn column_type(&self, col: usize) -> Option<&str> {
        self.result.columns.get(col)?.data_type.as_deref()
    }

    /// The cell's own type where the result types each cell (a MongoDB
    /// field holds whatever each document put there), else its column's.
    fn cell_type(&self, row: usize, col: usize) -> Option<&str> {
        self.result.cell_type(row, col)
    }

    fn is_numeric_column(&self, col: usize) -> bool {
        self.numeric.get(col).copied().unwrap_or(false)
    }

    /// Whether the cell menu offers each of the three staged values. Written
    /// here rather than read off the menu, so the gating is testable without a
    /// window: a menu is the one thing in the grid a test cannot open.
    ///
    /// Two of them are offered where nothing is known, and the third is not.
    /// A `NULL` or an empty string the column refuses is an error the server
    /// gives back on apply, which is a truthful answer; `DEFAULT` without a
    /// default is a keyword the statement cannot even carry.
    pub fn offers_null(&self, col: usize) -> bool {
        !self.not_nullable.contains(&col)
    }

    /// Never on a number, where the empty string is not a value at all — it
    /// fails on Postgres and is silently coerced to `0` on MySQL.
    pub fn offers_empty(&self, col: usize) -> bool {
        !self.is_numeric_column(col)
    }

    pub fn offers_default(&self, col: usize) -> bool {
        self.has_default.contains(&col)
    }

    /// The row's table and its whole primary key, named and valued, or nothing.
    ///
    /// The same question [`ResultGrid::editable`] asks, answered for a whole row
    /// instead of one cell, because deleting a row and editing a cell of it need
    /// exactly the same thing: a predicate that reaches this row and no other.
    /// `None` where the result traces to no table, where the index has outlived
    /// the rows, and where any key column came back NULL — `=` does not find a
    /// NULL, so a predicate built from one reaches nothing.
    /// [`StepRow::Fetched`] of fetched row `row`: its key values as fetched,
    /// and the type of each key cell.
    fn fetched_identity(&self, row: usize) -> Option<StepRow> {
        let (_, _, keys, _) = self.row_key(row)?;
        let edit = self.result.edit.as_ref()?;
        let types = edit
            .keys
            .iter()
            .map(|&col| self.cell_type(row, col).map(str::to_string))
            .collect();
        Some(StepRow::Fetched(keys, types))
    }

    pub fn row_key(&self, row: usize) -> Option<RowKey> {
        let edit = self.result.edit.as_ref()?;
        if row >= self.result.rows.len() {
            return None;
        }
        let (keys, null_keys) = self.key_values(edit, row)?;
        Some((edit.schema.clone(), edit.table.clone(), keys, null_keys))
    }

    /// Why the result's rows cannot be written back, when the engine said.
    pub fn read_only_reason(&self) -> Option<&str> {
        self.result.read_only_reason.as_deref()
    }

    /// What a new row of this grid's own is written into: where its rows are
    /// written back to, and each column that names, typed as the first row's
    /// cell is. `None` where its rows are written back nowhere. Whether the
    /// target takes inserts at all is the profile's to say
    /// (`Session::query_insert_target`): the grid caches its engine alone,
    /// not the driver that read its rows.
    pub fn insert_target(&self) -> Option<InsertTarget> {
        let edit = self.result.edit.as_ref()?;
        let columns = edit
            .columns
            .iter()
            .enumerate()
            .filter_map(|(col, name)| {
                Some((
                    name.clone()?,
                    self.cell_type(0, col).unwrap_or_default().to_string(),
                ))
            })
            .collect();
        Some((edit.schema.clone(), edit.table.clone(), columns))
    }

    /// Open an input on a cell. `false` when the cell is not editable, and
    /// nothing at all happens then: the notice belongs to `main.rs`.
    pub fn begin_edit(&mut self, row: usize, col: usize) -> bool {
        if self.unconfirmed || !self.editable(row, col) {
            return false;
        }
        // Its line breaks would be gone from the input, and the text left
        // would be staged as a change. The text editor takes it.
        if spans_lines(&self.edit_seed(row, col)) {
            return false;
        }
        self.editing = Some(Editing {
            row,
            col,
            input: None,
        });
        true
    }

    /// Abandon the open input, leaving nothing behind.
    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// Record a new value for a cell. `false` when the cell is not editable, in
    /// which case nothing is recorded.
    pub fn set_pending(&mut self, row: usize, col: usize, value: NewValue) -> bool {
        if self.unconfirmed || !self.editable(row, col) {
            return false;
        }
        // Before the no-op test below: an added cell has no fetched value to
        // equal, so a NULL staged there would read as one already held.
        if let Some(index) = self.added_index(row) {
            let staged = self.set_added(index, col, value);
            if staged {
                self.forget_failure(row);
            }
            return staged;
        }
        // The row's failure mark goes only once the value is taken: a refused
        // one leaves the row as unsent as it was.
        let value = if self.binary_seed_returned(row, col, &value) {
            if !self.out_in_send(row, col) {
                self.forget_failure(row);
                self.pending
                    .retain(|edit| (edit.row, edit.col) != (row, col));
                return true;
            }
            // Out in a Row send, the value as fetched is an edit (below), and
            // it is what the cell holds, not its seed read again by the form:
            // a seed the form could not show is the server's spelling, and
            // text a binary column holds (SQLite keeps it) is that text.
            match self
                .cell(row, col)
                .and_then(|cell| self.engine.bytes_of(cell, usize::MAX))
            {
                Some(bytes) => NewValue::Bytes(bytes),
                None => value,
            }
        } else {
            let Ok(value) = self.staged(row, col, value) else {
                return false;
            };
            value
        };

        // An input seeds itself with the value as fetched, so opening an edit
        // and closing it without typing arrives here carrying the server's own
        // value back. That is not an edit, and recording it would write a
        // rendered value over the value it was rendered from. Nulling a cell
        // the server already left NULL is the same non-edit, which comparing
        // the absences rather than their renderings is what catches.
        //
        // `Default` is never that no-op: what the default resolves to is the
        // server's answer, so a cell already holding it is indistinguishable
        // from one that is not.
        //
        // A cell out in a Row send is the exception: its landing writes the
        // sent value into the row, so the value it was fetched as is an edit
        // then, and dropping it would leave the sent value showing with
        // nothing staged to put it back.
        if self.holds(row, col, &value) && !self.out_in_send(row, col) {
            self.forget_failure(row);
            self.pending
                .retain(|edit| (edit.row, edit.col) != (row, col));
            return true;
        }

        // The one mode gate behind every write the grid can start -- the input's
        // commit, `set_null`, and the double-click that reaches both. Below the
        // no-op above on purpose: closing an input without typing is not an edit,
        // and a Read-only connection should not be asked to raise its mode for it.
        if self.mode < Mode::ReadWrite {
            return false;
        }
        self.forget_failure(row);

        let shown = match &value {
            NewValue::Bytes(bytes) => Some(clip(&self.bytes_text(col, bytes)).into()),
            value => pending_shown(value),
        };
        match self
            .pending
            .iter_mut()
            .find(|edit| edit.row == row && edit.col == col)
        {
            Some(edit) => {
                edit.value = value;
                edit.shown = shown;
            }
            None => self.pending.push(PendingEdit {
                row,
                col,
                value,
                shown,
            }),
        }
        true
    }

    /// `value` as a cell stages it: on a binary cell, typed text read back to
    /// bytes by the column's form, or why it reads as none.
    fn staged(&self, row: usize, col: usize, value: NewValue) -> Result<NewValue, &'static str> {
        let NewValue::Value(text) = &value else {
            return Ok(value);
        };
        if !self.holds_binary(row, col) {
            return Ok(value);
        }
        let form = self.binary_form(col).ok_or(crate::i18n::t(
            "result_grid.binary_values_cannot_be_edited_on_this",
        ))?;
        let bytes = form.read(text, self.engine)?;
        match self.engine.binary_literal(&bytes) {
            Some(_) => Ok(NewValue::Bytes(bytes)),
            None => Err(crate::i18n::t(
                "result_grid.empty_bytes_cannot_be_written_on_this",
            )),
        }
    }

    /// Why `value` is not staged on a cell that is editable, when the reason
    /// is what it says rather than the mode or the cell.
    pub fn staging_refusal(
        &self,
        row: usize,
        col: usize,
        value: &NewValue,
    ) -> Option<&'static str> {
        if !self.editable(row, col) || self.binary_seed_returned(row, col, value) {
            return None;
        }
        self.staged(row, col, value.clone()).err()
    }

    /// Whether the open input holds text other than what it was seeded with.
    pub(crate) fn has_draft(&self, cx: &App) -> bool {
        self.editing.as_ref().is_some_and(|editing| {
            // Against the seed the input opened with, which a read landing
            // while it is open does not move.
            editing
                .input
                .as_ref()
                .is_some_and(|open| open.text(cx) != open.seed)
        })
    }

    /// What the open input holds would be refused by [`Self::staging_refusal`].
    pub(crate) fn commit_refusal(&self, cx: &App) -> Option<&'static str> {
        let editing = self.editing.as_ref()?;
        let text = editing.input.as_ref()?.text(cx);
        self.staging_refusal(editing.row, editing.col, &NewValue::Value(text))
    }

    /// Bytes as their column draws them: in the form it is parsed as, else
    /// as the driver spells them.
    fn bytes_text(&self, col: usize, bytes: &[u8]) -> String {
        self.parsed_as(col)
            .and_then(|form| form.show(bytes, false))
            .or_else(|| self.engine.bytes_text(bytes))
            .unwrap_or_else(|| hex::encode_upper(bytes))
    }

    /// [`Self::set_pending`] for the added row at `index` of `added`, which
    /// `editable` has already admitted. `Default` takes the cell back out: the
    /// server's default is what an untouched column gets.
    fn set_added(&mut self, index: usize, col: usize, value: NewValue) -> bool {
        // The one mode gate behind every write, as `set_pending`'s.
        if self.mode < Mode::ReadWrite {
            return false;
        }
        let Some(added) = self.added.get_mut(index) else {
            return false;
        };
        added.cells.retain(|(held, _)| *held != col);
        if value != NewValue::Default {
            added.cells.push((col, value));
        }
        true
    }

    /// Stage a value on a cell from outside the input, closing any input open
    /// over it. `false` when the cell is not editable, and nothing happens then.
    ///
    /// The one implementation behind every such gesture. The cell menu, the
    /// palette and the keystroke all dispatch the same action, so there is
    /// nothing here that can behave differently depending on which was used.
    pub fn stage(&mut self, row: usize, col: usize, value: NewValue) -> bool {
        if !self.set_pending(row, col, value) {
            return false;
        }
        // An input still holding the old text would commit it back on the next
        // `Enter`, over the value that was just asked for.
        if self
            .editing
            .as_ref()
            .is_some_and(|editing| (editing.row, editing.col) == (row, col))
        {
            self.editing = None;
        }
        true
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.added.is_empty() || !self.marked.is_empty()
    }

    /// Whether the draft holds a change that is no staged cell: a row added or
    /// a row marked for deletion. What wording that says "edits" for cells
    /// alone asks, to say "changes" instead.
    pub fn holds_rows(&self) -> bool {
        !self.added.is_empty() || !self.marked.is_empty()
    }

    /// The size of the draft: the cells staged on fetched rows, the rows added
    /// and the rows marked, each counted once.
    pub fn pending_count(&self) -> usize {
        self.pending.len() + self.added_count() + self.marked_count()
    }

    pub fn marked_count(&self) -> usize {
        self.marked.len()
    }

    pub fn is_marked(&self, row: usize) -> bool {
        self.marked.contains(&row)
    }

    /// Toggle the deletion mark of the rows picked, an added row among them
    /// being removed instead (it was never on the server). Then, when every
    /// fetched row picked is marked they are unmarked, otherwise each unmarked
    /// one is marked. A newly marked row drops its staged cells, which
    /// unmarking does not bring back: only its `DELETE` is sent.
    ///
    /// `false`, with nothing changed, when the mode is below Read-write, the
    /// rows await the stale-rows prompt, nothing was picked, or a fetched row
    /// picked cannot be named by its key: a `DELETE` of it would reach another
    /// row or none.
    pub fn toggle_marks(&mut self, rows: &[usize]) -> bool {
        if self.unconfirmed
            || self.mode < Mode::ReadWrite
            || self.result.edit.is_none()
            || rows.is_empty()
        {
            return false;
        }
        let fetched = self.fetched_rows();
        let picked: std::collections::BTreeSet<usize> = rows.iter().copied().collect();
        if picked
            .iter()
            .any(|&row| row < fetched && self.row_key(row).is_none())
        {
            return false;
        }
        // Highest first: each removal moves the added rows after it down one.
        for &row in picked.iter().rev().filter(|&&row| row >= fetched) {
            if row - fetched < self.added.len() {
                self.added.remove(row - fetched);
            }
        }
        let rows_left = self.rows_total();
        if picked.iter().any(|&row| row >= fetched) {
            // The ring, the selection and an open input may name a row that is
            // gone or now another's.
            self.editing = None;
            self.clear_row_selection();
            self.selected_row = None;
            if let Some((row, col)) = self.active
                && row >= rows_left
            {
                self.active = rows_left.checked_sub(1).map(|row| (row, col));
            }
        }
        let fetched_picked: Vec<usize> = picked.into_iter().filter(|&row| row < fetched).collect();
        if self.all_marked(&fetched_picked) {
            for row in &fetched_picked {
                self.marked.remove(row);
            }
        } else {
            for row in fetched_picked {
                if self.marked.insert(row) {
                    self.discard_row(row);
                }
            }
        }
        true
    }

    /// Whether every one of fetched `rows` is marked, which is when
    /// [`Self::toggle_marks`] takes their marks back rather than adding them.
    fn all_marked(&self, rows: &[usize]) -> bool {
        rows.iter().all(|row| self.marked.contains(row))
    }

    /// The `DELETE` each marked row is written as, in grid order, each named by
    /// the key it was fetched with. A row whose key cannot be read is left out,
    /// which `toggle_marks` never lets be marked; the caller compares the count
    /// with [`Self::marked_count`].
    pub fn draft_deletes(&self) -> Vec<crate::sql::DraftDelete> {
        self.deletable()
            .into_iter()
            .map(|(_, delete)| delete)
            .collect()
    }

    /// [`Self::draft_deletes`] with the row each `DELETE` is written for.
    fn deletable(&self) -> Vec<(usize, crate::sql::DraftDelete)> {
        self.marked
            .iter()
            .filter_map(|&row| Some((row, self.draft_delete(row)?)))
            .collect()
    }

    /// The `DELETE` of each of `rows`, as a marked row's is written, for a
    /// Delete row over several selected rows. `None` when any of them cannot
    /// be named by its key: deleting the rest would be a subset of what was
    /// asked.
    pub(crate) fn deletes_of(&self, rows: &[usize]) -> Option<Vec<crate::sql::DraftDelete>> {
        rows.iter().map(|&row| self.draft_delete(row)).collect()
    }

    fn draft_delete(&self, row: usize) -> Option<crate::sql::DraftDelete> {
        let (schema, table, keys, null_keys) = self.row_key(row)?;
        Some(crate::sql::DraftDelete {
            schema,
            table,
            keys,
            null_keys,
            types: self.row_types(row),
        })
    }

    /// The change after the ring in reading order (before it, when `back`),
    /// wrapping at either end: each staged cell, each marked row at its first
    /// column and each added row at its first touched column. Reading order
    /// rather than edit order: the walk should move through the grid the way
    /// the eye does.
    fn pending_beside(&self, back: bool) -> Option<(usize, usize)> {
        let fetched = self.fetched_rows();
        // A row with no cell of its own to stop on stops on the first column
        // drawn, as `add_row` puts it: column 0 may be hidden, and stepping
        // to an edit shows its column.
        let drawn = self.view.first().copied().unwrap_or(0);
        let mut cells: Vec<_> = self
            .pending
            .iter()
            .map(|edit| (edit.row, edit.col))
            .chain(self.marked.iter().map(|&row| (row, drawn)))
            .chain(self.added.iter().enumerate().map(|(place, added)| {
                let first = added.cells.iter().map(|(col, _)| *col).min();
                (fetched + place, first.unwrap_or(drawn))
            }))
            .collect();
        cells.sort_unstable();
        let found = self.active.and_then(|here| match back {
            false => cells.iter().find(|&&cell| cell > here),
            true => cells.iter().rev().find(|&&cell| cell < here),
        });
        found
            .or(match back {
                false => cells.first(),
                true => cells.last(),
            })
            .copied()
    }

    /// Back to exactly what the server returned.
    pub fn discard_pending(&mut self) {
        self.pending.clear();
        self.added.clear();
        self.marked.clear();
        self.editing = None;
        self.send_failure = None;
    }

    /// Whether `(row, col)` already holds `value`, so that staging it would
    /// change nothing ([`Self::set_pending`]).
    fn holds(&self, row: usize, col: usize, value: &NewValue) -> bool {
        match value {
            NewValue::Value(value) => self.cell(row, col) == Some(value.as_ref()),
            NewValue::Bytes(bytes) => self
                .cell(row, col)
                .and_then(|cell| self.engine.bytes_of(cell, usize::MAX))
                .is_some_and(|held| held == *bytes),
            // A missing field is not a null, so nulling one is an edit.
            NewValue::Null => self.cell(row, col).is_none() && !self.missing(row, col),
            NewValue::Default => false,
        }
    }

    /// Drops the failure mark when it is `row`'s.
    fn forget_failure(&mut self, row: usize) {
        self.send_failure.take_if(|(marked, _)| *marked == row);
    }

    /// [`Self::pending_cells`] of every fetched row that has any, in row
    /// order, read in one pass over the draft rather than one per row.
    pub fn pending_by_row(&self) -> Vec<(usize, Vec<(usize, NewValue)>)> {
        let mut rows = std::collections::BTreeMap::<usize, Vec<_>>::new();
        for edit in &self.pending {
            rows.entry(edit.row)
                .or_default()
                .push((edit.col, edit.value.clone()));
        }
        rows.into_iter()
            .filter(|(row, _)| *row < self.result.rows.len())
            .collect()
    }

    /// The staged edits of `row`, by column, as a send carries them.
    pub fn pending_cells(&self, row: usize) -> Vec<(usize, NewValue)> {
        self.pending
            .iter()
            .filter(|edit| edit.row == row)
            .map(|edit| (edit.col, edit.value.clone()))
            .collect()
    }

    /// Removes from `row` only the staged edits whose column and value are in
    /// `sent`: an edit staged after `sent` was taken, or staged again with
    /// another value, stays. The row's failure mark goes with them: it was sent.
    pub fn clear_sent(&mut self, row: usize, sent: &[(usize, NewValue)]) {
        self.forget_failure(row);
        self.pending.retain(|edit| {
            edit.row != row
                || !sent
                    .iter()
                    .any(|(col, value)| *col == edit.col && *value == edit.value)
        });
    }

    /// Puts the cells of `row` a kept apply wrote into the row as sent: with
    /// edits left, the rows are not read again, and a cell still showing its
    /// old value would compare the next apply's re-read against it, and take
    /// an edit back to that value for no edit at all ([`Self::holds`]).
    // The fallback for a row the apply could not read back: a `DEFAULT` has
    // no value to put here and keeps the old one, and a value the server
    // stores otherwise keeps what was sent, until the rows are read again.
    pub fn write_sent(&mut self, row: usize, sent: &[(usize, NewValue)]) {
        let texts: Vec<(usize, Option<String>)> = sent
            .iter()
            .filter_map(|(col, value)| match value {
                NewValue::Value(text) => Some((*col, Some(text.to_string()))),
                NewValue::Null => Some((*col, None)),
                NewValue::Bytes(bytes) => {
                    self.engine.bytes_text(bytes).map(|text| (*col, Some(text)))
                }
                NewValue::Default => None,
            })
            .collect();
        let edits: Vec<(usize, Option<&str>)> = texts
            .iter()
            .map(|(col, text)| (*col, text.as_deref()))
            .collect();
        if !edits.is_empty()
            && let Some(held) = Arc::make_mut(&mut self.result).rows.get_mut(row)
        {
            held.replace(&edits);
            self.replaced += 1;
        }
    }

    /// Marks the cells of `row` in `sent` as out in a Row send, until
    /// [`Self::end_send`]. `Workspace::save_row` is the caller, once the send
    /// is running.
    pub fn begin_send(&mut self, row: usize, sent: &[(usize, NewValue)]) {
        let cols = sent.iter().map(|(col, _)| *col).collect();
        self.sending = Some((self.rows_id, row, cols));
    }

    /// The row a Row send is out for. `None` when none is, or when the rows it
    /// was taken from have been replaced or reordered since.
    pub fn sending_row(&self) -> Option<usize> {
        self.sending
            .as_ref()
            .filter(|(rows_id, _, _)| *rows_id == self.rows_id)
            .map(|(_, row, _)| *row)
    }

    /// Whether `(row, col)` is a cell [`Self::begin_send`] marked as out.
    fn out_in_send(&self, row: usize, col: usize) -> bool {
        self.sending_row() == Some(row)
            && self
                .sending
                .as_ref()
                .is_some_and(|(_, _, cols)| cols.contains(&col))
    }

    /// Ends the Row send [`Self::begin_send`] marked. `written` is whether the
    /// server took the `UPDATE`. Where it did not, the row still holds what it
    /// was fetched as, so a cell put back to that value while it was out is no
    /// edit any more and is dropped, as [`Self::set_pending`] drops one then.
    pub fn end_send(&mut self, written: bool) {
        let Some((rows_id, row, cols)) = self.sending.take() else {
            return;
        };
        if written || rows_id != self.rows_id {
            return;
        }
        let put_back: Vec<usize> = self
            .pending
            .iter()
            .filter(|edit| {
                edit.row == row
                    && cols.contains(&edit.col)
                    && self.holds(row, edit.col, &edit.value)
            })
            .map(|edit| edit.col)
            .collect();
        self.pending
            .retain(|edit| edit.row != row || !put_back.contains(&edit.col));
    }

    /// `row`'s edits as the one `UPDATE` a Row-mode send writes, `None` when
    /// the row has none or dbdelve cannot name it by its key
    /// (`pending_updates` drops such a row too). `Workspace::save_row` is the
    /// caller.
    pub fn pending_row(&self, row: usize) -> Option<PendingRow> {
        self.pending_rows(|edited| edited == row).pop()
    }

    /// Whether `row` holds a staged edit: what Save asks to choose the row it
    /// sends, the ring's before any other.
    pub fn row_has_pending(&self, row: usize) -> bool {
        self.pending.iter().any(|edit| edit.row == row)
    }

    /// The row edited first, the row Save sends when the ring is not on an
    /// edited one.
    pub fn first_pending_row(&self) -> Option<usize> {
        self.pending.first().map(|edit| edit.row)
    }

    /// The row a Row view sends next, whether Save asks or an action that would
    /// leave the rows does: the ring's when it holds edits, else the one edited
    /// first. `None` when nothing is staged.
    pub fn row_to_send(&self) -> Option<usize> {
        self.active()
            .map(|(row, _)| row)
            .filter(|row| self.row_has_pending(*row))
            .or_else(|| self.first_pending_row())
    }

    /// Whether `(row, col)` holds a staged edit [`Self::discard_cell`] may
    /// drop: not an added row's, which has no fetched value to return to, and
    /// not one out in a Row send, which keeps its value until the server
    /// answers.
    pub fn can_revert(&self, row: usize, col: usize) -> bool {
        self.added_index(row).is_none()
            && !self.out_in_send(row, col)
            && self.pending_at(row, col).is_some()
    }

    /// Drops `(row, col)`'s staged edit and an input open on it, leaving the
    /// row's other edits. A refused row keeps its mark while any edit of it
    /// remains: the message says why the server refused what is still staged.
    pub fn discard_cell(&mut self, row: usize, col: usize) -> bool {
        if !self.can_revert(row, col) {
            return false;
        }
        self.pending
            .retain(|edit| (edit.row, edit.col) != (row, col));
        if !self.row_has_pending(row) {
            self.forget_failure(row);
        }
        if self
            .editing
            .as_ref()
            .is_some_and(|editing| (editing.row, editing.col) == (row, col))
        {
            self.editing = None;
        }
        true
    }

    /// Drops every staged edit of `row` and an input open on it, leaving the
    /// other rows' edits. For a row the server no longer has, or one whose
    /// relation is read again.
    pub fn discard_row(&mut self, row: usize) {
        self.forget_failure(row);
        self.pending.retain(|edit| edit.row != row);
        if self
            .editing
            .as_ref()
            .is_some_and(|editing| editing.row == row)
        {
            self.editing = None;
        }
    }

    #[cfg(test)]
    pub fn replace_row(&mut self, row: usize, fetched: db::Row) -> bool {
        self.replace_row_with_types(row, fetched, Vec::new(), None)
    }

    /// Swaps the values and per-cell types of `row` for what the server now
    /// holds. The caller clears the edits it sent.
    fn replace_row_with_types(
        &mut self,
        row: usize,
        fetched: db::Row,
        types: Vec<&'static str>,
        ambiguous_json: Option<bool>,
    ) -> bool {
        if self
            .result
            .rows
            .get(row)
            .is_none_or(|held| held.len() != fetched.len())
        {
            return false;
        }
        let result = Arc::make_mut(&mut self.result);
        let rows = result.rows.len();
        result.rows[row] = fetched;
        if !types.is_empty() {
            result.cell_types.resize_with(rows, Vec::new);
            result.cell_types[row] = types;
        }
        // One row says nothing about the types in the other rows.
        result.ambiguous_json = match (result.ambiguous_json, ambiguous_json) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
        self.replaced += 1;
        self.forget_failure(row);
        // A value may now be longer or shorter than the width fitted to it.
        self.refit_from_the_top();
        true
    }

    /// Puts the one row `read` holds, a read-back of `row` after `sent` was
    /// written to it, where `row` stands: the read is the table's `SELECT *`,
    /// so each of the grid's columns takes the read's column of the same real
    /// name, including its type tag. `false`, with nothing changed, when the
    /// read is not one row, loses type tags, or omits a shown column except
    /// for an unchanged, absent field of a tagged document.
    ///
    /// A row named by every value is read back by the values it was sent, and
    /// a trigger that stored others leaves that read finding another row that
    /// already held them: such a row is placed only when the read holds
    /// exactly the row as sent.
    pub fn place_read_back(
        &mut self,
        row: usize,
        read: &db::QueryResult,
        sent: &[(usize, NewValue)],
    ) -> bool {
        let ([fetched], Some(edit), Some(held)) = (
            read.rows.as_slice(),
            &self.result.edit,
            self.result.rows.get(row),
        ) else {
            return false;
        };
        if fetched.len() != read.columns.len() {
            return false;
        }
        let read_types = match read.cell_types.as_slice() {
            [] if self.result.cell_types.get(row).is_none_or(Vec::is_empty) => None,
            [types] if types.len() == fetched.len() => Some(types),
            _ => return false,
        };
        let documents = self.engine.syntax() == db::Syntax::Mongo;
        let mut cells: Vec<db::Cell> = Vec::with_capacity(self.result.columns.len());
        let mut types = Vec::new();
        for (col, column) in self.result.columns.iter().enumerate() {
            let name = match edit.columns.get(col) {
                Some(Some(name)) => name,
                _ if documents => &column.name,
                _ => return false,
            };
            let mut found = read
                .columns
                .iter()
                .enumerate()
                .filter(|(_, read)| &read.name == name);
            match (found.next(), found.next()) {
                (Some((at, _)), None) => {
                    if let Some(read_types) = read_types {
                        if documents && read_types[at] == db::MISSING && edit.keys.contains(&col) {
                            return false;
                        }
                        types.push(read_types[at]);
                    }
                    cells.push(fetched.get(at).map(str::to_owned));
                }
                (None, None)
                    if documents
                        && read_types.is_some()
                        && self.result.missing(row, col)
                        && !edit.keys.contains(&col)
                        && !sent.iter().any(|(sent, _)| *sent == col) =>
                {
                    cells.push(None);
                    types.push(db::MISSING);
                }
                _ => return false,
            }
        }
        if matches!(edit.row_match, db::RowMatch::EveryColumn { .. }) {
            let as_sent = cells.iter().enumerate().all(|(col, cell)| {
                let expected = match sent.iter().find(|(sent, _)| *sent == col) {
                    Some((_, NewValue::Value(text))) => Some(text.to_string()),
                    Some((_, NewValue::Null)) => None,
                    Some((_, NewValue::Bytes(bytes))) => match self.engine.bytes_text(bytes) {
                        Some(text) => Some(text),
                        None => return false,
                    },
                    Some((_, NewValue::Default)) => return false,
                    None => held.get(col).map(str::to_owned),
                };
                *cell == expected
            });
            if !as_sent {
                return false;
            }
        }
        match db::Row::try_from(cells) {
            Ok(placed) => self.replace_row_with_types(row, placed, types, read.ambiguous_json),
            Err(_) => false,
        }
    }

    /// One entry per changed row, in the order the rows were first edited, with
    /// every changed column of that row in a single `SET`.
    ///
    /// A row whose key is not fully readable is dropped rather than guessed at:
    /// a `NULL` in a key column, or a key column the result set does not carry,
    /// leaves dbdelve unable to name the row.
    pub fn pending_updates(&self) -> Vec<PendingRow> {
        self.pending_rows(|_| true)
    }

    /// [`Self::pending_updates`] over the rows `wanted` names.
    fn pending_rows(&self, wanted: impl Fn(usize) -> bool) -> Vec<PendingRow> {
        self.pending_rows_with_row(wanted)
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }

    /// [`Self::pending_rows`] with the grid row each `UPDATE` is written for.
    fn pending_rows_with_row(&self, wanted: impl Fn(usize) -> bool) -> Vec<(usize, PendingRow)> {
        let Some(edit) = &self.result.edit else {
            return Vec::new();
        };

        self.pending_edits_by_row(wanted)
            .into_iter()
            .filter_map(|(row, edits)| {
                let sets: Vec<(String, NewValue)> = edits
                    .iter()
                    .filter_map(|pending| {
                        let name = edit.columns.get(pending.col)?.clone()?;
                        Some((name, pending.value.clone()))
                    })
                    .collect();
                if sets.is_empty() {
                    return None;
                }
                let (keys, null_keys) = self.key_values(edit, row)?;
                Some((
                    row,
                    PendingRow {
                        schema: edit.schema.clone(),
                        table: edit.table.clone(),
                        sets,
                        keys,
                        null_keys,
                        update: edit.update,
                        types: self.row_types(row),
                        held: edits
                            .iter()
                            .filter_map(|pending| {
                                let name = edit.columns.get(pending.col)?.clone()?;
                                Some((name, self.cell(row, pending.col)?.to_string()))
                            })
                            .collect(),
                    },
                ))
            })
            .collect()
    }

    /// The staged edits of the rows `wanted` names, grouped by row in the order
    /// the rows were first edited, in one pass over the staged cells.
    fn pending_edits_by_row(
        &self,
        wanted: impl Fn(usize) -> bool,
    ) -> Vec<(usize, Vec<&PendingEdit>)> {
        let mut places: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        let mut groups: Vec<(usize, Vec<&PendingEdit>)> = Vec::new();
        for edit in self.pending.iter().filter(|edit| wanted(edit.row)) {
            let place = *places.entry(edit.row).or_insert_with(|| {
                groups.push((edit.row, Vec::new()));
                groups.len() - 1
            });
            groups[place].1.push(edit);
        }
        groups
    }

    /// The edit target's key columns by their real names: what a marked row is
    /// found by, and what the key check of a draft's `DELETE`s reads.
    pub fn key_columns(&self) -> Vec<String> {
        let Some(edit) = &self.result.edit else {
            return Vec::new();
        };
        edit.keys
            .iter()
            .filter_map(|&col| edit.columns.get(col)?.clone())
            .collect()
    }

    /// The `INSERT` each added row is written as: its touched cells by real
    /// column name in column order, `NULL` as `None`, and the types the writers
    /// spell a literal by. `Err` carries the display index of the first added
    /// row with no touched cell, which has nothing to insert: a row of nothing
    /// is `DEFAULT VALUES`, and no engine's draft writes that.
    pub(crate) fn draft_inserts(&self) -> Result<Vec<crate::sql::DraftInsert>, usize> {
        let Some(edit) = &self.result.edit else {
            return Ok(Vec::new());
        };
        self.added
            .iter()
            .enumerate()
            .map(|(index, added)| {
                let row = self.fetched_rows() + index;
                let mut cells: Vec<(usize, String, Option<String>)> = added
                    .cells
                    .iter()
                    .filter_map(|(col, value)| {
                        let name = edit.columns.get(*col)?.clone()?;
                        let value = match value {
                            NewValue::Value(value) => Some(value.to_string()),
                            NewValue::Null => None,
                            NewValue::Default => return None,
                            // Never staged here: an added row's binary cell
                            // is read-only (`bytes_refusal`).
                            NewValue::Bytes(_) => return None,
                        };
                        Some((*col, name, value))
                    })
                    .collect();
                if cells.is_empty() {
                    return Err(row);
                }
                cells.sort_by_key(|(col, _, _)| *col);
                Ok(crate::sql::DraftInsert {
                    schema: edit.schema.clone(),
                    table: edit.table.clone(),
                    columns: cells
                        .into_iter()
                        .map(|(_, name, value)| (name, value))
                        .collect(),
                    types: self.row_types(row),
                })
            })
            .collect()
    }

    /// The rows [`Self::pending_rows_with_row`] writes an `UPDATE` for, in its
    /// order, without building the statements' parts: a row is left out when no
    /// staged cell is a named column or its key cannot be read.
    fn updated_rows(&self) -> Vec<usize> {
        let Some(edit) = &self.result.edit else {
            return Vec::new();
        };
        self.pending_edits_by_row(|_| true)
            .into_iter()
            .filter(|(row, edits)| {
                edits
                    .iter()
                    .any(|pending| edit.columns.get(pending.col).is_some_and(Option::is_some))
                    && self.key_values(edit, *row).is_some()
            })
            .map(|(row, _)| row)
            .collect()
    }

    /// The row each statement of the draft's batch is written for, in the order
    /// [`crate::sql::draft_batch`] writes them: the marks, then the edited
    /// rows, then the added rows. Read from the sequences [`Self::draft_deletes`],
    /// [`Self::pending_updates`] and [`Self::draft_inserts`] read, so the n-th
    /// statement of the batch is the n-th entry here whichever rows each of
    /// them leaves out.
    pub(crate) fn draft_order(&self) -> Vec<DraftRow> {
        let marked = self
            .deletable()
            .into_iter()
            .map(|(row, _)| DraftRow::Marked(row));
        let updated = self.updated_rows().into_iter().map(DraftRow::Updated);
        let added = (0..self.added.len()).map(DraftRow::Added);
        marked.chain(updated).chain(added).collect()
    }

    /// The identity of each statement of the draft's batch, in the order
    /// [`Self::draft_order`] gives them, taken now so it still names the row
    /// after a sort in memory has moved it.
    #[cfg(test)]
    pub(crate) fn draft_identities(&self) -> Vec<StepRow> {
        self.identities_of(self.draft_order())
    }

    /// [`Self::draft_identities`] for an order already taken, so a caller that
    /// holds one does not build it twice.
    pub(crate) fn identities_of(&self, order: Vec<DraftRow>) -> Vec<StepRow> {
        order
            .into_iter()
            .filter_map(|row| match row {
                DraftRow::Marked(row) | DraftRow::Updated(row) => self.fetched_identity(row),
                DraftRow::Added(place) => Some(StepRow::Added(place)),
            })
            .collect()
    }

    /// Takes the rows of `applied` out of the draft: each marked or edited
    /// document found by the key values it was fetched with, so a sort in
    /// memory while the apply was out cannot point it at another row, and each
    /// added row by its place among the added rows. An added row is never moved
    /// by a sort, and inserts run last and in order, so the ones that applied
    /// are a prefix of them; the review holds the grid against staging while an
    /// apply is out, so no row was added or removed since the places were
    /// taken. What `applied` does not name stays.
    pub(crate) fn drop_applied(&mut self, applied: &[StepRow]) {
        let fetched: std::collections::HashSet<&StepRow> = applied
            .iter()
            .filter(|step| matches!(step, StepRow::Fetched(..)))
            .collect();
        // Only a marked row or one holding staged cells is in the draft.
        let drafted: std::collections::BTreeSet<usize> = self
            .marked
            .iter()
            .copied()
            .chain(self.pending.iter().map(|edit| edit.row))
            .collect();
        let mut dropped: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for row in drafted {
            if self
                .fetched_identity(row)
                .is_some_and(|identity| fetched.contains(&identity))
            {
                self.marked.remove(&row);
                self.forget_failure(row);
                dropped.insert(row);
            }
        }
        if !dropped.is_empty() {
            // `Self::discard_row` for each row, with one pass over the cells.
            self.pending.retain(|edit| !dropped.contains(&edit.row));
            if self
                .editing
                .as_ref()
                .is_some_and(|editing| dropped.contains(&editing.row))
            {
                self.editing = None;
            }
        }
        let mut places: Vec<usize> = applied
            .iter()
            .filter_map(|step| match step {
                StepRow::Added(place) => Some(*place),
                StepRow::Fetched(..) => None,
            })
            .filter(|place| *place < self.added.len())
            .collect();
        places.sort_unstable();
        places.dedup();
        // Highest first: each removal moves the added rows after it down one.
        for place in places.iter().rev() {
            self.added.remove(*place);
        }
        if !places.is_empty() {
            // The ring, the selection and an open input may name a row that is
            // gone or now another's, as when Delete row removes an added row.
            self.editing = None;
            self.clear_row_selection();
            self.selected_row = None;
            let rows_left = self.rows_total();
            if let Some((row, col)) = self.active
                && row >= rows_left
            {
                self.active = rows_left.checked_sub(1).map(|row| (row, col));
            }
        }
    }

    /// What the row is called in what an apply says of it: its key's terms as
    /// `name = value`, `name IS NULL` for a NULL a row named by every value
    /// holds, at most three and then an ellipsis. `None` where the key cannot
    /// be read, as [`Self::row_key`] is.
    pub(crate) fn row_label(&self, row: usize) -> Option<String> {
        let edit = self.result.edit.as_ref()?;
        if row >= self.result.rows.len() {
            return None;
        }
        let every_column = matches!(edit.row_match, db::RowMatch::EveryColumn { .. });
        let mut terms = Vec::new();
        for &col in &edit.keys {
            let name = edit.columns.get(col)?.as_ref()?;
            terms.push(match self.cell(row, col) {
                Some(value) => format!("{name} = {value}"),
                None if every_column => format!("{name} IS NULL"),
                None => return None,
            });
        }
        let more = terms.len() > 3;
        terms.truncate(3);
        if more {
            terms.push("\u{2026}".into());
        }
        Some(terms.join(", "))
    }

    /// The row as it was fetched, by value: every result column that is a real
    /// column of the edit target, under that column's name. What the apply
    /// compares the row's re-read with, so it must not move with the rows if
    /// they are sorted while a review is open.
    ///
    /// A document's re-read is the whole document, so on a document store
    /// every result column is one of its fields and is held under its own
    /// name, a field no write may name (`$set`, `a.b`, the empty name)
    /// included: left out, the document would never compare whole.
    pub(crate) fn fetched_cells(&self, row: usize) -> Vec<db::FetchedCell> {
        let Some(edit) = &self.result.edit else {
            return Vec::new();
        };
        let documents = self.engine.syntax() == db::Syntax::Mongo;
        edit.columns
            .iter()
            .enumerate()
            .filter_map(|(col, name)| {
                let column = match name {
                    Some(name) => name.clone(),
                    None if documents => self.result.columns.get(col)?.name.clone(),
                    None => return None,
                };
                Some(db::FetchedCell {
                    column,
                    text: self.cell(row, col).map(str::to_owned),
                    cell_type: self
                        .result
                        .cell_types
                        .get(row)
                        .and_then(|types| types.get(col))
                        .map(|tag| (*tag).to_owned()),
                    column_type: self.column_type(col).map(str::to_owned),
                })
            })
            .collect()
    }

    /// Each edit target column's real name against the type the result gave
    /// its cell in `row`, for the writers that spell a literal by its type.
    pub fn row_types(&self, row: usize) -> Vec<(String, String)> {
        let Some(edit) = &self.result.edit else {
            return Vec::new();
        };
        edit.columns
            .iter()
            .enumerate()
            .filter_map(|(col, name)| Some((name.clone()?, self.cell_type(row, col)?.to_string())))
            .collect()
    }

    /// The row's key columns, named and carrying the value the server sent,
    /// and apart from them the columns that were NULL. `None` if any key is
    /// missing, which is what refuses the whole row: a NULL is missing from a
    /// unique key, where `=` would not find it, and is a value to match in a
    /// row named by every column.
    fn key_values(&self, edit: &EditTarget, row: usize) -> Option<KeyValues> {
        let every_column = matches!(edit.row_match, db::RowMatch::EveryColumn { .. });
        let mut keys = Vec::new();
        let mut null_keys = Vec::new();
        for &col in &edit.keys {
            let name = edit.columns.get(col)?.clone()?;
            match self.cell(row, col) {
                Some(value) => keys.push((name, value.to_string())),
                None if every_column && row < self.result.rows.len() => null_keys.push(name),
                None => return None,
            }
        }
        Some((keys, null_keys))
    }

    fn pending_at(&self, row: usize, col: usize) -> Option<&PendingEdit> {
        self.pending
            .iter()
            .find(|edit| edit.row == row && edit.col == col)
    }

    pub fn pending_value(&self, row: usize, col: usize) -> Option<&NewValue> {
        if let Some(index) = self.added_index(row) {
            let added = self.added.get(index)?;
            return added
                .cells
                .iter()
                .find(|(held, _)| *held == col)
                .map(|(_, value)| value);
        }
        self.pending_at(row, col).map(|edit| &edit.value)
    }

    /// What an input opened on the cell starts out holding: the whole value,
    /// not the clipped one, since this is the value being changed. A NULL
    /// seeds as the empty string because that is the only thing an input can
    /// hold; typing one back is the `SetNull` action's job, not the input's
    /// (spec §3). Either keyword seeds empty for the same reason.
    ///
    /// A binary column parsed as text or base64 seeds the whole value in that
    /// form, which is what committing it reads back.
    pub fn edit_seed(&self, row: usize, col: usize) -> Cow<'_, str> {
        match self.pending_value(row, col) {
            Some(NewValue::Value(value)) => Cow::Borrowed(value),
            Some(NewValue::Bytes(bytes)) => Cow::Owned(self.bytes_text(col, bytes)),
            Some(NewValue::Null | NewValue::Default) => Cow::Borrowed(""),
            None => self.fetched_seed(row, col),
        }
    }

    /// [`Self::edit_seed`] of the value as fetched.
    fn fetched_seed(&self, row: usize, col: usize) -> Cow<'_, str> {
        let value = self.cell(row, col).unwrap_or_default();
        self.parsed_as(col)
            .filter(|_| self.holds_binary(row, col))
            .and_then(|form| form.show(&self.engine.bytes_of(value, usize::MAX)?, false))
            .map_or(Cow::Borrowed(value), Cow::Owned)
    }

    /// What a binary cell's [`Self::edit_seed`] is made from besides the
    /// value fetched, `None` on any other cell: an input seeded from the same
    /// is seeded alike, without decoding the whole value again to find out.
    /// The fetched value is not in it, since a refresh that changes it
    /// changes `rows_id` and the row panel builds its inputs again; a row
    /// read back in place by a Row send counts in it instead.
    pub fn binary_seed_key(
        &self,
        row: usize,
        col: usize,
    ) -> Option<(Option<BinaryForm>, Option<&NewValue>, u64)> {
        self.holds_binary(row, col).then(|| {
            (
                self.parsed_as(col),
                self.pending_value(row, col),
                self.replaced,
            )
        })
    }

    /// Text a binary cell's input was seeded with as fetched, typed back.
    /// Compared before the form reads it: a value that is not bytes (text
    /// in a SQLite blob column) seeds as itself, and could read as bytes
    /// it never held. Bytes the form cannot show (not UTF-8, as Text) also
    /// seed as the server's spelling, but there that spelling typed in is
    /// text like any other, never the value it spells.
    fn binary_seed_returned(&self, row: usize, col: usize, value: &NewValue) -> bool {
        let NewValue::Value(text) = value else {
            return false;
        };
        let Some(cell) = self.cell(row, col).filter(|_| self.holds_binary(row, col)) else {
            return false;
        };
        match (self.parsed_as(col), self.engine.bytes_of(cell, usize::MAX)) {
            (Some(form), Some(bytes)) => form
                .show(&bytes, false)
                .is_some_and(|seed| seed == text.as_ref()),
            _ => text.as_ref() == cell,
        }
    }

    /// A cell's whole value as the row panel copies it: the staged one where
    /// an edit is pending, and bytes in the driver's spelling whatever form
    /// the column is parsed as, as every other copy takes them.
    pub fn copied_value(&self, row: usize, col: usize) -> Cow<'_, str> {
        match self.pending_value(row, col) {
            Some(NewValue::Bytes(bytes)) => Cow::Owned(
                self.engine
                    .bytes_text(bytes)
                    .unwrap_or_else(|| hex::encode_upper(bytes)),
            ),
            Some(_) => self.edit_seed(row, col),
            None => Cow::Borrowed(self.cell(row, col).unwrap_or_default()),
        }
    }

    /// The input for the cell being edited, created on its first render. `None`
    /// for every other cell, which is every cell but one.
    fn editing_input(
        &mut self,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Option<Entity<InputState>> {
        let editing = self.editing.as_ref()?;
        if (editing.row, editing.col) != (row, col) {
            return None;
        }
        if let Some(open) = &editing.input {
            let input = open.input.clone();
            // Asked again while there is none, since the structure that names
            // the values can land late. Opened on the seed, so `open_choices`
            // narrows it to anything typed since.
            if open.choices.is_none()
                && let Some(choices) = self.choices_for(col, open.seed.clone())
            {
                follow_choices(&input, cx);
                let open = self.editing.as_mut()?.input.as_mut()?;
                open.choices = Some(choices);
                open.date_card = None;
            }
            // And under a list the result's type opened, which then learns
            // the keywords the column takes.
            let (null, default) = (self.offers_null(col), self.offers_default(col));
            if let Some(choices) = &mut self.editing.as_mut()?.input.as_mut()?.choices {
                choices.offer(null, default);
            }
            return Some(input);
        }

        let seed = SharedString::from(self.edit_seed(row, col).into_owned());
        let input = cx.new(|cx| InputState::new(window, cx));
        // `set_value` rather than `default_value`: only the former leaves the
        // caret after the text, and an edit starts from the end of the value.
        input.update(cx, |input, cx| input.set_value(seed.clone(), window, cx));
        // The keystrokes that follow belong to the value rather than to the
        // grid's selection, so the input takes focus as it appears. Through
        // `InputState::focus`, not its handle: the state's own focus listener,
        // which starts the caret blinking, is only activated once this frame's
        // effects flush, after the focus event it would have caught has fired.
        input.update(cx, |input, cx| input.focus(window, cx));
        let choices = self.choices_for(col, seed.clone());
        if choices.is_some() {
            follow_choices(&input, cx);
        }
        let date_card = self
            .temporal(row, col)
            .filter(|_| choices.is_none())
            .map(|kind| {
                follow_choices(&input, cx);
                open_date_card(kind, seed.clone(), window, cx)
            });
        self.editing.as_mut()?.input = Some(OpenInput {
            input: input.clone(),
            seed,
            choices,
            date_card,
        });
        Some(input)
    }

    /// Take the open input's value into the pending set. `false` when the mode
    /// refused the write, and the input is left open then, for raising the mode
    /// in the prompt its caller raises to commit it.
    pub(crate) fn commit_edit(&mut self, cx: &App) -> bool {
        let Some(editing) = self.editing.as_ref() else {
            return true;
        };
        let (row, col) = (editing.row, editing.col);
        let Some(open) = editing.input.clone() else {
            self.editing = None;
            return true;
        };
        if !self.commit_text(row, col, open.text(cx), &open.seed) {
            return false;
        }
        self.editing = None;
        true
    }

    /// Take `text`, what an input opened on the cell holds, into the draft.
    /// `false` when the mode refused the write.
    ///
    /// Every close of a cell's input commits by this rule: Enter; Tab,
    /// Shift-Tab, Up and Down through [`commit_and_step`]; a Row view's edge
    /// key through `Workspace::step_past_edge`; a click away through
    /// [`Self::commit_closed_input`]. Text equal to `seed`, what the input was seeded
    /// with is nothing typed, on every row: a NULL, a staged NULL or DEFAULT and
    /// an added row's untouched cell all seed empty, and writing that back would
    /// put `''` over them or in the `INSERT` over the server's default. Nothing
    /// staged asks nothing of the mode. The empty string over a NULL is
    /// `SetEmpty`'s, which stages through [`Self::set_pending`] and not here.
    fn commit_text(&mut self, row: usize, col: usize, text: SharedString, seed: &str) -> bool {
        if *text == *seed {
            return true;
        }
        self.set_pending(row, col, NewValue::Value(text))
    }

    /// The open input's list, narrowed to what it holds now. `None` where the
    /// column offers no list, or nothing in it matches.
    fn open_choices(&mut self, cx: &App) -> Option<&mut Choices> {
        let open = self.editing.as_mut()?.input.as_mut()?;
        let choices = open.choices.as_mut()?;
        choices.narrow(&open.input.read(cx).value());
        choices.is_shown().then_some(choices)
    }

    /// The open input's date card, where its column has one.
    fn open_card(&self) -> Option<Entity<DateCard>> {
        self.editing.as_ref()?.input.as_ref()?.date_card.clone()
    }

    /// Put the open input's list or date card away until its text changes.
    /// `false` where none shows.
    fn close_choices(&mut self, window: &Window, cx: &mut App) -> bool {
        if let Some(card) = self.open_card().filter(|card| card.read(cx).is_shown()) {
            card.update(cx, |card, cx| card.close(window, cx));
            return true;
        }
        let Some(open) = self.editing.as_mut().and_then(|edit| edit.input.as_mut()) else {
            return false;
        };
        let text = open.input.read(cx).value();
        match &mut open.choices {
            Some(choices) => {
                choices.narrow(&text);
                let shown = choices.is_shown();
                if shown {
                    choices.close(text);
                }
                shown
            }
            None => false,
        }
    }
}

/// Whether a value holds a line break, which a single-line input drops.
pub(crate) fn spans_lines(text: &str) -> bool {
    text.contains(['\n', '\r'])
}

/// What an enum column shows of its type.
#[derive(Clone)]
struct EnumColumn {
    /// In place of the result's own type; `None` keeps that one.
    label: Option<&'static str>,
    choices: SharedString,
}

/// One column of one row, for the inspector panel.
pub struct Field {
    pub name: SharedString,
    /// The server's own name for the column's type, when dbdelve could learn it
    /// without running the statement twice, or an enum column's label.
    pub data_type: Option<SharedString>,
    /// An enum column's values, for the type's tooltip.
    pub choices: Option<SharedString>,
    pub value: Option<SharedString>,
    /// `value` is a JSON object or array, reformatted, so it can be highlighted.
    pub json: bool,
    /// The row has no such field at all, which is not a NULL.
    pub missing: bool,
    /// The column is parsed and these bytes could not be, so `value` is the
    /// server's own spelling of them.
    pub unparsed: bool,
    /// The edit staged on this cell, which `value` already shows where it is
    /// a value rather than a keyword.
    pub edit: Option<NewValue>,
}

enum Step {
    Rows(isize),
    Cols(isize),
}

/// Take an open input's value and hand the keyboard back to the grid. `false`
/// when the mode refused the write.
pub(crate) fn commit_from_input(
    table: &mut TableState<ResultGrid>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) -> bool {
    cx.stop_propagation();
    cx.notify();
    // Text that spells no bytes is no mode's to fix: the input stays open on
    // it, and the workspace says why.
    if let Some(reason) = table.delegate().commit_refusal(cx) {
        window.dispatch_action(
            Box::new(crate::RefuseEdit {
                reason: reason.into(),
            }),
            cx,
        );
        return false;
    }
    if !table.delegate_mut().commit_edit(cx) {
        // A mode refusal has an action attached -- raise the mode -- and the
        // grid has nowhere to put one. The input stays open behind the prompt,
        // and raising the mode there commits what was typed.
        window.dispatch_action(Box::new(crate::RequestWriteMode), cx);
        return false;
    }
    table.focus_handle(cx).focus(window, cx);
    true
}

/// Redraw the grid as `input`'s text changes: its list narrows to the text, and
/// the input's own redraw does not reach the cell the list hangs from.
fn follow_choices(input: &Entity<InputState>, cx: &mut Context<TableState<ResultGrid>>) {
    cx.subscribe(input, |_, _, _: &InputEvent, cx| cx.notify())
        .detach();
}

/// The card under an input just opened on a date or time, holding `seed`.
fn open_date_card(
    kind: db::Temporal,
    seed: SharedString,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) -> Entity<DateCard> {
    let card = cx.new(|cx| DateCard::new(kind, seed, window, cx));
    cx.observe(&card, |_, _, cx| cx.notify()).detach();
    cx.subscribe_in(&card, window, |table, card, event, window, cx| {
        // An event of a card whose edit has closed since is nobody's.
        let Some(open) = table
            .delegate()
            .editing
            .as_ref()
            .and_then(|editing| editing.input.as_ref())
            .filter(|open| open.date_card.as_ref() == Some(card))
        else {
            return;
        };
        let input = open.input.clone();
        match event {
            DateCardEvent::Picked(text) => {
                input.update(cx, |input, cx| input.set_value(text.clone(), window, cx));
                cx.notify();
            }
            // Refused, a prompt goes up. The card is not drawn under it, so
            // the keyboard has to be the input's for the prompt to hand back.
            DateCardEvent::Entered => {
                if !commit_from_input(table, window, cx) {
                    input.update(cx, |input, cx| input.focus(window, cx));
                }
            }
            DateCardEvent::Left => input.update(cx, |input, cx| input.focus(window, cx)),
        }
    })
    .detach();
    card
}

/// Put the highlighted value of the open input's list into the input, where
/// a value is highlighted, and hand back what was: a keyword is the caller's
/// to stage. The input goes back to its seed for one, so a refused staging
/// leaves no `nul` typed to find it, for a later close to write as a value.
fn take_highlight(
    table: &mut TableState<ResultGrid>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) -> Option<Choice> {
    let picked = table.delegate_mut().open_choices(cx)?.picked().cloned()?;
    if let Some(open) = table
        .delegate()
        .editing
        .as_ref()
        .and_then(|editing| editing.input.clone())
    {
        let text = match &picked {
            Choice::Value(value) => value.clone(),
            Choice::Null | Choice::Default => open.seed,
        };
        open.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }
    Some(picked)
}

/// Stage `NULL` or `DEFAULT` picked from a list the way their own actions
/// do, through the workspace's gates; the input closes as they land.
fn stage_keyword(keyword: Choice, window: &mut Window, cx: &mut Context<TableState<ResultGrid>>) {
    cx.stop_propagation();
    match keyword {
        Choice::Null => window.dispatch_action(Box::new(crate::actions::SetNull), cx),
        Choice::Default => window.dispatch_action(Box::new(crate::actions::SetDefault), cx),
        Choice::Value(_) => {}
    }
}

/// Close the open input on what its list has highlighted, or on its text when
/// nothing is: a value goes into the input and is committed from there, by
/// the rule typing follows.
fn pick_choice(
    table: &mut TableState<ResultGrid>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    match take_highlight(table, window, cx) {
        Some(keyword @ (Choice::Null | Choice::Default)) => stage_keyword(keyword, window, cx),
        _ => {
            commit_from_input(table, window, cx);
        }
    }
}

/// `tab` and `shift-tab` on an open input: the highlighted value goes into
/// it first, so the step commits that. A highlighted `NULL` or `DEFAULT` is
/// staged where it is and the edit does not move on, since its action closes
/// the input only after this keystroke is done.
fn tab_from_input(
    table: &mut TableState<ResultGrid>,
    step: Step,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    match take_highlight(table, window, cx) {
        Some(keyword @ (Choice::Null | Choice::Default)) => stage_keyword(keyword, window, cx),
        _ => commit_and_step(table, step, window, cx),
    }
}

/// `up` and `down` on an open input: along its list while one shows, and
/// otherwise a commit and a step to the next row.
fn step_or_highlight(
    table: &mut TableState<ResultGrid>,
    by: isize,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    if let Some(choices) = table.delegate_mut().open_choices(cx) {
        choices.step(by);
        cx.stop_propagation();
        cx.notify();
        return;
    }
    commit_and_step(table, Step::Rows(by), window, cx);
}

/// Commit, then carry the edit one cell along, the way a spreadsheet does:
/// `up`/`down` by row, `tab`/`shift-tab` by column. At an edge there is no cell
/// to step to and no wrap, and what the key does with the input is the view's:
/// the grid hands it to the workspace as [`crate::actions::StepPastEdge`].
///
/// Stepped from the active cell rather than handed to the table's own
/// `SelectDown` or `SelectNextColumn`: the grid runs the library in row and
/// column selection, not its cell mode, so whichever half it last tracked is
/// stale.
fn commit_and_step(
    table: &mut TableState<ResultGrid>,
    step: Step,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    cx.stop_propagation();
    let grid = table.delegate();
    let Some(to) = grid.step_from_active(&step, grid.rows_count(cx)) else {
        window.dispatch_action(Box::new(crate::actions::StepPastEdge), cx);
        return;
    };
    if !commit_from_input(table, window, cx) {
        return;
    }
    // A cell that cannot be edited just takes the ring.
    table.delegate_mut().begin_edit(to.0, to.1);
    match step {
        Step::Rows(_) => table.set_selected_row(to.0, cx),
        Step::Cols(_) => {
            if let Some(col) = table.delegate().table_col(to.1) {
                table.set_selected_col(col, cx);
            }
        }
    }
}

/// `left`, `right` and `tab` on the grid, stepped from the ring. The library
/// steps from its own selected column instead, which a cell click never moves
/// and hiding or pinning a column renumbers, so its first step would land one
/// past whatever column it last selected.
pub(crate) fn step_col(
    table: &mut TableState<ResultGrid>,
    by: isize,
    window: &Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    let grid = table.delegate();
    // The time field under an open input steps its own segments by these.
    if grid.active().is_none() || holds_keyboard(&grid.open_card(), window, cx) {
        return;
    }
    cx.stop_propagation();
    let to = grid
        .step_from_active(&Step::Cols(by), grid.rows_count(cx))
        .and_then(|(_, col)| grid.table_col(col));
    if let Some(col) = to {
        table.set_selected_col(col, cx);
    }
}

/// Add an empty row to the end of the grid, with the ring on its first cell and
/// the row selected and scrolled to, as moving to it by key would leave it. The
/// row goes through `set_selected_row`, whose echo lands in `select_row` keeping
/// the column `add_row` set. `None`, and nothing changed, where the grid takes
/// no new row ([`ResultGrid::add_row`]).
pub(crate) fn add_row_at_end(
    table: &mut TableState<ResultGrid>,
    cx: &mut Context<TableState<ResultGrid>>,
) -> Option<usize> {
    let row = table.delegate_mut().add_row()?;
    table.set_selected_row(row, cx);
    Some(row)
}

/// Move the ring to the next pending edit (the previous one when `back`) and
/// scroll it into view. The row goes through `set_selected_row`, whose echo
/// lands in `select_row` keeping the column set here, so the row selection
/// follows the ring the way an arrow key would leave it.
///
/// The grid takes focus because the button clicked to get here does not: an
/// input open on another cell closes with the move and takes focus with it,
/// and `Enter` on the new ring would otherwise reach nothing, or the buffer.
pub(crate) fn step_pending(
    table: &mut TableState<ResultGrid>,
    back: bool,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    let Some((row, col)) = table.delegate().pending_beside(back) else {
        return;
    };
    table.focus_handle(cx).focus(window, cx);
    // An edit in a hidden column is still an edit about to be applied, and
    // stepping to it is the way to see it.
    table.delegate_mut().show_column(col);
    relaid(table, cx);
    table.delegate_mut().set_active(row, col);
    table.set_selected_row(row, cx);
    scroll_to_drawn_col(table, col, cx);
}

/// Puts the ring back on `row`, keeping its column, and tells the library, as
/// `step_pending` does. For a send that was refused or stopped by the mode,
/// whose row is still dirty: the user's own move off it has already happened.
///
/// A programmatic move, not the user leaving a row: the ring is written
/// directly, so the move marks nothing for the workspace to send. An input the
/// move into the other row opened is dropped. True when it was one, whose
/// focus the caller hands back to the grid.
pub(crate) fn snap_back(
    table: &mut TableState<ResultGrid>,
    row: usize,
    cx: &mut Context<TableState<ResultGrid>>,
) -> bool {
    let grid = table.delegate_mut();
    let first = grid.view.first().copied().unwrap_or(0);
    let col = grid.active.map_or(first, |(_, col)| col);
    let dropped = grid.editing.take().is_some();
    grid.active = Some((row, col));
    table.set_selected_row(row, cx);
    dropped
}

fn choose_columns(table: &Entity<TableState<ResultGrid>>, grid: &ResultGrid) -> PopupMenuItem {
    let table = table.clone();
    PopupMenuItem::new(crate::i18n::t("result_grid.choose_columns"))
        .disabled(!grid.can_choose_columns())
        .on_click(move |_, window, cx| {
            table.update(cx, |table, cx| {
                let grid = table.delegate_mut();
                if grid.can_choose_columns() {
                    grid.column_picker_open = true;
                    window.refresh();
                    cx.notify();
                }
            });
        })
}

/// A header's menu: hide, pin or unpin that column, bring back the hidden
/// ones, and parse a binary one.
fn column_menu(
    menu: PopupMenu,
    table: &Entity<TableState<ResultGrid>>,
    col: usize,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let grid = table.read(cx).delegate();
    let (drawn, hidden, pinned) = (grid.view.len(), grid.hidden_columns(), grid.is_pinned(col));
    let parsing = grid.holds_bytes(col).then(|| grid.binary_form(col));
    let relay = |change: fn(&mut ResultGrid, usize)| {
        let table = table.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            table.update(cx, |table, cx| {
                change(table.delegate_mut(), col);
                relaid(table, cx);
                cx.notify();
            });
        }
    };
    menu.when(drawn > 1, |menu| {
        menu.item(
            PopupMenuItem::new(crate::i18n::t("result_grid.hide_column"))
                .on_click(relay(ResultGrid::hide_column)),
        )
    })
    .item(
        PopupMenuItem::new(match pinned {
            true => crate::i18n::t("result_grid.unpin_column"),
            false => crate::i18n::t("result_grid.pin_column_to_the_left"),
        })
        .on_click(relay(ResultGrid::toggle_pinned)),
    )
    .when(hidden > 0, |menu| {
        menu.item(
            PopupMenuItem::new(crate::i18n::tf(
                "result_grid.show_all_columns_hidden",
                &[("hidden", &hidden)],
            ))
            .on_click(relay(|grid, _| grid.show_all_columns())),
        )
    })
    .item(choose_columns(table, grid))
    .when_some(parsing, |menu, current| {
        let table = table.clone();
        menu.separator().submenu(
            crate::i18n::t("result_grid.parse_as"),
            window,
            cx,
            move |submenu, _, _| binary_forms(submenu, &table, col, current),
        )
    })
}

/// One entry per form a binary column's bytes can be drawn in, the one it
/// is drawn in checked.
fn binary_forms(
    menu: PopupMenu,
    table: &Entity<TableState<ResultGrid>>,
    col: usize,
    current: Option<BinaryForm>,
) -> PopupMenu {
    BinaryForm::ALL.into_iter().fold(menu, |menu, form| {
        let table = table.clone();
        menu.item(
            PopupMenuItem::new(form.label())
                .checked(current == Some(form))
                .on_click(move |_, window, cx| {
                    table.update(cx, |table, cx| parse_as(table, col, form, window, cx));
                }),
        )
    })
}

/// A Parse As pick. Focus is moved before the menu dismisses, which would
/// otherwise hand it back to the input just closed and leave nothing focused.
pub(crate) fn parse_as(
    table: &mut TableState<ResultGrid>,
    col: usize,
    form: BinaryForm,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    if table.delegate_mut().set_binary_form(col, form) {
        table.focus_handle(cx).focus(window, cx);
    }
    cx.notify();
}

/// Have the table rebuild its columns after the grid changed which are drawn
/// or where, and move its column selection with them. Every change to the
/// drawn columns ends here.
pub(crate) fn relaid(table: &mut TableState<ResultGrid>, cx: &mut Context<TableState<ResultGrid>>) {
    table.refresh(cx);
    if table.selected_col().is_none() {
        return;
    }
    match table.delegate().ring_table_col() {
        // Reselected where it stands now, without the scroll that comes with it.
        Some(col) => {
            let from = table.horizontal_scroll_handle.offset();
            table.set_selected_col(col, cx);
            table.horizontal_scroll_handle.set_offset(from);
        }
        None => table.clear_selection(cx),
    }
}

/// The Settings choice of whether the grid's headers show each column's type.
/// Unset reads as shown.
pub(crate) struct ShowColumnTypes(pub bool);

impl gpui::Global for ShowColumnTypes {}

/// Fit the columns in the face the grid is drawn in, measured once per family
/// and size, and have the table take any width that changed. Called as the grid
/// is drawn and before the table lays it out, so rows that just arrived are
/// shown at the width fitted to them in the frame they arrive.
pub(crate) fn fit_to_face(
    table: &mut TableState<ResultGrid>,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    let face = (fonts(cx).grid.clone(), layout::grid(1.));
    let show_types = cx
        .try_global::<ShowColumnTypes>()
        .is_none_or(|shown| shown.0);
    let grid = table.delegate_mut();
    let refaced = grid.face.as_ref() != Some(&face);
    if refaced {
        grid.advances = Advances::measured(&face.0, cx);
        grid.face = Some(face);
    }
    if refaced || grid.show_types != show_types {
        grid.show_types = show_types;
        grid.refit();
    }
    if std::mem::take(&mut grid.resized) {
        table.refresh(cx);
    }
}

/// Bring a drawn column into view. A pinned one always is, and the library,
/// asked to scroll to one, scrolls to the first column that does scroll.
fn scroll_to_drawn_col(
    table: &mut TableState<ResultGrid>,
    col: usize,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    if table.delegate().is_pinned(col) {
        return;
    }
    if let Some(col) = table.delegate().table_col(col) {
        table.scroll_to_col(col, cx);
    }
}

/// Put the ring on a column and bring it into view, for "Go to column". The
/// ring stays on the row it was on, so the eye lands on the same record.
/// Answers whether the grid took focus for it.
pub(crate) fn reveal_column(
    table: &mut TableState<ResultGrid>,
    col: usize,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) -> bool {
    if col >= table.delegate().columns().len() {
        return false;
    }
    table.focus_handle(cx).focus(window, cx);
    // Going to a hidden column is asking to see it.
    if table.delegate().position_of(col).is_none() {
        table.delegate_mut().show_column(col);
        relaid(table, cx);
    }
    table.delegate_mut().select_col(col);
    scroll_to_drawn_col(table, col, cx);
    cx.notify();
    true
}

/// Give the grid the keyboard from outside it, the ring where it was or on the
/// first cell. The library's arrows step from its own selected row, which a
/// grid reached by a click elsewhere may no longer have, so it is told the
/// ring's -- without collapsing the rows the user picked out around it.
pub(crate) fn take_keyboard(
    table: &mut TableState<ResultGrid>,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    table.focus_handle(cx).focus(window, cx);
    if table.delegate().active.is_some() {
        // The library's row would paint the ring's whole row over the cells.
        if !table.delegate().picks_cells() {
            ring_to_library(table, cx);
        }
    } else if table.delegate().rows_total() > 0 && table.selected_row().is_none() {
        table.set_selected_row(0, cx);
    }
}

/// Tell the library the ring's row when it holds none, which picked cells
/// leave it ([`ResultGrid::picks_cells`]): its `up`, `down` and page keys
/// step from that row, and from none they jump from the first.
pub(crate) fn ring_to_library(
    table: &mut TableState<ResultGrid>,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    if table.selected_row().is_some() {
        return;
    }
    let Some((row, _)) = table.delegate().active else {
        return;
    };
    table.delegate_mut().pointer_row = Some(row);
    table.set_selected_row(row, cx);
}

/// Scroll the active cell back into view when the grid's width changes under
/// it. The row panel is what usually changes it: the click that selects a row
/// opens the panel beside the grid, and any scroll into view that click caused
/// measured the grid before it narrowed, leaving a cell in the right-most
/// columns under the panel.
///
/// Run after the table's prepaint, the first point the new width is known.
/// Answers the horizontal offset to glide to, leaving the offset where it was.
/// Notes that offset too, as the one a fixed column's selection keeps.
pub(crate) fn keep_active_in_view(
    table: &mut TableState<ResultGrid>,
    cx: &mut Context<TableState<ResultGrid>>,
) -> Option<Pixels> {
    let handle = table.horizontal_scroll_handle.clone();
    table.delegate_mut().painted_x = handle.offset().x;
    let width = handle.bounds().size.width;
    // At no width `scroll_to_col` defers to the list's next layout, which the
    // jump back below could not undo.
    if width <= Pixels::ZERO {
        return None;
    }
    let from = handle.offset();
    let col = table.delegate_mut().relaid_out(width, from.x)?;
    let col = table.delegate().table_col(col)?;
    // The library keeps the offset that brings a column into view private;
    // jumping there is the only way to learn it, so jump back straight after.
    table.scroll_to_col(col, cx);
    let to = handle.offset().x;
    handle.set_offset(from);
    // A glide that goes nowhere would still stop a wheel's in flight.
    (to != from.x).then_some(to)
}

/// The cell one `step` from `from` in a `rows` by `cols` grid, or `None` at the
/// edge the step points off.
fn step_target(
    (row, col): (usize, usize),
    step: &Step,
    rows: usize,
    cols: usize,
) -> Option<(usize, usize)> {
    let to = match *step {
        Step::Rows(by) => (row.checked_add_signed(by).filter(|&r| r < rows)?, col),
        Step::Cols(by) => (row, col.checked_add_signed(by).filter(|&c| c < cols)?),
    };
    Some(to)
}

/// What a staged cell paints: clipped as a fetched value is, so it does not
/// stand out from the rows around it. The value the `UPDATE` carries stays
/// exactly as typed.
///
/// Bytes, not characters: it only has to be cheap and never under-count, and
/// `clip` is a no-op on anything that turns out to fit.
fn pending_shown(value: &NewValue) -> Option<SharedString> {
    let NewValue::Value(value) = value else {
        return None;
    };
    Some(
        match value.len() > CELL_DISPLAY_LIMIT || value.contains(['\n', '\r']) {
            true => SharedString::from(clip(value)),
            false => value.clone(),
        },
    )
}

/// What a cell paints: one line, cut to the display limit.
///
/// A row is one line tall, and a value with line breaks in it was laid out over
/// several and centred, so the cell showed whichever line fell in the middle --
/// for a view's DDL, a column from half way down it. Each run of line breaks
/// becomes a space here, so the cell reads from the start of the value. The
/// value itself is untouched: the inspector lays it out as it is, and a copy
/// takes the original.
///
/// Reads no further into the value than what it keeps, and a bounded run of the
/// blank space it drops: a cell can hold a geometry of a couple of million
/// characters, and every visible cell is clipped on every frame. So only a
/// break inside the part that shows flattens it -- one further in is past the
/// `…` -- and a value that is mostly blank past an early break is cut at
/// [`CLIP_SCAN_LIMIT`] bytes rather than walked to its end.
fn clip(value: &str) -> String {
    let shown = match value.char_indices().nth(CELL_DISPLAY_LIMIT) {
        Some((end, _)) => &value[..end],
        None => value,
    };
    if !shown.contains(['\n', '\r']) {
        return clip_to(value, CELL_DISPLAY_LIMIT);
    }

    // Each line trimmed, the empty ones dropped, the rest joined by a space --
    // streamed, so it stops one character past the limit.
    let mut flattened = String::new();
    let mut kept = 0;
    let mut in_line = false;
    let mut joined = false;
    let mut space_from = None;
    for (at, c) in value.char_indices() {
        if at >= CLIP_SCAN_LIMIT {
            flattened.push('…');
            return flattened;
        }
        if c == '\n' || c == '\r' {
            joined |= in_line;
            in_line = false;
            space_from = None;
        } else if c.is_whitespace() {
            if in_line {
                space_from.get_or_insert(at);
            }
        } else {
            let gap = match space_from.take() {
                Some(from) => &value[from..at],
                None if !in_line && joined => " ",
                None => "",
            };
            for c in gap.chars().chain([c]) {
                flattened.push(c);
                kept += 1;
                if kept > CELL_DISPLAY_LIMIT {
                    return clip_to(&flattened, CELL_DISPLAY_LIMIT);
                }
            }
            in_line = true;
        }
    }
    flattened
}

/// A JSON object or array laid out over indented lines, `None` where the value
/// is not one.
///
/// Parsed rather than taken from the column's type. SQLite has no JSON type to
/// report — a document there lives in whatever `text` column was declared for
/// it — so the type name answers this question for two engines out of three,
/// and the value itself answers it for all of them.
///
/// The caller keeps the original text on `None`.
///
/// Objects and arrays only. A bare number, string or `true` is also valid JSON,
/// and reformatting one produces the same characters back.
///
/// ponytail: runs on every repaint of the inspector rather than caching. The
/// leading-byte check keeps a UUID or a timestamp to one comparison, but a value
/// shaped like a document pays for the parse and the pretty-print both. Cache
/// per cell if a wide row of large documents ever makes the panel feel slow.
fn indented_json(value: &str) -> Option<String> {
    let trimmed = value.trim_start();
    if !trimmed.starts_with(['{', '[']) {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .and_then(|parsed| serde_json::to_string_pretty(&parsed).ok())
}

/// Cut to a character count, never a byte count: slicing bytes panics in the
/// middle of a codepoint, and the values here are arbitrary user data.
fn clip_to(value: &str, limit: usize) -> String {
    match value.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &value[..end]),
        None => value.to_string(),
    }
}

/// `items` in `order`, where `order` holds each index exactly once.
fn reorder<T: Default>(items: &mut Vec<T>, order: &[usize]) {
    let mut taken = std::mem::take(items);
    *items = order
        .iter()
        .map(|&index| std::mem::take(&mut taken[index]))
        .collect();
}

impl TableDelegate for ResultGrid {
    fn columns_count(&self, _: &App) -> usize {
        self.view.len() + GUTTER
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows_total()
    }

    /// A wash across the row, for one the gutter has picked out. Painted here
    /// rather than per cell, so it reaches the gutter's own padding too and
    /// reads as one row rather than a strip of separately-tinted cells.
    ///
    /// A child rather than the row's own `bg`: the library wraps every row in
    /// its own `.hover()`, which it skips only for its single `selected_row`,
    /// not for the rest of a multi-row selection here. Anywhere else in that
    /// selection, its hover style replaces the row's background outright,
    /// turning the blue tint gray. A child paints above that background
    /// regardless of which one the library chose, so the tint survives.
    fn render_tr(
        &mut self,
        row_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let t = *theme(cx);
        // The library sizes every row `w_full` -- the table's whole width, not
        // the columns actually in it -- so its border and hover wash run on
        // past the last column to the edge of the screen over nothing. It
        // refines that with the style returned here, so a cap here wins.
        // A cap and not a width: each row scrolls its own cells sideways
        // within its bounds, so a row as wide as its columns has nothing to
        // scroll and the cells stay put while the header moves.
        // Not a mask painted over the margin: on a glass theme a second
        // `data_glass` stacks on the plane's own and the margin turns solid.
        let content_width = self.content_width();
        let row = div()
            .id(("row", row_ix))
            .relative()
            .max_w(px(content_width));
        // The row's state wash first, so the selection paints over it: a
        // selected row with changes still reads as selected, and the two
        // stay apart (`theme::tests`) with one over the other.
        let washes = self.row_washes;
        let row = row.when(washes && self.row_has_pending(row_ix), |row| {
            row.child(div().absolute().size_full().bg(t.updated))
        });
        let row = row.when(washes && self.added_row(row_ix).is_some(), |row| {
            row.child(div().absolute().size_full().bg(t.added))
        });
        let row = row.when(washes && self.is_marked(row_ix), |row| {
            row.child(div().absolute().size_full().bg(t.deleted))
        });
        // Picked cells wear the selection themselves (`data_td`); their rows
        // keep it only in the gutter.
        if !self.selected_rows.contains(&row_ix) || self.picks_cells() {
            return row;
        }
        row.child(div().absolute().size_full().bg(t.selection))
    }

    /// Nothing, where the library leaves an empty strip: that strip is inside
    /// every row, so the row's selection wash, hover and hairline ran on past
    /// the last column over it.
    fn render_last_empty_col(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix.checked_sub(GUTTER) {
            Some(position) => {
                let column = self.columns[self.view[position]].clone();
                match position < self.pinned {
                    true => column.fixed_left(),
                    false => column,
                }
            }
            None => Column::new("row-number", "#")
                .width(px(self.gutter_width()))
                .resizable(false)
                .movable(false)
                .selectable(false)
                .fixed_left()
                .p_0(),
        }
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match col_ix.checked_sub(GUTTER).and_then(|p| self.column_at(p)) {
            Some(col) => {
                // The library has no menu for a header, so the header brings
                // its own: right-clicking the column is where hiding or
                // pinning it is looked for, and it names the column plainly.
                let table = cx.entity();
                div()
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .child(self.data_th(col, window, cx))
                    .context_menu(move |menu, window, cx| {
                        column_menu(menu, &table, col, window, cx)
                    })
                    .into_any_element()
            }
            None => {
                let faint = theme(cx).text_faint;
                gutter_cell()
                    .size_full()
                    .justify_center()
                    // The library reserves a sort icon's room on the right of
                    // every header, which leaves this one off-centre unless
                    // the left side reserves the same.
                    .pl(px(layout::SPACE_SM)
                        + gpui_component::Size::Medium.table_cell_padding().right)
                    .text_size(px(layout::grid(layout::TEXT_SM)))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(faint)
                    .child("#")
                    .into_any_element()
            }
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match col_ix.checked_sub(GUTTER).and_then(|p| self.column_at(p)) {
            Some(col) => self.data_td(row_ix, col, window, cx).into_any_element(),
            None => {
                let (faint, text, selected_bg, danger, updated, added, deleted) = {
                    let t = theme(cx);
                    (
                        t.text_faint,
                        t.text,
                        t.selection,
                        t.danger,
                        t.updated,
                        t.added,
                        t.deleted,
                    )
                };
                let selected = self.selected_rows.contains(&row_ix);
                let changed = self.row_has_pending(row_ix);
                let is_added = self.added_row(row_ix).is_some();
                let is_deleted = self.is_marked(row_ix);
                // What the server said to this row's send, on the one cell
                // that is the row's and not a column's.
                let refused = self
                    .send_failure()
                    .filter(|(row, _)| *row == row_ix)
                    .map(|(_, message)| SharedString::from(message.to_string()));
                let number = (row_ix + 1).to_string();
                gutter_cell()
                    .id(("row-number", row_ix))
                    .debug_selector(move || format!("row-number-{row_ix}"))
                    .size_full()
                    .justify_end()
                    .relative()
                    .when(selected, |cell| cell.bg(selected_bg))
                    .text_color(if selected { text } else { faint })
                    // A strip on the leading edge, in the wash's own hue at
                    // full strength: the wash alone is colour, and where it
                    // is faint a row with changes must still be told.
                    .when(changed, |cell| {
                        cell.child(
                            div()
                                .debug_selector(move || format!("row-updated-{row_ix}"))
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(3.0))
                                .bg(Rgba { a: 1.0, ..updated }),
                        )
                    })
                    .when(is_added, |cell| {
                        cell.child(
                            div()
                                .debug_selector(move || format!("row-added-{row_ix}"))
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(3.0))
                                .bg(Rgba { a: 1.0, ..added }),
                        )
                    })
                    .when(is_deleted, |cell| {
                        cell.child(
                            div()
                                .debug_selector(move || format!("row-deleted-{row_ix}"))
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(3.0))
                                .bg(Rgba { a: 1.0, ..deleted }),
                        )
                    })
                    .when_some(refused.clone(), |cell, message| {
                        cell.text_color(danger).tooltip(move |window, cx| {
                            Tooltip::new(message.clone()).build(window, cx)
                        })
                    })
                    .child(match refused {
                        // Its own name, so a driver can tell a refused row
                        // from the colour alone.
                        Some(_) => div()
                            .debug_selector(move || format!("row-send-failed-{row_ix}"))
                            .child(number)
                            .into_any_element(),
                        None => number.into_any_element(),
                    })
                    // Left click only: a right click still opens the cell
                    // menu the row's own cells offer, and a gutter with two
                    // different rules for the two buttons would be a gutter
                    // nobody could predict.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |table, event: &gpui::MouseDownEvent, window, cx| {
                            click_row(table, row_ix, None, event, window, cx);
                            table.delegate_mut().rows_from_gutter = true;
                        }),
                    )
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .into_any_element()
            }
        }
    }

    /// The mouse's way to the writes a cell input cannot express. An input
    /// cannot be typed empty into a `NULL`, and neither the empty string nor
    /// `DEFAULT` can be typed into the other two (spec §3) -- so the gesture is
    /// this menu, which reaches the same actions the keystroke and the palette
    /// reach.
    ///
    /// Flat rather than nested under "Set Value": a submenu has to be an
    /// entity wired to its parent, and the delegate hook is handed a
    /// `Context<TableState>` that cannot build one.
    ///
    /// Nothing at all without an active cell; an empty menu is not opened. A
    /// cell that cannot be written still offers the copy, because copying is
    /// not a write. A mode too low withholds nothing: the entry is offered and
    /// the prompt is what answers it, the way the keystroke behaves.
    fn context_menu(
        &mut self,
        _: usize,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        // The right click that opened this pinned the cell on its way past
        // `render_td`, so the column the library never records is known here.
        let Some((row, col)) = self.active else {
            return menu;
        };
        let mut stages: Vec<(&str, Box<dyn gpui::Action>)> = match self.editable(row, col) {
            false => Vec::new(),
            true => [
                self.offers_null(col).then(|| {
                    (
                        crate::i18n::t("result_grid.set_value_to_null"),
                        Box::new(crate::SetNull) as _,
                    )
                }),
                self.offers_empty(col).then(|| {
                    (
                        crate::i18n::t("result_grid.set_value_to_empty"),
                        Box::new(crate::SetEmpty) as _,
                    )
                }),
                self.offers_default(col).then(|| {
                    (
                        crate::i18n::t("result_grid.set_value_to_default"),
                        Box::new(crate::SetDefault) as _,
                    )
                }),
            ]
            .into_iter()
            .flatten()
            .collect(),
        };
        // Outside the editable test: a staged edit is a way back whether or not
        // the cell would take another one, and a binary cell staged as text
        // can read as not editable.
        if self.can_revert(row, col) {
            stages.push((
                crate::i18n::t("result_grid.revert_cell"),
                Box::new(crate::RevertCell),
            ));
        }

        // Built here rather than through `PopupMenu::submenu`, which wants the
        // menu's own context and a delegate is handed the table's. The
        // library wires the parent of a submenu added this way when it paints.
        let focus = self.focus.clone();
        let engine = self.engine;
        let rows_as = PopupMenu::build(window, cx, move |submenu, _, _| {
            FixedCopy::ALL
                .into_iter()
                .filter(|kind| kind.offered_on(engine))
                .fold(
                    submenu.when_some(focus.clone(), PopupMenu::action_context),
                    |submenu, kind| {
                        submenu
                            .when(kind == FixedCopy::Csv, PopupMenu::separator)
                            .when(kind == FixedCopy::Json, PopupMenu::separator)
                            .menu(kind.label(), Box::new(crate::CopyRows { kind }))
                    },
                )
        });
        // "Copy Row" is redundant beside this once it reads as one row: the
        // submenu's own "Text" entry already puts the same TSV on the
        // clipboard.
        let rows_as_label = match self.copied_row_count() {
            1 => crate::i18n::t("result_grid.copy_row_as"),
            _ => crate::i18n::t("result_grid.copy_rows_as"),
        };
        let parse_as = self.holds_bytes(col).then(|| {
            let (table, current) = (cx.entity(), self.binary_form(col));
            PopupMenu::build(window, cx, move |submenu, _, _| {
                binary_forms(submenu, &table, col, current)
            })
        });
        let hidden = self.hidden_columns();
        let name = &self.result.columns[col].name;
        // The row's own name for it, which is the one thing a generic label
        // could not say.
        let opens = self.opens(row).map(|name| {
            let short: String = name.chars().take(OPEN_LABEL_CHARS).collect();
            match short.len() < name.len() {
                true => crate::i18n::tf("result_grid.open", &[("short", &(short))]),
                false => crate::i18n::tf("result_grid.open_2", &[("name", &(name))]),
            }
        });
        let menu = menu
            .when_some(self.focus.clone(), PopupMenu::action_context)
            .when(self.can_preview_key(row, col), |menu| {
                menu.menu(
                    crate::i18n::t("key_preview.action"),
                    Box::new(crate::actions::PreviewForeignKey),
                )
                .separator()
            })
            .when_some(opens, |menu, label| {
                menu.menu(label, Box::new(crate::FollowForeignKey))
                    .separator()
            })
            .menu(
                crate::i18n::t("result_grid.copy"),
                Box::new(crate::CopySelection),
            )
            // "Copy" is the cell itself until rows are picked.
            .when(self.copies_rows(), |menu| {
                menu.menu(
                    crate::i18n::t("result_grid.copy_cell"),
                    Box::new(crate::CopyCell),
                )
            })
            .item(PopupMenuItem::submenu(rows_as_label, rows_as))
            .when(self.takes_imports(), |menu| {
                menu.menu(
                    crate::i18n::t("result_grid.paste_rows"),
                    Box::new(crate::ImportRowsFromClipboard),
                )
            })
            .separator()
            // Named, because the row is what lights up under a right click and
            // the column these act on is only the cell's.
            .when(self.view.len() > 1, |menu| {
                menu.menu(
                    crate::i18n::tf("result_grid.hide_column_2", &[("name", &(name))]),
                    Box::new(crate::HideColumn),
                )
            })
            .menu(
                match self.is_pinned(col) {
                    true => crate::i18n::tf("result_grid.unpin_column_2", &[("name", &(name))]),
                    false => crate::i18n::tf(
                        "result_grid.pin_column_to_the_left_2",
                        &[("name", &(name))],
                    ),
                },
                Box::new(crate::TogglePinColumn),
            )
            .when(hidden > 0, |menu| {
                menu.menu(
                    crate::i18n::tf(
                        "result_grid.show_all_columns_hidden",
                        &[("hidden", &hidden)],
                    ),
                    Box::new(crate::ShowAllColumns),
                )
            })
            .item(choose_columns(&cx.entity(), self))
            .when_some(parse_as, |menu, parse_as| {
                menu.item(PopupMenuItem::submenu(
                    crate::i18n::tf("result_grid.parse_as_2", &[("name", &(name))]),
                    parse_as,
                ))
            })
            .when(!stages.is_empty(), PopupMenu::separator);
        let delete = self.delete_label();
        stages
            .into_iter()
            .fold(menu, |menu, (label, action)| menu.menu(label, action))
            .when_some(delete, |menu, label| {
                menu.separator().menu(label, Box::new(crate::DeleteRow))
            })
    }
}

impl ResultGrid {
    fn data_th(
        &mut self,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (muted, faint, text, selection) = {
            let t = theme(cx);
            (t.text_muted, t.text_faint, t.text, t.selection)
        };
        let key = self
            .sort
            .iter()
            .position(|(column, _)| *column == col_ix)
            .map(|position| (position, self.sort[position].1));
        let numeric = self.is_numeric_column(col_ix);
        let tooltip = self.header_tooltip(col_ix);

        let base = div()
            .id(("column-header", col_ix))
            .debug_selector(move || format!("column-header-{col_ix}"))
            .h_full()
            // Not `size_full`: the header cell clips, and the resize handle
            // lives at its trailing edge.
            .flex_1()
            .min_w_0()
            // A body cell's text starts a border's width in from its padding,
            // and a header name that did not would sit a pixel left of every
            // value under it.
            .pl(px(layout::SPACE_SM + 1.))
            .pr(px(layout::SPACE_SM))
            .flex()
            .items_center()
            .when(numeric, |header| header.justify_end())
            .gap(px(layout::SPACE_XS))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(layout::grid(layout::TEXT_SM)))
            .font_weight(gpui::FontWeight::MEDIUM)
            // Full strength whether or not this column is sorted. A header is
            // the only label for what is under it, and muted grey over a frosted
            // window is a row of names the user has to lean in to read; which
            // column the sort is on is already said by the arrow, in a way that
            // survives being glanced at.
            .text_color(text)
            .when(self.selected_cols.contains(&col_ix), |header| {
                header.bg(selection)
            })
            // On the whole header, since the type can be hidden, or squeezed
            // out by the name.
            .when_some(tooltip, |header, text| {
                header.tooltip(move |window, cx| {
                    let text = text.clone();
                    // Bounded in here because the tooltip's own `max_w` cuts
                    // its text off rather than wrapping it.
                    Tooltip::element(move |_, _| {
                        div()
                            .debug_selector(|| "header-tooltip".into())
                            .max_w(px(layout::chrome(TOOLTIP_MAX_WIDTH)))
                            .flex()
                            .flex_col()
                            .gap(px(layout::SPACE_XS))
                            .children(text.iter().cloned())
                    })
                    .build(window, cx)
                })
            });

        base.children(self.key_icon(col_ix, ConnectionColor::Yellow.swatch()))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(self.columns[col_ix].name.clone()),
            )
            .children(
                self.type_label(col_ix)
                    .filter(|_| self.show_types)
                    .map(|data_type| {
                        let label = data_type.to_uppercase();
                        // Only the room the name leaves: from no width of its
                        // own, the type ellipsizes and goes before the name
                        // gives up a character. Both shrinking from their full
                        // widths cut the name while the type still showed.
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(layout::grid(layout::TEXT_XS)))
                            .font_weight(gpui::FontWeight::NORMAL)
                            .text_color(faint)
                            // Over a right-aligned column the type stops
                            // growing at its own width, so the header's spare
                            // room falls to the left of the name. The extra
                            // pixel keeps a layout rounded down from cutting
                            // the label that fits.
                            .when(numeric, |data_type| {
                                data_type
                                    .max_w(px(self.data_type_width(&label).ceil() + 1.))
                                    .text_right()
                            })
                            .child(label)
                    }),
            )
            .child(
                div()
                    .when(!numeric, |control| control.ml_auto())
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .map(|control| match key {
                        Some((_, ascending)) => control.child(
                            icon(match ascending {
                                true => icon::SORT_UP,
                                false => icon::SORT_DOWN,
                            })
                            .size(px(layout::grid(12.)))
                            .text_color(text),
                        ),
                        // Faint rather than absent: a header that shows nothing
                        // until it is clicked does not read as clickable. And
                        // absent rather than faint where a click would do
                        // nothing, which is the same rule the other way round.
                        None => control.children(self.sortable.then(|| {
                            icon(icon::SORTABLE)
                                .size(px(layout::grid(12.)))
                                .text_color(faint)
                        })),
                    })
                    // Only worth saying which key this is when there is more
                    // than one of them.
                    .children(key.filter(|_| self.sort.len() > 1).map(|(position, _)| {
                        div()
                            .text_size(px(layout::grid(layout::TEXT_XS)))
                            .text_color(muted)
                            .child((position + 1).to_string())
                    })),
            )
            // The click goes to the workspace, which knows whether this view
            // is sorted by the server -- a change to the SQL and a re-run --
            // or in memory. A modified click picks the column instead, and
            // stops here so the library's own header click does not select
            // the column over it.
            .on_click(cx.listener(move |table, event: &ClickEvent, window, cx| {
                let modifiers = event.modifiers();
                if !(modifiers.shift || modifiers.secondary()) {
                    window.dispatch_action(Box::new(crate::SortColumn { column: col_ix }), cx);
                    return;
                }
                cx.stop_propagation();
                table.focus_handle(cx).focus(window, cx);
                table
                    .delegate_mut()
                    .click_column(col_ix, modifiers.shift, modifiers.secondary());
                table.clear_selection(cx);
            }))
    }

    fn data_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (text, muted, faint, edited_bg, active_ring, divider, number, palette) = {
            let t = theme(cx);
            (
                t.text,
                t.text_muted,
                t.text_faint,
                t.edited,
                t.accent,
                t.border,
                t.syntax_function,
                *t,
            )
        };
        let numeric = self.is_numeric_column(col_ix);
        let base = div()
            .id(("cell", row_ix * self.columns.len() + col_ix))
            .relative()
            .size_full()
            .px(px(layout::SPACE_SM))
            // A ring rather than a wash: the pending-edit wash is taken, and
            // the active cell has to be distinguishable while wearing it.
            // Unconditional width so the ring appearing costs the row no
            // reflow -- gpui lays a border out whether or not there is a
            // colour to paint it with.
            .border_1()
            .when(self.active == Some((row_ix, col_ix)), |cell| {
                cell.border_color(active_ring)
            })
            // Over the pending-edit wash, as a row's selection is.
            .when(self.cell_picked(row_ix, col_ix), |cell| {
                cell.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(palette.selection),
                )
            })
            .flex()
            .items_center()
            .child(
                div()
                    .absolute()
                    // Out over the cell's own border, which insets every edge
                    // by a pixel: the header's hairline sits on the column edge
                    // and runs the height of the row.
                    .top(px(-1.))
                    .bottom(px(-1.))
                    .right(px(-1.))
                    .w(px(1.))
                    .bg(divider),
            )
            // The row menu is the library's, and it records the row a right
            // click landed on and never the column, so the cell is pinned here
            // the way the left click pins it. Focus with it: the menu dispatches
            // its action into whatever holds focus when it is confirmed.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |table, _, window, cx| {
                    let handle = table.focus_handle(cx);
                    handle.focus(window, cx);
                    let grid = table.delegate_mut();
                    grid.right_click_cell(row_ix, col_ix);
                    grid.set_active(row_ix, col_ix);
                    grid.focus = Some(handle);
                    // Picked cells are painted one by one, and the library's
                    // row would paint the whole row over them. Its event still
                    // has to come: it is what stages an input the move closed.
                    if grid.picks_cells() {
                        table.clear_selection(cx);
                        return;
                    }
                    grid.pointer_row = Some(row_ix);
                    table.set_selected_row(row_ix, cx);
                }),
            )
            // A plain cell click must establish the anchor before Shift is
            // pressed, exactly as a click on its row number does.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, event: &gpui::MouseDownEvent, window, cx| {
                    // A click on the cell being edited belongs to its input.
                    // `click_row` would focus the table and strand the input
                    // without the keyboard. Refocused explicitly because a
                    // click in the padding around the text misses the input's
                    // own hitbox, and `prevent_default` keeps the table's
                    // tracked focus from taking it back after this listener.
                    if let Some(editing) = table
                        .delegate()
                        .editing
                        .as_ref()
                        .filter(|editing| (editing.row, editing.col) == (row_ix, col_ix))
                    {
                        if let Some(open) = editing.input.clone() {
                            open.input.focus_handle(cx).focus(window, cx);
                        }
                        window.prevent_default();
                        return;
                    }
                    click_row(table, row_ix, Some(col_ix), event, window, cx);
                }),
            );

        if let Some(input) = self.editing_input(row_ix, col_ix, window, cx) {
            // Only while the input has the keyboard: it stays open when the
            // palette, a dialog or the editor takes that, and the list is
            // painted over everything.
            let focused = input.focus_handle(cx).is_focused(window);
            let card = self.open_card().filter(|card| {
                let text = input.read(cx).value();
                card.update(cx, |card, cx| {
                    card.follow(&text, window, cx);
                    card.is_shown() && (focused || card.has_focus(window, cx))
                })
            });
            let choices = focused.then(|| self.open_choices(cx)).flatten();
            let list = choices.map(|choices| {
                let pick = cx.listener(|table, nth: &usize, window, cx| {
                    if let Some(choices) = table.delegate_mut().open_choices(cx) {
                        choices.highlight(*nth);
                    }
                    pick_choice(table, window, cx);
                });
                crate::choices::list(choices, layout::grid(layout::TEXT_MD), theme(cx), pick)
            });
            return base
                .children(list)
                .children(card.map(|card| crate::date_card::under_input(&card, &palette, cx)))
                .bg(edited_bg)
                .gap(px(layout::SPACE_SM))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&input)
                            // The cell is the frame; a second border and
                            // background inside one would read as a control in
                            // a hole.
                            .appearance(false)
                            .px_0()
                            // The cell is the frame, so take its height rather
                            // than the control's own `rems`-based one, which is
                            // sized for a standalone field and overflows the
                            // row.
                            .h_full()
                            .text_size(px(layout::grid(layout::TEXT_MD)))
                            .when(numeric, |input| input.text_right()),
                    ),
                )
                .children(self.text_kind(row_ix, col_ix).map(|_| {
                    icon_button(
                        "edit-cell-text",
                        icon::TEXT_EDITOR,
                        Tone::Quiet,
                        Control::Inline,
                        palette,
                    )
                    .debug_selector(|| "edit-cell-text".into())
                    .tab_stop(false)
                    .tooltip(crate::i18n::t("result_grid.edit_in_a_larger_editor"))
                    .on_click(|_, window, cx| {
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(crate::actions::EditText), cx);
                    })
                }))
                // The library's row click would reselect the row under the
                // caret, the same reason the read-only cell stops it.
                .on_click(|_, _, cx| cx.stop_propagation())
                // The input has focus, so both keystrokes arrive here on their
                // way out of it. Consumed rather than propagated: `escape`
                // otherwise goes on to the table's own binding for it, which
                // clears the selection the edit was opened from.
                .on_action(cx.listener(
                    move |table, _: &gpui_component::input::Enter, window, cx| {
                        pick_choice(table, window, cx);
                    },
                ))
                .on_action(cx.listener(
                    move |table, _: &gpui_component::input::Escape, window, cx| {
                        cx.stop_propagation();
                        cx.notify();
                        // The list goes first and alone, as in the row panel
                        // and the form; the edit goes with the next.
                        if table.delegate_mut().close_choices(window, cx) {
                            return;
                        }
                        table.delegate_mut().cancel_edit();
                        table.focus_handle(cx).focus(window, cx);
                    },
                ))
                // The input hands `left` at its start and `right` at its end up
                // to its ancestors, where the table's own bindings for the same
                // keys would move the ring off the cell and drop the edit.
                // Swallowed here, so the caret never leaves the cell by arrow.
                .on_action(|_: &gpui_component::input::MoveLeft, _, cx| cx.stop_propagation())
                .on_action(|_: &gpui_component::input::MoveRight, _, cx| cx.stop_propagation())
                // Captured rather than bubbled: a single-line input swallows
                // `up` and `down` without doing anything, so they would never
                // reach a listener below it.
                .capture_action(cx.listener(
                    |table, _: &gpui_component::input::MoveUp, window, cx| {
                        step_or_highlight(table, -1, window, cx)
                    },
                ))
                .capture_action(cx.listener(
                    |table, _: &gpui_component::input::MoveDown, window, cx| {
                        step_or_highlight(table, 1, window, cx)
                    },
                ))
                // `tab` reaches here the same way (the input is single-line, so
                // it never indents), and gets the spreadsheet meaning instead of
                // the table's: keep the value, then move along the row.
                .on_action(cx.listener(
                    |table, _: &gpui_component::input::IndentInline, window, cx| {
                        tab_from_input(table, Step::Cols(1), window, cx)
                    },
                ))
                .on_action(cx.listener(
                    |table, _: &gpui_component::input::OutdentInline, window, cx| {
                        tab_from_input(table, Step::Cols(-1), window, cx)
                    },
                ));
        }

        // A pending value is painted from the pending set; `result.rows`
        // stays exactly as fetched. An added row has no fetched value at all,
        // so its cells come from the row's own list.
        let pending = self.pending_at(row_ix, col_ix);
        let added = self.added_row(row_ix).is_some();
        let staged = self.pending_value(row_ix, col_ix);
        // Which word the italic branch below paints. A staged keyword has no
        // `shown`, so it falls into the same branch a fetched NULL does while
        // still wearing the edited wash — but it must say which keyword, or a
        // staged `DEFAULT` would read as a staged `NULL`. An added row's
        // untouched cell holds nothing yet, which is not a NULL: it says what
        // the server will do where the column has a default, and nothing where
        // it has none.
        let keyword = match staged {
            Some(NewValue::Default) => DEFAULT_LABEL,
            None if added && self.offers_default(col_ix) => DEFAULT_LABEL,
            None if added || self.missing(row_ix, col_ix) => SharedString::default(),
            _ => NULL_LABEL,
        };
        let (cell, unparsed) = match (pending, staged) {
            (Some(pending), _) => (pending.shown.clone(), false),
            (None, Some(value)) => (pending_shown(value), false),
            (None, None) => match self.painted(row_ix, col_ix) {
                Some((shown, unparsed)) => (Some(shown), unparsed),
                None => (None, false),
            },
        };

        let follows_a_key = self.follows_a_key(col_ix)
            // A NULL references nothing, so there is nothing to follow it to.
            && self.cell(row_ix, col_ix).is_some();
        let group = follows_a_key
            .then(|| self.follow_group(col_ix).cloned())
            .flatten();

        // A deleted row's ink is faint and struck through, so the deletion
        // reads without the wash's colour.
        let deleted = self.is_marked(row_ix);
        base.overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_color(match (cell.is_some() && !deleted, numeric) {
                (false, _) => faint,
                (true, _) if unparsed => muted,
                (true, true) => number,
                (true, false) => text,
            })
            .when(deleted, |cell| cell.line_through())
            // Italic so a NULL cannot be mistaken for the four-letter string.
            .when(cell.is_none(), |cell| cell.italic())
            // The whole added row is new, so no one of its cells is "edited".
            .when(staged.is_some() && !added, |cell| cell.bg(edited_bg))
            // The value is the child that gives way, beside an arrow or not.
            // Bare text in a row does not shrink and a flex container does not
            // ellipsise its own text, so a value as wide as its column -- every
            // cell of a column of 32-character keys -- either pushed the arrow
            // past the clipped edge or was cut with no ellipsis.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .when(numeric, |value| value.text_right())
                    .child(crate::selectable::grid_value(
                        cell.unwrap_or(keyword),
                        muted.into(),
                    )),
            )
            // A NULL is referenced by nothing, so it has no arrow either.
            .children(
                self.cell(row_ix, col_ix)
                    .and_then(|_| self.reference_menu(col_ix))
                    .map(|_| {
                        icon_button(
                            ("references", row_ix * self.columns.len() + col_ix),
                            icon::REFERENCED_BY,
                            Tone::Quiet,
                            Control::Inline,
                            palette,
                        )
                        // Pinned on the way down, so the action the click
                        // dispatches finds this cell active and the table
                        // focused, the way the cell menu's right click does.
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |table, event: &gpui::MouseDownEvent, window, cx| {
                                let handle = table.focus_handle(cx);
                                handle.focus(window, cx);
                                let grid = table.delegate_mut();
                                grid.set_active(row_ix, col_ix);
                                grid.focus = Some(handle);
                                grid.reference_anchor = Some(event.position);
                                cx.notify();
                            }),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(ShowReferences), cx);
                        })
                    }),
            )
            // The workspace owns the statement and the tabs and the grid owns
            // neither, so this leaves exactly as a header's sort click does.
            .children(group.map(|_| {
                div()
                    .id(("follow-key", row_ix * self.columns.len() + col_ix))
                    // A square at the trailing edge rather than a glyph
                    // trailing the text: somewhere to aim, in the same place in
                    // every row. It keeps its room while hidden and the value
                    // ellipsises around it, the way a header's name does around
                    // its sort control -- so nothing reflows under the pointer,
                    // and the arrow needs no ground of its own to stay legible.
                    .flex_shrink_0()
                    .h_full()
                    .aspect_square()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(faint)
                    .hover(|button| button.text_color(text))
                    .child(icon(icon::FOLLOW_KEY).size(px(layout::grid(14.))))
                    .on_click(cx.listener(move |table, _, window, cx| {
                        // The action follows the active cell, and this one is
                        // only hovered: without the move it would open the row
                        // the ring happens to be on instead of the row clicked.
                        table.delegate_mut().set_active(row_ix, col_ix);
                        // Or the cell underneath takes the click as a move of
                        // the ring it is already on.
                        cx.stop_propagation();
                        window.dispatch_action(Box::new(crate::FollowForeignKey), cx);
                    }))
            }))
            // Dispatched rather than editing the cell here, so the mouse and
            // the keystroke cannot drift -- and so a refusal (a mode below
            // Read-write, a key or computed column) reaches the same
            // explanation `EditCell` already gives from the keyboard.
            .on_double_click(cx.listener(move |table, _, window, cx| {
                let grid = table.delegate_mut();
                grid.set_active(row_ix, col_ix);
                // A row that opens as a result of its own opens from any cell
                // there is no edit to begin in.
                let opens = grid.opened.is_some() && !grid.editable(row_ix, col_ix);
                match opens {
                    true => window.dispatch_action(Box::new(crate::FollowForeignKey), cx),
                    false => window.dispatch_action(Box::new(crate::EditCell), cx),
                }
                cx.notify();
            }))
            // The library's row click would select a toggled-off row again.
            .on_click(|_, _, cx| cx.stop_propagation())
    }
}

/// A left press on a row's gutter, or on its cell at `col`.
fn click_row(
    table: &mut TableState<ResultGrid>,
    row: usize,
    col: Option<usize>,
    event: &gpui::MouseDownEvent,
    window: &mut Window,
    cx: &mut Context<TableState<ResultGrid>>,
) {
    table.focus_handle(cx).focus(window, cx);
    let (shift, toggle) = (event.modifiers.shift, event.modifiers.secondary());
    let grid = table.delegate_mut();
    match col {
        Some(col) => {
            grid.click_cell(row, col, shift, toggle);
        }
        None => grid.click_row(row, shift, toggle),
    }
    // Both states paint blue. Updating the library on mouse-up leaves its
    // old highlight behind, indefinitely if the button is released elsewhere.
    // Picked cells are painted one by one, which a row of the library's
    // would paint over whole.
    if table.delegate().picks_cells() {
        table.clear_selection(cx);
    } else if table.delegate().selected_rows.contains(&row) {
        table.delegate_mut().pointer_row = Some(row);
        table.set_selected_row(row, cx);
    } else {
        table.clear_selection(cx);
    }
}

pub(crate) fn new_grid(
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Entity<TableState<ResultGrid>> {
    let grid = cx.new(|cx| {
        TableState::new(ResultGrid::empty(), window, cx)
            .col_movable(false)
            .col_resizable(true)
            .row_selectable(true)
            .col_selectable(true)
    });

    // The library's arrow keys move its own selection, which is a row or a
    // column and never a cell. Folded into the active cell here, they move the
    // ring instead -- so every grid is navigable by keyboard, and dbdelve needs
    // no arrow binding competing with the library's own actions.
    //
    // Hooked in the constructor because every relation tab builds its grid
    // through it: a subscription set up at one call site would leave the other
    // grid navigating an invisible selection.
    //
    // Every ring move ends in `SelectRow`, `ClearSelection` or `SelectColumn`, so
    // these three arms are the one consumer of the input a move closed and of the
    // row the ring left: the input's text is staged, and a Row view sends the row.
    cx.subscribe(
        &grid,
        |workspace, table, event: &TableEvent, cx| match event {
            TableEvent::SelectRow(row) => {
                let row = *row;
                table.update(cx, |table, cx| {
                    table.delegate_mut().select_row(row);
                    cx.notify();
                });
                workspace.flush_left_row(&table, cx);
            }
            TableEvent::ColumnWidthsChanged(widths) => {
                let widths = widths.get(GUTTER..).unwrap_or_default().to_vec();
                table.update(cx, |table, _| {
                    table.delegate_mut().set_drawn_widths(&widths)
                });
            }
            TableEvent::SelectColumn(col) => {
                let col = *col;
                table.update(cx, |table, cx| {
                    // Selecting a fixed column (the gutter or a pinned one) makes
                    // the library scroll to the first column that scrolls instead.
                    // A fixed column is always in view, so put the offset back
                    // before the frame that would show the jump. Caught here
                    // because arrows, tab and header clicks all select inside the
                    // library, past any hook of ours.
                    if col < GUTTER + table.delegate().pinned {
                        let mut offset = table.horizontal_scroll_handle.offset();
                        offset.x = table.delegate().painted_x;
                        table.horizontal_scroll_handle.set_offset(offset);
                    }
                    let Some(col) = col
                        .checked_sub(GUTTER)
                        .and_then(|position| table.delegate().column_at(position))
                    else {
                        return;
                    };
                    table.delegate_mut().select_col(col);
                    cx.notify();
                });
                // A column move inside the row closes an input too, and a
                // record left for a later row move would stage over an edit
                // made in between.
                workspace.flush_left_row(&table, cx);
            }
            TableEvent::ClearSelection => {
                table.update(cx, |table, cx| {
                    table.delegate_mut().selected_row = None;
                    cx.notify();
                });
                workspace.flush_left_row(&table, cx);
            }
            _ => {}
        },
    )
    .detach();

    grid
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Column as DbColumn;
    use crate::db::rows;

    fn column(name: &str) -> DbColumn {
        DbColumn {
            name: name.into(),
            data_type: None,
        }
    }

    fn typed(name: &str, data_type: &str) -> DbColumn {
        DbColumn {
            name: name.into(),
            data_type: Some(data_type.into()),
        }
    }

    #[test]
    fn an_empty_document_cursor_still_has_a_json_result() {
        let grid = ResultGrid::new(QueryResult::default(), Mode::ReadOnly)
            .with_engine(db::Engine::MongoDb);
        assert!(!grid.has_json_rows());
        let grid = ResultGrid::new(
            QueryResult {
                empty_document_rows: true,
                ..QueryResult::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::MongoDb);
        assert!(grid.has_json_rows());
        assert_eq!(grid.json_rows(), "[]");
    }

    #[test]
    fn a_restored_document_keeps_its_json_copy_warning_and_type_wrappers() {
        for (checked, warn) in [(Some(true), true), (Some(false), false), (None, true)] {
            let grid = ResultGrid::new(
                QueryResult {
                    columns: vec![typed("n", "object")],
                    rows: vec![db::Row::new([Some(r#"{"a":{"$numberLong":"7"}}"#)]).unwrap()],
                    cell_types: vec![vec!["object"]],
                    ambiguous_json: checked,
                    ..Default::default()
                },
                Mode::ReadOnly,
            )
            .with_engine(db::Engine::MongoDb);
            let saved = serde_json::to_string(&grid.stored()).unwrap();
            let restored =
                ResultGrid::restored(&serde_json::from_str(&saved).unwrap(), Mode::ReadOnly)
                    .with_engine(db::Engine::MongoDb);
            assert_eq!(restored.json_copy_warning().is_some(), warn);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&restored.json_rows()).unwrap(),
                serde_json::json!([{"n": {"a": {"$numberLong":"7"}}}])
            );
        }
    }

    #[test]
    fn a_document_read_back_keeps_json_copy_warnings_conservative() {
        for (before, read, after, warn) in [
            (Some(false), Some(true), Some(true), true),
            (Some(true), Some(false), Some(true), true),
            (None, Some(true), Some(true), true),
            (None, Some(false), None, true),
            (Some(false), None, None, true),
            (Some(false), Some(false), Some(false), false),
        ] {
            let columns = vec![typed("_id", "int"), typed("payload", "object")];
            let payload = |checked| {
                if checked == Some(true) {
                    r#"{"a":{"$numberLong":"7"}}"#
                } else {
                    "{}"
                }
            };
            let mut grid = ResultGrid::new(
                QueryResult {
                    columns: columns.clone(),
                    rows: vec![
                        db::Row::new([Some("1"), Some("{}")]).unwrap(),
                        db::Row::new([Some("2"), Some(payload(before))]).unwrap(),
                    ],
                    cell_types: vec![vec!["int", "object"]; 2],
                    edit: Some(EditTarget {
                        columns: vec![Some("_id".into()), Some("payload".into())],
                        keys: vec![0],
                        ..Default::default()
                    }),
                    ambiguous_json: before,
                    ..Default::default()
                },
                Mode::ReadWrite,
            )
            .with_engine(db::Engine::MongoDb);
            let reread = QueryResult {
                columns,
                rows: vec![db::Row::new([Some("1"), Some(payload(read))]).unwrap()],
                cell_types: vec![vec!["int", "object"]],
                ambiguous_json: read,
                ..Default::default()
            };

            assert!(grid.place_read_back(0, &reread, &[]));
            assert_eq!(grid.result.ambiguous_json, after, "{before:?}, {read:?}");
            assert_eq!(grid.json_copy_warning().is_some(), warn);
        }
    }

    #[test]
    fn json_rows_keep_each_documents_types_and_skip_absent_fields() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: ["_id", "payload", "extra"].map(column).into(),
                rows: vec![
                    db::Row::new([
                        Some("0123456789abcdef01234567"),
                        Some(r#"{"a":[1,true]}"#),
                        None,
                    ])
                    .unwrap(),
                    db::Row::new([Some("7"), Some(r#"{"a":[1,true]}"#), None]).unwrap(),
                ],
                cell_types: vec![
                    vec!["objectId", "object", db::MISSING],
                    vec!["long", "string", "null"],
                ],
                ..Default::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::MongoDb);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&grid.json_rows()).unwrap(),
            serde_json::json!([
                {"_id": {"$oid": "0123456789abcdef01234567"}, "payload": {"a": [1, true]}},
                {"_id": {"$numberLong":"7"}, "payload": r#"{"a":[1,true]}"#, "extra": null}
            ])
        );
    }

    #[test]
    fn json_rows_keep_sql_column_order_duplicate_names_and_exact_numbers() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![
                    typed("v", "numeric"),
                    typed("v", "JSONB"),
                    typed("v_2", "text"),
                ],
                rows: vec![
                    db::Row::new([
                        Some("123456789012345678901234567890.50"),
                        Some(r#"{"n":1.50,"n":2}"#),
                        Some("[1.50]"),
                    ])
                    .unwrap(),
                ],
                ..Default::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::Postgres);
        assert_eq!(
            grid.json_rows(),
            "[\n  {\n    \"v\": 123456789012345678901234567890.50,\n    \"v_3\": {\"n\":1.50,\"n\":2},\n    \"v_2\": \"[1.50]\"\n  }\n]"
        );
    }

    #[test]
    fn json_rows_read_sql_booleans_by_column_type() {
        for (engine, data_type, yes, no) in [
            (db::Engine::Postgres, "bool", "t", "f"),
            (db::Engine::Postgres, "BOOLEAN", "TrUe", "FaLsE"),
            (db::Engine::SqlServer, "bit", "1", "0"),
            (db::Engine::ClickHouse, "Nullable(Bool)", "1", "0"),
        ] {
            let grid = typed_column(
                Some(data_type),
                &[Some(yes), Some(no), Some("unknown"), None],
            )
            .with_engine(engine);
            let json = grid.json_rows();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json).unwrap(),
                serde_json::json!([{"a": true}, {"a": false}, {"a": "unknown"}, {"a": null}]),
                "{data_type}"
            );
            assert_eq!(grid.json_snapshot().preview(json.len()).text, json);
        }
    }

    #[test]
    fn json_rows_keep_non_json_numbers_and_unrecognized_types_as_text() {
        for (data_type, values) in [
            ("float8", &["NaN", "Infinity", "-inf", "00012"][..]),
            ("unknown", &["true", "12", "[1]"][..]),
            ("bit", &["1", "0"][..]),
        ] {
            let cells: Vec<_> = values.iter().copied().map(Some).collect();
            let grid = typed_column(Some(data_type), &cells).with_engine(db::Engine::Postgres);
            let expected: Vec<_> = values
                .iter()
                .map(|value| serde_json::json!({"a": value}))
                .collect();
            assert_eq!(
                serde_json::from_str::<Vec<serde_json::Value>>(&grid.json_rows()).unwrap(),
                expected,
                "{data_type}"
            );
        }
    }

    #[test]
    fn json_rows_keep_redis_cell_types_over_column_types() {
        use crate::redis_cmd::edit::{INTEGER, JSON, STRING};

        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("a", "string")],
                rows: [
                    db::Row::new([Some("12")]).unwrap(),
                    db::Row::new([Some("12")]).unwrap(),
                    db::Row::new([Some("[1.50]")]).unwrap(),
                ]
                .into(),
                cell_types: vec![vec![INTEGER], vec![STRING], vec![JSON]],
                ..Default::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::Redis);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&grid.json_rows()).unwrap(),
            serde_json::json!([{"a": 12}, {"a": "12"}, {"a": [1.5]}])
        );
    }

    #[test]
    fn a_json_preview_is_the_leading_whole_rows_of_the_full_array() {
        let grid = typed_column(
            Some("text"),
            &[Some("first"), Some("second"), Some("third")],
        );
        let all = grid.json_rows();
        let rows = grid.json_snapshot();
        assert_eq!(rows.preview(all.len()).text, all);
        let preview = rows.preview(all.len() - 1);
        assert_eq!((preview.shown, preview.total), (2, 3));
        assert!(preview.text.len() < all.len());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&preview.text).unwrap(),
            serde_json::json!([{"a": "first"}, {"a": "second"}])
        );
        assert!(all.starts_with(preview.text.trim_end_matches("\n]")));

        // A first row whose text alone is over the budget is not written.
        let large = rows.preview(4);
        assert_eq!(
            (large.text.as_str(), large.shown, large.total),
            ("[]", 0, 3)
        );
    }

    #[test]
    fn a_superseded_copy_stops_between_batches() {
        let grid = typed_column(Some("text"), &[Some("a"); 1024]);
        let checks = std::cell::Cell::new(0);
        let copy = grid.json_snapshot().all_while(|| {
            checks.set(checks.get() + 1);
            checks.get() == 1
        });
        assert!(copy.is_none());
        assert_eq!(checks.get(), 2);
    }

    #[test]
    fn a_json_snapshot_keeps_the_rows_it_was_taken_with() {
        let mut grid = typed_column(Some("text"), &[Some("b"), Some("a")]);
        let before = grid.json_snapshot();
        grid.sort_in_memory(vec![(0, true)]);
        assert!(grid.replace_row(0, db::Row::new([Some("edited")]).unwrap()));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&before.all_while(|| true).unwrap()).unwrap(),
            serde_json::json!([{"a": "b"}, {"a": "a"}])
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&grid.json_rows()).unwrap(),
            serde_json::json!([{"a": "edited"}, {"a": "b"}])
        );
    }

    #[test]
    fn a_json_preview_counts_escapes_and_indentation_against_its_budget() {
        // Eight bytes of text that escape to forty-eight.
        let controls = "\u{1}".repeat(8);
        let grid = typed_column(Some("text"), &[Some(controls.as_str())]);
        let budget = 30;
        assert!(controls.len() <= budget && grid.json_rows().len() > budget);
        let preview = grid.json_snapshot().preview(budget);
        assert_eq!((preview.text.as_str(), preview.shown), ("[]", 0));

        // A document whose nesting each pretty-printed level indents further.
        let nested = format!("{}1{}", "[".repeat(16), "]".repeat(16));
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![Some(nested.clone())], vec![Some("[]".into())]]),
                cell_types: vec![vec!["array"], vec!["array"]],
                ..Default::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::MongoDb);
        let all = grid.json_rows();
        let first_row = all.find("},").unwrap() + 1;
        let cut = grid.json_snapshot().preview(first_row + 1);
        assert_eq!((cut.text.as_str(), cut.shown), ("[]", 0));
        for budget in [first_row + 2, first_row + 3, all.len() - 1] {
            let preview = grid.json_snapshot().preview(budget);
            assert!(preview.text.len() <= budget, "{budget}");
            assert_eq!(preview.shown, 1, "{budget}");
            serde_json::from_str::<serde_json::Value>(&preview.text).unwrap();
        }
        let short = grid.json_snapshot().preview(nested.len() + 4);
        assert_eq!((short.text.as_str(), short.shown), ("[]", 0));

        // Rows of absent fields alone still spend the budget.
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![None]; 1_000]),
                cell_types: vec![vec![db::MISSING]; 1_000],
                ..Default::default()
            },
            Mode::ReadOnly,
        )
        .with_engine(db::Engine::MongoDb);
        let empty = grid.json_snapshot().preview(53);
        assert_eq!((empty.shown, empty.total), (8, 1_000));
        assert!(empty.text.len() <= 53);
    }

    #[test]
    fn rows_held_for_their_types_stream_in_as_the_finished_result_shows_them() {
        let point = "0101000000000000000000F03F000000000000F03F";
        let feed = db::Feed::default();
        feed.await_types(std::time::Instant::now() + std::time::Duration::from_secs(60));
        feed.begin(vec![column("n"), column("p")]);
        feed.push(db::Row::new([Some("1234567"), Some(point)]).unwrap());
        assert_eq!(feed.take().set, 0, "held until the describe answers");

        feed.describe(vec!["int4".into(), "geometry".into()]);
        let fed = feed.take();
        let mut streamed = ResultGrid::new(
            QueryResult {
                columns: fed.columns,
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .streaming(fed.set);
        streamed.append_rows(fed.rows);

        let mut finished = ResultGrid::new(
            QueryResult {
                columns: vec![typed("n", "int4"), typed("p", "geometry")],
                rows: rows(vec![vec![Some("1234567".into()), Some(point.into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        finished.apply_rendered(db::render(db::unrendered(
            db::Engine::Postgres,
            finished.result(),
        )));

        for col in 0..2 {
            assert_eq!(streamed.shown(0, col), finished.shown(0, col));
        }
        assert!(streamed.is_numeric_column(0));
        assert!(db::unrendered(db::Engine::Postgres, streamed.result()).is_empty());
    }

    #[test]
    fn rows_held_for_a_describe_go_once_the_statement_is_over() {
        let feed = db::Feed::default();
        feed.await_types(std::time::Instant::now() + std::time::Duration::from_secs(60));
        feed.begin(vec![column("n")]);
        feed.push(db::Row::new([Some("1")]).unwrap());
        assert!(feed.take().rows.is_empty());

        feed.release();
        assert_eq!(feed.take().rows, vec![vec![Some("1".to_string())]]);
    }

    #[test]
    fn rows_streamed_in_before_their_types_are_rendered_once_the_types_arrive() {
        let point = "0101000000000000000000F03F000000000000F03F";
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("n"), column("p")],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Postgres)
        .streaming(1);
        grid.append_rows(rows(vec![vec![Some("1".into()), Some(point.into())]]));

        grid.set_column_types(vec![typed("n", "int4"), typed("p", "geometry")]);
        let rendered = db::render(db::unrendered(db::Engine::Postgres, grid.result()));
        grid.apply_rendered(rendered);

        assert!(grid.is_numeric_column(0));
        let shown = grid.result().rows[0].get(1).unwrap_or_default();
        assert!(shown.starts_with("POINT"), "{shown}");
        // Rendered already, so a second pass finds nothing left to do.
        assert!(db::unrendered(db::Engine::Postgres, grid.result()).is_empty());
    }

    #[test]
    fn a_rendered_value_lands_only_where_the_cell_still_holds_what_was_rendered() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("p")],
                rows: rows(vec![vec![Some("moved".into())], vec![Some("0101".into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.apply_rendered(vec![
            (0, 0, "0101".into(), "POINT(1 1)".into()),
            (1, 0, "0101".into(), "POINT(2 2)".into()),
        ]);
        assert_eq!(grid.result().rows[0].get(0), Some("moved"));
        assert_eq!(grid.result().rows[1].get(0), Some("POINT(2 2)"));
    }

    fn value(text: &str) -> NewValue {
        NewValue::Value(text.into())
    }

    #[test]
    fn a_sort_in_memory_follows_its_column_by_name_into_the_next_result() {
        // The re-run moved `b` to the front and dropped `c`: the key on `b`
        // still finds it, and the one on `c` orders nothing rather than some
        // other column that now sits where `c` was.
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("b", "int4"), typed("a", "int4")],
                rows: rows(vec![
                    vec![Some("1".into()), Some("9".into())],
                    vec![Some("2".into()), Some("8".into())],
                ]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Postgres)
        .with_client_sort(Some(&[
            SortKey::new("\"c\"", true),
            SortKey::new("\"b\"", false),
        ]));

        assert_eq!(grid.sort, vec![(0, false)]);
        assert_eq!(grid.cell(0, 0), Some("2"));
        assert!(grid.sortable);
    }

    /// A grid over one column of untyped cells, which is enough to order rows by.
    fn grid_of(values: &[Option<&str>]) -> ResultGrid {
        typed_column(None, values)
    }

    /// A grid over one column named `a`, typed `data_type`.
    fn typed_column(data_type: Option<&str>, values: &[Option<&str>]) -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![DbColumn {
                    name: "a".into(),
                    data_type: data_type.map(str::to_string),
                }],
                rows: rows(
                    values
                        .iter()
                        .map(|value| vec![value.map(str::to_string)])
                        .collect(),
                ),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    /// Column 0's cells in the order `keys` puts the rows in.
    fn sorted<'a>(grid: &'a ResultGrid, keys: &[(usize, bool)]) -> Vec<Option<&'a str>> {
        grid.client_order(keys)
            .into_iter()
            .map(|row| grid.cell(row, 0))
            .collect()
    }

    #[test]
    fn a_number_column_sorts_by_value_and_a_text_column_by_its_text() {
        let values = [Some("10"), Some("9"), Some("-2.5"), Some("100")];
        let by_value = [Some("-2.5"), Some("9"), Some("10"), Some("100")];
        assert_eq!(
            sorted(&typed_column(Some("int4"), &values), &[(0, true)]),
            by_value
        );
        // What the server's own ORDER BY on a text column would say.
        assert_eq!(
            sorted(&typed_column(Some("text"), &values), &[(0, true)]),
            [Some("-2.5"), Some("10"), Some("100"), Some("9")]
        );
        // Nothing says what the column is, so a value that reads as a number is one.
        assert_eq!(sorted(&typed_column(None, &values), &[(0, true)]), by_value);
    }

    #[test]
    fn null_sorts_last_whichever_way_the_key_points() {
        let grid = typed_column(Some("int4"), &[None, Some("2"), Some("1")]);
        assert_eq!(sorted(&grid, &[(0, true)]), [Some("1"), Some("2"), None]);
        assert_eq!(sorted(&grid, &[(0, false)]), [Some("2"), Some("1"), None]);
    }

    #[test]
    fn text_order_matches_unicode_lowercase_across_an_ascii_prefix() {
        let values = [
            "",
            "A",
            "a",
            "Ab",
            "a_",
            "aK",
            "AK",
            "aİ",
            "Ai\u{307}",
            "ΣΣ",
            "Σς",
            "東京",
            "🦀",
        ];
        for a in values {
            for b in values {
                let expected = a
                    .chars()
                    .flat_map(char::to_lowercase)
                    .cmp(b.chars().flat_map(char::to_lowercase));
                assert_eq!(text_order(a, b), expected, "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn an_in_memory_sort_that_moves_nothing_keeps_the_shared_result() {
        let mut grid = four_row_grid();
        let result = grid.shared_result();
        grid.sort_in_memory(Vec::new());
        assert!(Arc::ptr_eq(&result, &grid.shared_result()));
        grid.set_active(2, 0);
        grid.sort_in_memory(vec![(0, true)]);
        assert!(Arc::ptr_eq(&result, &grid.shared_result()));
        assert_eq!(grid.active(), None);
        assert_eq!(grid.sort(), &[(0, true)]);
        assert!(grid.fetched.is_empty());
        grid.sort_in_memory(vec![(0, false)]);
        assert_eq!(result.rows[0].get(0), Some("0"));
        assert_eq!(grid.cell(0, 0), Some("3"));
    }

    #[test]
    fn clearing_a_client_sort_restores_streamed_rows_after_a_sorted_prefix() {
        let mut grid = four_row_grid();
        grid.sort_in_memory(vec![(0, false)]);
        grid.append_rows(rows(vec![vec![Some("4".into())]]));
        grid.sort_in_memory(Vec::new());
        assert_eq!(
            column_values(&grid, 0),
            [Some("0"), Some("1"), Some("2"), Some("3"), Some("4")]
        );
        grid.sort_in_memory(vec![(0, false)]);
        let _ = grid.take_rows();
        grid.append_rows(rows(vec![vec![Some("5".into())]]));
        grid.sort_in_memory(Vec::new());
        assert_eq!(column_values(&grid, 0), [Some("5")]);
    }

    #[test]
    fn text_sorts_without_regard_to_case_and_dates_sort_as_written() {
        let names = typed_column(
            Some("text"),
            &[Some("beta"), Some("Alpha"), Some("alpha2"), Some("Gamma")],
        );
        assert_eq!(
            sorted(&names, &[(0, true)]),
            [Some("Alpha"), Some("alpha2"), Some("beta"), Some("Gamma")]
        );

        let times = typed_column(
            Some("timestamptz"),
            &[
                Some("2024-10-02 09:00:00+00"),
                Some("2023-12-31 23:59:59+00"),
                Some("2024-10-02 10:00:00+00"),
            ],
        );
        assert_eq!(
            sorted(&times, &[(0, true)]),
            [
                Some("2023-12-31 23:59:59+00"),
                Some("2024-10-02 09:00:00+00"),
                Some("2024-10-02 10:00:00+00"),
            ]
        );
    }

    #[test]
    fn special_floats_and_mixed_fields_still_have_one_order() {
        // `sort_by` may panic on a comparison that is not a total order, and
        // NaN is where a naive float comparison stops being one.
        let floats = typed_column(
            Some("float8"),
            &[Some("NaN"), Some("1"), Some("-Infinity"), Some("Infinity")],
        );
        assert_eq!(
            sorted(&floats, &[(0, true)]),
            [Some("-Infinity"), Some("1"), Some("Infinity"), Some("NaN")]
        );

        // A document field: numbers by value first, then text, then the
        // field a document does not have. The string "10" is text.
        let field = ResultGrid::new(
            QueryResult {
                columns: vec![DbColumn {
                    name: "v".into(),
                    data_type: Some("mixed".into()),
                }],
                rows: rows(vec![
                    vec![Some("b".into())],
                    vec![Some("10".into())],
                    vec![None],
                    vec![Some("9".into())],
                    vec![Some("10".into())],
                ]),
                cell_types: vec![
                    vec!["string"],
                    vec!["int"],
                    vec![db::MISSING],
                    vec!["double"],
                    vec!["string"],
                ],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert_eq!(field.client_order(&[(0, true)]), [3, 1, 4, 0, 2]);
    }

    #[test]
    fn later_keys_break_earlier_ties_and_full_ties_keep_the_servers_order() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("team", "text"), typed("score", "int4")],
                rows: rows(
                    [("b", "1"), ("a", "2"), ("b", "2"), ("a", "2")]
                        .iter()
                        .map(|(team, score)| vec![Some(team.to_string()), Some(score.to_string())])
                        .collect(),
                ),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        // Rows 1 and 3 tie on both keys, so they stay in the order they came.
        assert_eq!(grid.client_order(&[(0, true), (1, false)]), [1, 3, 2, 0]);
        assert_eq!(grid.client_order(&[]), [0, 1, 2, 3]);
    }

    /// A grid over `id, note, total` where `id` is the key, `note` is an alias
    /// for the real column `body`, and `total` is computed. One column of each
    /// kind that editing has to tell apart.
    fn editable_grid() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note"), column("total")],
                rows: rows(vec![
                    vec![Some("7".into()), Some("first".into()), Some("1".into())],
                    vec![Some("8".into()), Some("second".into()), Some("2".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into()), None],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    /// The row menu names what Delete row does for the rows picked, and offers
    /// nothing where several are picked and only one is deleted at a time.
    #[test]
    fn the_delete_entry_is_named_by_what_it_does_to_the_rows_picked() {
        let mut grid = editable_grid();
        grid.click_row(0, false, false);
        assert_eq!(grid.delete_label(), None, "no surface pushed a delete");
        for (deletes, one, both) in [
            (RowDeletes::One, Some("Delete Row\u{2026}"), None),
            (
                RowDeletes::Selected,
                Some("Delete Row\u{2026}"),
                Some("Delete 2 Rows\u{2026}"),
            ),
            (
                RowDeletes::Marks,
                Some("Mark Row for Deletion"),
                Some("Mark 2 Rows for Deletion"),
            ),
        ] {
            grid.set_row_deletes(deletes);
            grid.click_row(0, false, false);
            assert_eq!(grid.delete_label().as_deref(), one, "{deletes:?}");
            grid.click_row(1, true, false);
            assert_eq!(grid.delete_label().as_deref(), both, "{deletes:?}");
        }
        assert!(grid.toggle_marks(&[0, 1]));
        assert_eq!(
            grid.delete_label().as_deref(),
            Some("Unmark 2 Rows for Deletion")
        );
        // An emptied selection picks nothing, whatever the ring is on.
        grid.click_row(0, false, true);
        grid.click_row(1, false, true);
        assert_eq!(grid.delete_label(), None);
    }

    #[test]
    fn a_cell_put_back_while_its_row_is_out_stays_staged_through_the_landing() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));
        let sent = grid.pending_cells(0);
        grid.begin_send(0, &sent);
        assert_eq!(grid.sending_row(), Some(0));

        // Put back as it was fetched while the UPDATE is out.
        assert!(grid.set_pending(0, 1, value("first")));
        assert_eq!(grid.pending_cells(0), vec![(1, value("first"))]);

        // The landing writes what was sent into the row and clears it; what
        // the user put back is what is left to send.
        let landed = rows(vec![vec![
            Some("7".into()),
            Some("changed".into()),
            Some("1".into()),
        ]]);
        assert!(grid.replace_row(0, landed[0].clone()));
        grid.clear_sent(0, &sent);
        grid.end_send(true);
        assert_eq!(grid.sending_row(), None);
        assert_eq!(grid.pending_cells(0), vec![(1, value("first"))]);

        // Once nothing is out, putting a cell back is no edit again.
        assert!(grid.set_pending(0, 1, value("changed")));
        assert_eq!(grid.pending_count(), 0);
    }

    #[test]
    fn a_binary_cell_put_back_while_its_row_is_out_stages_the_bytes_it_was_fetched_as() {
        let mut grid = bytes_grid(db::Engine::Postgres, "bytea", &[r"\x6869"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(grid.set_pending(0, 1, value("hey")));
        let sent = grid.pending_cells(0);
        assert_eq!(sent, vec![(1, NewValue::Bytes(b"hey".to_vec()))]);
        grid.begin_send(0, &sent);

        // The seed typed back while the UPDATE is out is an edit, of the bytes
        // the cell holds and not of the text it shows.
        assert!(grid.set_pending(0, 1, value("hi")));
        assert_eq!(
            grid.pending_cells(0),
            vec![(1, NewValue::Bytes(b"hi".to_vec()))]
        );

        // Refused, the row still holds those bytes, so it is no edit any more.
        grid.end_send(false);
        assert_eq!(grid.pending_count(), 0);
        assert!(grid.set_pending(0, 1, value("hi")));
        assert_eq!(grid.pending_count(), 0);
    }

    #[test]
    fn text_in_a_binary_column_put_back_while_its_row_is_out_stages_the_text_it_was_fetched_as() {
        // SQLite keeps text in a blob column: `6869` reads as hex `hi`, and
        // `hello` as no hex at all, yet the row holds the text either way.
        let mut grid = bytes_grid(db::Engine::Sqlite, "blob", &["6869", "hello"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Hex);
        for (row, fetched) in [(0, "6869"), (1, "hello")] {
            assert!(grid.set_pending(row, 1, value("4142")));
            let sent = grid.pending_cells(row);
            grid.begin_send(row, &sent);

            assert!(grid.set_pending(row, 1, value(fetched)), "{fetched}");
            assert_eq!(grid.pending_cells(row), vec![(1, value(fetched))]);
            let pending = grid.pending_row(row).expect("the row is named");
            let sets: Vec<(&str, NewValue)> = pending
                .sets
                .iter()
                .map(|(column, value)| (column.as_str(), value.clone()))
                .collect();
            let keys: Vec<(&str, &str)> = pending
                .keys
                .iter()
                .map(|(column, value)| (column.as_str(), value.as_str()))
                .collect();
            let statement = crate::sql::update_row(
                db::Engine::Sqlite,
                &pending.schema,
                &pending.table,
                &sets,
                &keys,
                &pending.types,
            )
            .expect("the row's update is written");
            assert!(
                statement.contains(&format!("\"payload\" = '{fetched}'")),
                "{statement}"
            );
            assert!(crate::sql::is_generated_write_on(
                db::Engine::Sqlite,
                &statement
            ));

            // Refused, the row still holds that text, so it is no edit any more.
            grid.end_send(false);
            assert_eq!(grid.pending_count(), 0, "{fetched}");
        }
    }

    #[test]
    fn a_cell_put_back_while_its_row_is_out_goes_when_the_send_is_refused() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));
        let sent = grid.pending_cells(0);
        grid.begin_send(0, &sent);
        assert!(grid.set_pending(0, 1, value("first")));

        // Nothing was written, so the row still holds what it was fetched as.
        grid.end_send(false);
        assert_eq!(grid.pending_count(), 0);

        // An edit to another value made while the row was out stays.
        assert!(grid.set_pending(0, 1, value("changed")));
        let sent = grid.pending_cells(0);
        grid.begin_send(0, &sent);
        assert!(grid.set_pending(0, 1, value("again")));
        grid.end_send(false);
        assert_eq!(grid.pending_cells(0), vec![(1, value("again"))]);
    }

    #[test]
    fn an_unknown_outcome_survives_a_memory_sort_and_clears_on_a_reread() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));
        assert!(!grid.outcome_unknown());

        grid.mark_outcome_unknown();
        assert!(grid.outcome_unknown());

        // Neither reordering rows the server was not asked about again nor
        // dropping the draft tells what the server holds.
        grid.sort_in_memory(vec![(1, true)]);
        assert!(grid.outcome_unknown(), "a sort in memory reads nothing");
        assert_eq!(grid.pending_count(), 1, "and the draft stays");
        grid.discard_pending();
        assert!(grid.outcome_unknown(), "a discarded draft is not a read");

        // The rows read from the server again replace the grid whole, as the
        // refresh does; edits carried over are the caller's.
        let reread = ResultGrid::new(
            QueryResult {
                columns: vec![column("id")],
                rows: rows(vec![vec![Some("7".into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert!(!reread.outcome_unknown());
    }

    #[test]
    fn the_ring_leaving_a_row_with_edits_is_marked_once() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![
                    vec![Some("7".into()), Some("first".into())],
                    vec![Some("8".into()), Some("second".into())],
                    vec![Some("9".into()), Some("third".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.select_row(0);
        assert!(grid.set_pending(0, 1, NewValue::Value("edited".into())));

        // A column move on one row leaves nothing behind.
        grid.select_col(1);
        assert_eq!(grid.take_left_row(), None);

        grid.select_row(1);
        assert_eq!(grid.take_left_row(), Some(0));
        assert_eq!(grid.take_left_row(), None, "taken once");

        // Row 1 holds no edit, so leaving it marks nothing.
        grid.select_row(2);
        assert_eq!(grid.take_left_row(), None);

        // A mark waiting for the workspace is not overwritten by a later move.
        grid.select_row(0);
        assert!(grid.set_pending(0, 1, NewValue::Value("again".into())));
        assert!(grid.set_pending(1, 1, NewValue::Value("also".into())));
        grid.select_row(1);
        grid.select_row(2);
        assert_eq!(grid.take_left_row(), Some(0));
        assert_eq!(grid.take_left_row(), None);
    }

    /// A grid whose columns have been told what the relation's structure says
    /// about them: `note` is `NOT NULL`, `depth` is a number with a default.
    fn marked_grid() -> ResultGrid {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note"), typed("depth", "int4")],
                rows: rows(vec![vec![
                    Some("7".into()),
                    Some("first".into()),
                    Some("1".into()),
                ]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("note".into()), Some("depth".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.mark_columns(&["note".to_string()], &["depth".to_string()]);
        grid
    }

    /// The same shape as [`editable_grid`], but with the editable column left
    /// NULL by the server: the one row a staged NULL has to be told apart from.
    fn grid_with_a_null() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![vec![Some("7".into()), None]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    /// The same shape again, but the NULL is in the *key* column: the row the
    /// server left unnameable.
    fn grid_with_a_null_key() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![vec![None, Some("first".into())]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    /// `a` is fixed, and `b` reads NULL in the second row; the target names a
    /// row by all three columns.
    fn every_column_grid(row_match: db::RowMatch) -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("a"), column("b"), column("c")],
                rows: rows(vec![
                    vec![Some("1".into()), Some("p".into()), Some("x".into())],
                    vec![Some("2".into()), None, Some("y".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "db".into(),
                    table: "t".into(),
                    columns: vec![Some("a".into()), Some("b".into()), Some("c".into())],
                    keys: vec![0, 1, 2],
                    row_match,
                    update: db::UpdateSpelling::AlterUpdate,
                }),
                read_only_reason: Some("Rows cannot be matched by value.".into()),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    #[test]
    fn a_row_named_by_every_column_carries_its_nulls_apart() {
        let grid = every_column_grid(db::RowMatch::EveryColumn { fixed: vec![0] });
        assert_eq!(
            grid.row_key(1),
            Some((
                "db".to_string(),
                "t".to_string(),
                vec![
                    ("a".to_string(), "2".to_string()),
                    ("c".to_string(), "y".to_string())
                ],
                vec!["b".to_string()]
            ))
        );
        assert_eq!(grid.row_key(9), None);
    }

    #[test]
    fn a_key_target_still_refuses_a_row_with_a_null_key() {
        let grid = every_column_grid(db::RowMatch::Key);
        assert_eq!(grid.row_key(0).map(|key| key.3), Some(Vec::new()));
        assert_eq!(grid.row_key(1), None);
    }

    #[test]
    fn under_every_column_the_fixed_columns_are_not_editable_and_the_rest_are() {
        let grid = every_column_grid(db::RowMatch::EveryColumn { fixed: vec![0] });
        assert!(!grid.editable(0, 0));
        assert!(grid.editable(0, 1));
        assert!(grid.editable(0, 2));
        let keyed = every_column_grid(db::RowMatch::Key);
        assert!(!keyed.editable(0, 0));
        assert!(!keyed.editable(0, 2));
    }

    #[test]
    fn a_pending_row_carries_the_nulls_and_the_update_spelling() {
        let mut grid = every_column_grid(db::RowMatch::EveryColumn { fixed: vec![0] });
        grid.pending.push(PendingEdit {
            row: 1,
            col: 2,
            value: NewValue::Value("z".into()),
            shown: None,
        });
        let [row] = &grid.pending_updates()[..] else {
            panic!("one pending row");
        };
        assert_eq!(row.null_keys, ["b"]);
        assert_eq!(row.update, db::UpdateSpelling::AlterUpdate);
        assert_eq!(
            grid.read_only_reason(),
            Some("Rows cannot be matched by value.")
        );
    }

    #[test]
    fn a_row_offers_its_whole_key_or_nothing_at_all() {
        // The same condition that makes a cell editable, because it is the same
        // question: can dbdelve name this row.
        let grid = editable_grid();
        assert_eq!(
            grid.row_key(1),
            Some((
                "public".to_string(),
                "measurements".to_string(),
                vec![("id".to_string(), "8".to_string())],
                Vec::new()
            ))
        );
        // A row index can outlive the rows it was taken from.
        assert_eq!(grid.row_key(9), None);
        // And a result dbdelve cannot trace to one table has no key anywhere.
        assert_eq!(grid_of(&[Some("x")]).row_key(0), None);
    }

    #[test]
    fn a_row_whose_key_the_server_left_null_cannot_be_named() {
        // `=` does not find a NULL, so a predicate built from one matches
        // nothing -- and a delete that matches nothing is not the delete the
        // confirmation described.
        assert_eq!(grid_with_a_null_key().row_key(0), None);
        // The same row is nameable when it is a non-key column that is NULL.
        assert!(grid_with_a_null().row_key(0).is_some());
    }

    #[test]
    fn a_fetched_cell_paints_flattened_and_its_number_as_stored() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("n", "int8"), column("ddl")],
                rows: rows(vec![vec![
                    Some("1234567".into()),
                    Some("CREATE\n  VIEW v".into()),
                ]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        assert_eq!(grid.shown(0, 0).as_deref(), Some("1234567"));
        assert_eq!(grid.shown(0, 1).as_deref(), Some("CREATE VIEW v"));
        assert_eq!(grid.cell(0, 0), Some("1234567"));
        assert_eq!(grid.cell(0, 1), Some("CREATE\n  VIEW v"));
    }

    #[test]
    fn a_cell_is_clipped_without_walking_a_huge_value_to_its_end() {
        // It runs on every frame a cell is on screen, so it may not cost the
        // size of the value: a blank tail after an early break stops at the
        // scan limit.
        let blank_tail = format!("x\n{}", " ".repeat(2_000_000));
        assert_eq!(clip(&blank_tail), "x…");
    }

    #[test]
    fn pending_edits_are_walked_in_reading_order_and_wrap() {
        let mut grid = editable_grid();
        Arc::make_mut(&mut grid.result)
            .edit
            .as_mut()
            .unwrap()
            .columns[2] = Some("total".into());
        assert_eq!(grid.pending_beside(false), None);

        assert!(grid.set_pending(1, 1, value("later")));
        assert!(grid.set_pending(0, 2, value("5")));
        assert!(grid.set_pending(0, 1, value("earlier")));
        assert_eq!(grid.pending_count(), 3);

        let walk = |grid: &mut ResultGrid, back| {
            let to = grid.pending_beside(back).unwrap();
            grid.set_active(to.0, to.1);
            to
        };
        assert_eq!(walk(&mut grid, false), (0, 1));
        assert_eq!(walk(&mut grid, false), (0, 2));
        assert_eq!(walk(&mut grid, false), (1, 1));
        assert_eq!(walk(&mut grid, false), (0, 1));
        assert_eq!(walk(&mut grid, true), (1, 1));
        assert_eq!(walk(&mut grid, true), (0, 2));

        // With no ring yet, back starts from the bottom.
        grid.active = None;
        assert_eq!(grid.pending_beside(true), Some((1, 1)));

        // From a cell that holds no edit, each way lands on its neighbour.
        grid.set_active(1, 0);
        assert_eq!(grid.pending_beside(false), Some((1, 1)));
        assert_eq!(grid.pending_beside(true), Some((0, 2)));
    }

    #[test]
    fn the_edit_walk_stops_at_added_rows_and_marked_rows() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("earlier")));
        assert!(grid.toggle_marks(&[1]));
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.set_pending(2, 1, value("third")));
        grid.set_active(0, 0);

        let walk = |grid: &mut ResultGrid, back| {
            let to = grid.pending_beside(back).unwrap();
            grid.set_active(to.0, to.1);
            to
        };
        assert_eq!(walk(&mut grid, false), (0, 1), "the staged cell");
        assert_eq!(walk(&mut grid, false), (1, 0), "the marked row");
        assert_eq!(walk(&mut grid, false), (2, 1), "the added row, at its cell");
        assert_eq!(walk(&mut grid, false), (0, 1), "wraps");
        assert_eq!(walk(&mut grid, true), (2, 1));
        assert_eq!(walk(&mut grid, true), (1, 0));
        assert_eq!(walk(&mut grid, true), (0, 1));

        // An added row with nothing typed in it is still a stop.
        assert_eq!(grid.add_row(), Some(3));
        grid.set_active(2, 1);
        assert_eq!(walk(&mut grid, false), (3, 0));

        // With the first column hidden, a mark and an untouched added row
        // stop on the first one drawn, which a step does not un-hide.
        grid.hide_column(0);
        grid.set_active(0, 1);
        assert_eq!(walk(&mut grid, false), (1, 1), "the marked row");
        grid.set_active(2, 1);
        assert_eq!(walk(&mut grid, false), (3, 1), "the untouched added row");
    }

    #[test]
    fn a_pending_edit_leaves_the_fetched_rows_alone() {
        // The grid shows changed-against-server by holding both. Writing the
        // edit into `result.rows` would lose the server's value for good.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));

        assert_eq!(grid.result.rows[0].get(1), Some("first"));
        assert_eq!(grid.shown(0, 1).as_deref(), Some("first"));
        assert_eq!(grid.cell(0, 1), Some("first"));
        assert!(grid.has_pending());
    }

    #[test]
    fn replacing_a_row_leaves_every_other_row_and_its_edits_alone() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("one")));
        assert!(grid.set_pending(1, 1, value("two")));
        grid.set_active(1, 1);

        assert_eq!(grid.first_pending_row(), Some(0));
        assert!(grid.row_has_pending(0) && grid.row_has_pending(1));
        assert!(!grid.row_has_pending(2));
        let held = grid.pending_row(0).expect("row 0 is edited");
        assert_eq!(held.sets, vec![("body".to_string(), value("one"))]);
        assert_eq!(held.keys, vec![("id".to_string(), "7".to_string())]);
        assert!(grid.pending_row(2).is_none());

        let fetched = db::Row::new([Some("7"), Some("fresh"), Some("9")]).unwrap();
        assert!(grid.replace_row(0, fetched));
        assert_eq!(grid.result.rows[0].get(1), Some("fresh"));
        assert_eq!(grid.result.rows[0].get(2), Some("9"));
        assert_eq!(grid.cell(1, 1), Some("second"), "row 1 is as it was");
        assert_eq!(grid.active(), Some((1, 1)), "the ring stays");
        assert_eq!(grid.pending_value(1, 1), Some(&value("two")));
        assert_eq!(
            grid.pending_value(0, 1),
            Some(&value("one")),
            "the caller clears the edits it sent"
        );

        grid.discard_row(0);
        assert!(!grid.row_has_pending(0));
        assert_eq!(grid.pending_count(), 1);
        assert_eq!(grid.first_pending_row(), Some(1));

        let before = grid.result.rows.clone();
        let short = db::Row::new([Some("7")]).unwrap();
        assert!(!grid.replace_row(1, short));
        let fetched = db::Row::new([Some("7"), Some("x"), Some("y")]).unwrap();
        assert!(!grid.replace_row(2, fetched));
        assert_eq!(grid.result.rows, before);
    }

    /// A query's columns in another order than its table's: the read-back,
    /// the table's `SELECT *`, is placed by name, so the next edit of the row
    /// still names it by its own key.
    #[test]
    fn a_read_back_is_placed_by_column_name_and_the_next_edit_keeps_its_key() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("v"), column("id")],
                rows: rows(vec![
                    vec![Some("7".into()), Some("1".into())],
                    vec![Some("1".into()), Some("8".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "main".into(),
                    table: "t".into(),
                    columns: vec![Some("v".into()), Some("id".into())],
                    keys: vec![1],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        let read = QueryResult {
            columns: vec![column("id"), column("v")],
            rows: rows(vec![vec![Some("1".into()), Some("8".into())]]),
            ..QueryResult::default()
        };

        assert!(grid.place_read_back(0, &read, &[(0, value("8"))]));

        assert_eq!(grid.cell(0, 0), Some("8"));
        assert_eq!(grid.cell(0, 1), Some("1"));
        assert!(grid.set_pending(0, 0, value("9")));
        let next = grid.pending_row(0).expect("row 0 is edited");
        assert_eq!(next.keys, vec![("id".to_string(), "1".to_string())]);
    }

    #[test]
    fn a_document_read_back_puts_an_explicit_null_in_json() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: ["_id", "a", "b", "c"].map(column).into(),
                rows: vec![
                    db::Row::new([Some("1"), Some("7"), None, None]).unwrap(),
                    db::Row::new([Some("2"), Some("7"), Some("8"), Some("9")]).unwrap(),
                ],
                cell_types: vec![
                    vec!["int", "long", db::MISSING, db::MISSING],
                    vec!["int", "string", "int", "int"],
                ],
                edit: Some(EditTarget {
                    columns: ["_id", "a", "b", "c"].map(|name| Some(name.into())).into(),
                    keys: vec![0],
                    ..Default::default()
                }),
                ambiguous_json: Some(false),
                ..Default::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);
        let json = |grid: &ResultGrid| {
            serde_json::from_str::<serde_json::Value>(&grid.json_rows()).unwrap()
        };
        assert!(grid.set_pending(0, 2, NewValue::Null));
        assert!(grid.set_pending(1, 1, value("edited")));
        grid.set_send_failure(1, "Row changed".into());
        let revision = grid.fetched_revision();
        let before = serde_json::json!([
            {"_id": 1, "a": {"$numberLong": "7"}},
            {"_id": 2, "a": "7", "b": 8, "c": 9}
        ]);
        assert_eq!(grid.cell_type(0, 2), Some(db::MISSING));
        assert_eq!(grid.cell_type(0, 3), Some(db::MISSING));
        assert_eq!(json(&grid), before);

        let sent = [(2, NewValue::Null)];
        let read = QueryResult {
            columns: ["_id", "a", "b"].map(column).into(),
            rows: vec![db::Row::new([Some("1"), Some("7"), None]).unwrap()],
            cell_types: vec![vec!["int", "long", "null"]],
            ambiguous_json: Some(false),
            ..Default::default()
        };
        let tags: &[_] = &["int", "long", "null"];
        for (names, types) in [
            (["x", "a", "b"], Some(tags)),
            (["_id", "x", "b"], Some(tags)),
            (["_id", "a", "x"], Some(tags)),
            (["_id", "a", "a"], Some(tags)),
            (["_id", "a", "b"], Some(&[db::MISSING, "long", "null"])),
            (["_id", "a", "b"], Some(&tags[..2])),
            (["_id", "a", "b"], None),
        ] {
            let rejected = QueryResult {
                columns: names.map(column).into(),
                cell_types: types.into_iter().map(|tags| tags.to_vec()).collect(),
                ambiguous_json: Some(true),
                ..read.clone()
            };
            assert!(
                !grid.place_read_back(0, &rejected, &sent),
                "{names:?}, {types:?}"
            );
            assert_eq!(json(&grid), before);
            assert_eq!(grid.fetched_revision(), revision);
            assert_eq!(grid.result.ambiguous_json, Some(false));
        }
        assert!(grid.place_read_back(0, &read, &sent));

        assert_eq!(
            json(&grid),
            serde_json::json!([
                {"_id": 1, "a": {"$numberLong": "7"}, "b": null},
                {"_id": 2, "a": "7", "b": 8, "c": 9}
            ])
        );
        assert_eq!(grid.cell_type(0, 2), Some("null"));
        assert_eq!(grid.cell_type(0, 3), Some(db::MISSING));
        assert_eq!(grid.pending_value(0, 2), Some(&NewValue::Null));
        assert_eq!(grid.pending_value(1, 1), Some(&value("edited")));
        assert_eq!(grid.send_failure(), Some((1, "Row changed")));
        assert_eq!(grid.fetched_revision(), (revision.0, revision.1 + 1));
    }

    #[test]
    fn a_typed_read_back_can_land_in_a_grid_without_cell_types() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("_id", "int"), typed("payload", "string")],
                rows: vec![
                    db::Row::new([Some("1"), Some("7")]).unwrap(),
                    db::Row::new([Some("2"), Some("8")]).unwrap(),
                ],
                edit: Some(EditTarget {
                    columns: vec![Some("_id".into()), Some("payload".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..Default::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);
        let read = QueryResult {
            columns: ["_id", "payload"].map(column).into(),
            rows: vec![db::Row::new([Some("2"), Some("9")]).unwrap()],
            cell_types: vec![vec!["int", "long"]],
            ..Default::default()
        };
        assert!(grid.place_read_back(1, &read, &[(1, value("9"))]));

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&grid.json_rows()).unwrap(),
            serde_json::json!([
                {"_id": 1, "payload": "7"},
                {"_id": 2, "payload": {"$numberLong": "9"}}
            ])
        );
    }

    #[test]
    fn a_read_back_missing_a_shown_column_or_not_one_row_is_not_placed() {
        let mut grid = editable_grid();
        let before = grid.result.rows.clone();
        let read = |names: &[&str], held: Vec<Vec<Option<String>>>| QueryResult {
            columns: names.iter().map(|name| column(name)).collect(),
            rows: rows(held),
            ..QueryResult::default()
        };
        // `total` is computed in the query: no column of the table is it.
        let whole = read(
            &["id", "body", "total"],
            vec![vec![Some("7".into()), Some("x".into()), Some("1".into())]],
        );
        assert!(!grid.place_read_back(0, &whole, &[]));
        assert_eq!(grid.result.rows, before);

        let mut keyed = every_column_grid(db::RowMatch::EveryColumn { fixed: Vec::new() });
        let short = read(&["a", "b"], vec![vec![Some("1".into()), Some("q".into())]]);
        let revision = keyed.fetched_revision();
        assert!(!keyed.place_read_back(0, &short, &[(1, value("q"))]));
        assert_eq!(keyed.fetched_revision(), revision);
        let two = read(
            &["a", "b", "c"],
            vec![
                vec![Some("1".into()), Some("q".into()), Some("x".into())],
                vec![Some("1".into()), Some("q".into()), Some("x".into())],
            ],
        );
        assert!(!keyed.place_read_back(0, &two, &[(1, value("q"))]));
    }

    /// A row named by every value is read back by the values it was sent. One
    /// holding others is another row that already held the sent values, or
    /// the row as a trigger rewrote it: either way not placed.
    #[test]
    fn a_row_named_by_every_value_is_placed_only_as_it_was_sent() {
        let mut grid = every_column_grid(db::RowMatch::EveryColumn { fixed: Vec::new() });
        let read = |b: &str, c: &str| QueryResult {
            columns: vec![column("c"), column("b"), column("a")],
            rows: rows(vec![vec![Some(c.into()), Some(b.into()), Some("1".into())]]),
            ..QueryResult::default()
        };

        assert!(!grid.place_read_back(0, &read("q", "rewritten"), &[(1, value("q"))]));
        assert_eq!(grid.cell(0, 2), Some("x"));
        assert!(grid.place_read_back(0, &read("q", "x"), &[(1, value("q"))]));
        assert_eq!(grid.cell(0, 1), Some("q"));
    }

    #[test]
    fn several_edits_on_one_row_become_one_update() {
        // One statement per row, not per cell: two `UPDATE`s against the same
        // key would be two round trips writing over each other's work.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("once")));
        assert!(grid.set_pending(0, 1, value("twice")));

        let updates = grid.pending_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].schema, "public");
        assert_eq!(updates[0].table, "measurements");
        // The alias is resolved here, so the caller generates SQL against the
        // column the table actually has.
        assert_eq!(updates[0].sets, vec![("body".to_string(), value("twice"))]);
    }

    #[test]
    fn two_edited_rows_become_two_updates() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(1, 1, value("later")));
        assert!(grid.set_pending(0, 1, value("earlier")));

        let updates = grid.pending_updates();
        assert_eq!(updates.len(), 2);
        // In the order they were edited, so the batch reads the way it was made.
        assert_eq!(updates[0].keys, vec![("id".to_string(), "8".to_string())]);
        assert_eq!(updates[1].keys, vec![("id".to_string(), "7".to_string())]);
    }

    #[test]
    fn a_grid_survives_the_round_trip_through_a_snapshot() {
        // What reopening a profile shows. Every field here is one a person can
        // see is missing: a column that came back narrow, the sort arrows gone,
        // the ring on another cell.
        let mut grid = editable_grid();
        grid.sort = vec![(2, false), (0, true)];
        grid.set_drawn_widths(&[px(200.), px(190.), px(240.)]);
        grid.set_active(1, 2);
        // An edit nobody applied stays with the session that typed it.
        assert!(grid.set_pending(0, 1, value("changed")));

        let restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);

        assert_eq!(
            restored
                .columns()
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "note", "total"]
        );
        assert_eq!(
            restored
                .columns
                .iter()
                .map(|column| column.width)
                .collect::<Vec<_>>(),
            [px(200.), px(190.), px(240.)]
        );
        assert_eq!(restored.result.rows, grid.result.rows);
        assert_eq!(restored.sort, vec![(2, false), (0, true)]);
        assert_eq!(restored.active, Some((1, 2)));
        assert!(!restored.has_pending());
        // The rows the cache holds are the rows the status bar counts.
        assert_eq!(grid.stored().total_rows, 2);
    }

    #[test]
    fn a_selection_carries_onto_rows_that_are_still_there_and_no_further() {
        let grid = |rows: usize| {
            ResultGrid::new(
                QueryResult {
                    columns: vec![db::Column {
                        name: "id".into(),
                        data_type: None,
                    }],
                    rows: crate::db::rows(
                        (0..rows).map(|row| vec![Some(row.to_string())]).collect(),
                    ),
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            )
        };
        let mut streaming = grid(3);
        streaming.click_row(1, false, false);
        streaming.click_row(2, true, false);
        streaming.set_active(2, 0);

        let mut landed = grid(5);
        assert!(landed.select(streaming.selection()));
        assert_eq!(landed.active(), Some((2, 0)));
        assert_eq!(landed.selected_rows, [1, 2].into());
        assert_eq!(landed.row_selection_anchor, Some(1));

        let mut shorter = grid(2);
        assert!(!shorter.select(streaming.selection()));
        assert_eq!(shorter.active(), None);
        assert!(shorter.selected_rows.is_empty());
        assert!(!grid(5).select(grid(3).selection()), "nothing was picked");
    }

    #[test]
    fn a_stopped_result_is_still_stopped_once_restored() {
        for stopped in [db::Stopped::AtLimit, db::Stopped::Cancelled] {
            let grid = ResultGrid::new(
                QueryResult {
                    columns: vec![db::Column {
                        name: "id".into(),
                        data_type: None,
                    }],
                    rows: rows(vec![vec![Some("1".into())], vec![Some("2".into())]]),
                    stopped: Some(stopped),
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            );
            let restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);
            assert_eq!(restored.result().stopped, Some(stopped));
        }
    }

    #[test]
    fn the_inspector_reads_each_cells_own_type_and_knows_missing_from_null() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![
                    DbColumn {
                        name: "email".into(),
                        data_type: Some("mixed".into()),
                    },
                    column("phone"),
                ],
                rows: rows(vec![vec![None, None]]),
                cell_types: vec![vec![db::MISSING, "null"]],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        let fields = grid.fields(0);
        assert!(fields[0].missing && !fields[1].missing);
        assert_eq!(fields[0].data_type.as_deref(), Some(db::MISSING));
        assert_eq!(fields[1].data_type.as_deref(), Some("null"));
    }

    #[test]
    fn a_missing_field_is_not_a_null_and_stays_one_across_a_snapshot() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("email"), column("phone")],
                rows: rows(vec![vec![None, None]]),
                cell_types: vec![vec![db::MISSING, "null"]],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert!(grid.missing(0, 0));
        assert!(!grid.missing(0, 1));

        let restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);
        assert!(restored.missing(0, 0));
        assert!(!restored.missing(0, 1));

        let mut unknown = grid.stored();
        unknown.cell_types[0][1] = "a type from elsewhere".into();
        assert!(
            ResultGrid::restored(&unknown, Mode::ReadWrite)
                .result
                .cell_types
                .is_empty()
        );
    }

    /// The integer `1` and the string `"1"` draw alike and are two documents:
    /// one applied leaves the other's edit in the draft.
    #[test]
    fn an_applied_document_is_told_from_one_whose_key_draws_alike() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("_id", "mixed"), typed("name", "string")],
                rows: rows(vec![
                    vec![Some("1".into()), Some("int".into())],
                    vec![Some("1".into()), Some("text".into())],
                ]),
                cell_types: vec![vec!["int", "string"], vec!["string", "string"]],
                edit: Some(EditTarget {
                    schema: "dbdelve_dev".into(),
                    table: "accounts".into(),
                    columns: vec![Some("_id".into()), Some("name".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);
        assert!(grid.set_pending(0, 1, NewValue::Value("Ada".into())));
        assert!(grid.set_pending(1, 1, NewValue::Value("Cy".into())));
        let identities = grid.draft_identities();
        assert_eq!(identities.len(), 2);
        assert_ne!(identities[0], identities[1]);

        grid.drop_applied(&identities[..1]);
        assert!(grid.pending_cells(0).is_empty());
        assert!(
            !grid.pending_cells(1).is_empty(),
            "the other document's edit stays"
        );
    }

    #[test]
    fn applied_rows_leave_a_mongo_draft_by_identity() {
        let id = |n: u8| format!("ObjectId('65a4f1c0ffffffffffffff{n:02x}')");
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("_id", "objectId"), typed("name", "string")],
                rows: rows(
                    (1..=6u8)
                        .map(|n| vec![Some(id(n)), Some(format!("name {}", 7 - n))])
                        .collect(),
                ),
                cell_types: vec![vec!["objectId", "string"]; 6],
                edit: Some(EditTarget {
                    schema: "dbdelve_dev".into(),
                    table: "accounts".into(),
                    columns: vec![Some("_id".into()), Some("name".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);

        // Two marks, two edited documents, two added rows.
        assert!(grid.toggle_marks(&[0, 1]));
        assert!(grid.set_pending(2, 1, NewValue::Value("Three".into())));
        assert!(grid.set_pending(3, 1, NewValue::Value("Four".into())));
        for name in ["A", "B"] {
            let added = grid.add_row().expect("a collection takes an added row");
            assert!(grid.set_pending(added, 1, NewValue::Value(name.into())));
        }
        let identities = grid.draft_identities();
        assert_eq!(identities.len(), 6, "{identities:?}");

        // The fetched rows move while the apply is out.
        grid.sort_in_memory(vec![(1, true)]);
        let at = |grid: &ResultGrid, n: u8| {
            (0..grid.fetched_rows())
                .find(|&row| grid.cell(row, 0) == Some(id(n).as_str()))
                .expect("the document is still in the grid")
        };
        assert_ne!(at(&grid, 1), 0, "the sort moved the first document");

        // The first mark, the first edited document and the first added row
        // applied.
        let applied = [
            identities[0].clone(),
            identities[2].clone(),
            identities[4].clone(),
        ];
        assert_eq!(applied[2], StepRow::Added(0));
        grid.drop_applied(&applied);

        assert!(!grid.is_marked(at(&grid, 1)));
        assert!(grid.is_marked(at(&grid, 2)));
        assert!(grid.pending_cells(at(&grid, 3)).is_empty());
        assert!(!grid.pending_cells(at(&grid, 4)).is_empty());
        assert_eq!(grid.added_count(), 1);
        assert_eq!(
            grid.pending_value(grid.fetched_rows(), 1),
            Some(&NewValue::Value("B".into())),
            "the second added row is the one left"
        );

        // A second Apply writes only what did not apply.
        let batch = crate::sql::draft_batch(
            db::Engine::MongoDb,
            &grid.draft_deletes(),
            &grid.pending_updates(),
            &grid.draft_inserts().expect("the added row holds a value"),
        )
        .expect("the rest of the draft is written");
        let statements = crate::sql::generated_writes(db::Engine::MongoDb, &batch)
            .expect("the batch is one the gate reads");
        assert_eq!(statements.len(), 3, "{statements:?}");
        assert!(statements[0].contains("deleteOne") && statements[0].contains("ff02"));
        assert!(statements[1].contains("updateOne") && statements[1].contains("ff04"));
        assert!(statements[2].contains("insertOne") && statements[2].contains("\"B\""));

        // An identity no row has changes nothing.
        grid.drop_applied(&[StepRow::Fetched(
            vec![("_id".into(), "nobody".into())],
            vec![Some("objectId".into())],
        )]);
        assert_eq!(
            grid.pending_count(),
            3,
            "a mark, an edited cell and an added row"
        );
    }

    #[test]
    fn a_typed_cell_carries_its_own_type_to_the_write() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("_id", "mixed"), typed("value", "mixed")],
                rows: rows(vec![
                    vec![Some("ObjectId('65a4f1c0ffffffffffffffff')".into()), None],
                    vec![Some("2".into()), Some("BinData(0, 'AP8=')".into())],
                    vec![Some("3".into()), Some("42".into())],
                ]),
                cell_types: vec![
                    vec!["objectId", db::MISSING],
                    vec!["int", "binData"],
                    vec!["int", "long"],
                ],
                edit: Some(EditTarget {
                    schema: "dbdelve_dev".into(),
                    table: "mixed_shapes".into(),
                    columns: vec![Some("_id".into()), Some("value".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);

        // A binary cell is read-only even where its column is not all binary.
        assert!(!grid.editable(1, 1));
        assert!(grid.editable(2, 1));
        // Nulling a field the document does not have adds it.
        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert!(grid.set_pending(2, 1, NewValue::Value("43".into())));
        let types: Vec<Vec<(String, String)>> = grid
            .pending_updates()
            .into_iter()
            .map(|row| row.types)
            .collect();
        assert_eq!(
            types,
            [
                [("_id", "objectId"), ("value", db::MISSING)],
                [("_id", "int"), ("value", "long")],
            ]
            .map(|row| row
                .map(|(name, alias)| (name.to_string(), alias.to_string()))
                .to_vec())
        );
    }

    #[test]
    fn a_capped_snapshot_keeps_the_result_size_across_a_re_save() {
        // Restore, then quit without re-running: the snapshot is written back
        // from a grid holding `GRID_ROW_CAP` rows, and recomputing the count
        // from those would collapse the real size to the cap for good.
        let restored = ResultGrid::restored(
            &StoredGrid {
                empty_document_rows: false,
                ambiguous_json: None,
                columns: vec!["n".into()],
                rows: rows(
                    (0..GRID_ROW_CAP)
                        .map(|n| vec![Some(n.to_string())])
                        .collect(),
                ),
                total_rows: 20_000,
                stopped: None,
                sort: Vec::new(),
                order_by: Vec::new(),
                client_sort: None,
                widths: Vec::new(),
                dragged: Vec::new(),
                hidden: Vec::new(),
                pinned: Vec::new(),
                parsed: Vec::new(),
                active: None,
                last_query: None,
                queued_slot: None,
                batch_save: None,
                limit: None,
                filter: String::new(),
                captured: 1_700_000_000,
                edit: None,
                data_types: Vec::new(),
                cell_types: Vec::new(),
                plan: None,
                messages: Vec::new(),
            },
            Mode::ReadWrite,
        );

        assert_eq!(restored.total_rows(), 20_000);
        let written = restored.stored();
        assert_eq!(written.total_rows, 20_000);
        assert_eq!(written.rows.len(), GRID_ROW_CAP);
        // And again, however many times the profile is reopened.
        assert_eq!(
            ResultGrid::restored(&written, Mode::ReadWrite)
                .stored()
                .total_rows,
            20_000
        );
    }

    #[test]
    fn a_result_larger_than_the_cap_is_capped_once_by_the_grid() {
        // `write_grid` caps too, but only as a backstop: cloning the whole row
        // vector to keep the front of it is what this avoids.
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("n")],
                rows: rows(
                    (0..GRID_ROW_CAP + 10)
                        .map(|n| vec![Some(n.to_string())])
                        .collect(),
                ),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        let written = grid.stored();
        assert_eq!(written.rows.len(), GRID_ROW_CAP);
        assert_eq!(written.total_rows, GRID_ROW_CAP + 10);
    }

    #[test]
    fn a_snapshots_active_cell_is_dropped_when_its_row_did_not_fit() {
        // `write_grid` caps the rows, so the cell that was active can be past
        // the end of what comes back -- and a ring around nothing is worse
        // than none.
        let grid = ResultGrid::restored(
            &StoredGrid {
                active: Some((9_000, 0)),
                ..editable_grid().stored()
            },
            Mode::ReadWrite,
        );

        assert_eq!(grid.active, None);
    }

    #[test]
    fn a_restored_grid_edits_nothing_until_its_stale_rows_are_confirmed() {
        let mut grid = ResultGrid::restored(&editable_grid().stored(), Mode::ReadWrite);
        assert!(
            grid.editable(0, 1),
            "the edit target came back with the rows"
        );
        assert!(grid.unconfirmed());
        assert!(!grid.begin_edit(0, 1));
        assert!(!grid.stage(0, 1, NewValue::Null));
        assert!(!grid.has_pending());

        grid.confirm_stale();
        assert!(grid.begin_edit(0, 1));
        assert!(grid.stage(0, 1, NewValue::Null));
        assert_eq!(
            grid.pending_updates()[0].keys,
            vec![("id".to_string(), "7".to_string())]
        );
    }

    #[test]
    fn a_restored_binary_column_stays_read_only() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), typed("payload", "bytea")],
                rows: rows(vec![vec![Some("7".into()), Some("\\xab".into())]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("payload".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        let mut restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);
        restored.confirm_stale();

        assert!(!restored.editable(0, 1));
        assert!(!restored.begin_edit(0, 1));
    }

    #[test]
    fn a_snapshot_from_before_edit_targets_restores_read_only() {
        let older = r#"{"columns":["id"],"rows":[["1"]],"total_rows":1,"captured":1700000000}"#;
        let mut grid = ResultGrid::restored(
            &serde_json::from_str(older).expect("an older grid must decode"),
            Mode::ReadWrite,
        );

        // Nothing to confirm, and nothing to edit either way.
        assert!(!grid.unconfirmed());
        assert!(!grid.editable(0, 0));
        assert!(!grid.begin_edit(0, 0));
        assert_eq!(grid.row_key(0), None);
    }

    #[test]
    fn a_key_travels_as_the_value_the_server_sent() {
        // The `WHERE` names the row the server holds. Taking a key value from
        // the pending set would build a predicate that matches nothing.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));

        let updates = grid.pending_updates();
        assert_eq!(updates[0].keys, vec![("id".to_string(), "7".to_string())]);
        assert_eq!(
            updates[0].sets,
            vec![("body".to_string(), value("changed"))]
        );
    }

    #[test]
    fn a_row_dbdelve_cannot_name_produces_no_statement() {
        // A NULL key value leaves no predicate to write, and a row updated by
        // guesswork is the failure this whole feature is built to avoid.
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![vec![None, Some("orphan".into())]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        assert!(grid.set_pending(0, 1, value("changed")));
        assert!(grid.pending_updates().is_empty());
    }

    #[test]
    fn a_read_only_grid_edits_nothing() {
        let mut grid = editable_grid();
        assert!(grid.editable(0, 1), "`note` is the editable column");

        grid.set_mode(Mode::ReadOnly);
        // The cell still opens -- that is how a value is selected and copied
        // out of one -- and refuses at the write, which is what raises the
        // mode prompt.
        assert!(grid.begin_edit(0, 1));
        assert!(!grid.set_pending(0, 1, value("x")));
        assert!(grid.pending_updates().is_empty());
        // Recording nothing is not a write, so it is not asked to be one.
        assert!(grid.set_pending(0, 1, value("first")));
        grid.cancel_edit();

        grid.set_mode(Mode::ReadWrite);
        assert!(grid.set_pending(0, 1, value("x")));
        assert!(
            !grid.pending_updates().is_empty(),
            "raising the mode writes"
        );
        grid.discard_pending();

        // Not a mode question: a key column stays uneditable at every mode.
        grid.set_mode(Mode::Full);
        assert!(!grid.editable(0, 0));
    }

    #[test]
    fn a_primary_key_column_cannot_be_edited() {
        // `SET id = new WHERE id = old` is the one edit whose result cannot be
        // re-verified afterwards -- spec §3.
        let mut grid = editable_grid();

        assert!(!grid.editable(0, 0));
        assert!(!grid.begin_edit(0, 0));
        assert!(!grid.set_pending(0, 0, value("99")));
        assert!(!grid.has_pending());
    }

    #[test]
    fn a_computed_column_cannot_be_edited() {
        // There is no column behind it to write to.
        let mut grid = editable_grid();

        assert!(!grid.editable(0, 2));
        assert!(!grid.set_pending(0, 2, value("99")));
        // Nor does a column past the end of the result set become editable.
        assert!(!grid.set_pending(0, 9, value("99")));
        // Nor a row past the end of it.
        assert!(!grid.set_pending(9, 1, value("99")));
        assert!(!grid.has_pending());
    }

    #[test]
    fn a_binary_column_cannot_be_edited() {
        // The grid paints a blob as the engine's own literal, and every value
        // written back goes through `quote_literal`, which would store the
        // literal as the text it looks like. Each engine's spelling of the
        // type, since one predicate answers for all three.
        for data_type in ["bytea", "blob", "longblob", "varbinary(16)", "BLOB"] {
            let mut grid = ResultGrid::new(
                QueryResult {
                    columns: vec![
                        column("id"),
                        DbColumn {
                            name: "payload".into(),
                            data_type: Some(data_type.into()),
                        },
                    ],
                    rows: rows(vec![vec![Some("7".into()), Some("x'AB'".into())]]),
                    edit: Some(EditTarget {
                        schema: "public".into(),
                        table: "measurements".into(),
                        columns: vec![Some("id".into()), Some("payload".into())],
                        keys: vec![0],
                        ..Default::default()
                    }),
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            );

            assert!(!grid.editable(0, 1), "{data_type}");
            assert!(!grid.begin_edit(0, 1), "{data_type}");
            assert!(!grid.set_pending(0, 1, value("x'CD'")), "{data_type}");
            assert!(!grid.has_pending(), "{data_type}");
        }
    }

    #[test]
    fn a_binary_form_draws_whole_bytes_and_stops_where_the_read_did() {
        let shown = |form: BinaryForm, bytes: &[u8], cut| form.show(bytes, cut);
        assert_eq!(
            shown(BinaryForm::Hex, b"\xde\xad", false).as_deref(),
            Some("DEAD")
        );
        assert_eq!(
            shown(BinaryForm::Base64, b"\xde\xad\xbe\xef", false).as_deref(),
            Some("3q2+7w==")
        );
        assert_eq!(
            shown(BinaryForm::Text, "h\u{e9}".as_bytes(), false).as_deref(),
            Some("h\u{e9}")
        );
        assert_eq!(shown(BinaryForm::Text, b"", false).as_deref(), Some(""));
        assert_eq!(shown(BinaryForm::Text, b"a\xff", false), None);
        // A character the read cut in two is left off; a byte that is no
        // character's is never let through, cut or not.
        assert_eq!(
            shown(BinaryForm::Text, b"h\xc3", true).as_deref(),
            Some("h…")
        );
        assert_eq!(shown(BinaryForm::Text, b"h\xc3", false), None);
        assert_eq!(shown(BinaryForm::Text, b"h\xff", true), None);
        assert_eq!(
            shown(BinaryForm::Hex, b"\xde", true).as_deref(),
            Some("DE…")
        );
        for form in BinaryForm::ALL {
            assert_eq!(BinaryForm::from_slug(form.slug()), Some(form));
        }
    }

    #[test]
    fn a_parsed_binary_column_is_drawn_parsed_and_read_as_the_server_sent_it() {
        let hello = "\\x68656c6c6f";
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), typed("payload", "bytea")],
                rows: rows(vec![
                    vec![Some("2".into()), Some(hello.into())],
                    vec![Some("1".into()), Some("\\xff".into())],
                    vec![Some("3".into()), None],
                ]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Postgres);
        assert!(grid.holds_bytes(1) && !grid.holds_bytes(0));
        let tuple = ResultGrid::new(
            QueryResult {
                columns: vec![typed("pair", "Tuple(blob String)")],
                rows: rows(vec![vec![Some("('a')".into())], vec![None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::ClickHouse);
        assert!(!tuple.holds_bytes(0), "a binary name over no bytes");
        assert_eq!(grid.binary_form(1), Some(BinaryForm::Hex));

        grid.set_binary_form(1, BinaryForm::Text);
        assert_eq!(grid.painted(0, 1), Some(("hello".into(), false)));
        // Not UTF-8: the server's own spelling, marked as not parsed.
        assert_eq!(grid.painted(1, 1), Some(("\\xff".into(), true)));
        assert_eq!(grid.shown(2, 1), None);
        assert_eq!(grid.fields(0)[1].value.as_deref(), Some("hello"));
        assert!(grid.fields(1)[1].unparsed);

        assert_eq!(grid.cell(0, 1), Some(hello));
        assert_eq!(grid.copied_value(0, 1), hello);
        assert_eq!(
            grid.edit_seed(0, 1),
            "hello",
            "the whole value, in its form"
        );
        grid.set_active(0, 1);
        assert_eq!(
            grid.rows_as(FixedCopy::Text).and_then(|item| item.text()),
            Some(format!("2\t{hello}"))
        );
        grid.sort_in_memory(vec![(1, true)]);
        assert_eq!(grid.cell(0, 1), Some(hello), "sorted by the server's text");

        let restored =
            ResultGrid::restored(&grid.stored(), Mode::ReadWrite).with_engine(db::Engine::Postgres);
        assert_eq!(restored.binary_form(1), Some(BinaryForm::Text));
        assert_eq!(restored.shown(0, 1).as_deref(), Some("hello"));

        let mut document = ResultGrid::new(
            QueryResult {
                columns: vec![typed("payload", "bytea")],
                rows: rows(vec![vec![Some("[1, 2]".into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Postgres);
        document.set_binary_form(0, BinaryForm::Base64);
        let field = document.fields(0).remove(0);
        assert!(
            field.unparsed && !field.json,
            "not bytes, and not a document either"
        );
        assert_eq!(field.value.as_deref(), Some("[1, 2]"));

        // A menu opened on a wider result than the one now held.
        grid.set_binary_form(9, BinaryForm::Base64);
        assert!(grid.parsed_as(9).is_none());
        grid.column_view();

        // Hex is how the bytes arrive here, so picking it parses nothing.
        grid.set_binary_form(1, BinaryForm::Hex);
        assert!(grid.binary_forms.is_empty());
        assert_eq!(grid.shown(0, 1).as_deref(), Some(hello));
    }

    #[test]
    fn storage_classes_preserve_declared_text_editors() {
        for engine in [db::Engine::Sqlite, db::Engine::Turso] {
            let grid = ResultGrid::new(
                QueryResult {
                    columns: vec![typed("payload", "JSON"), typed("label", "TEXT")],
                    rows: rows(vec![vec![Some("true".into()), None]]),
                    cell_types: vec![vec!["text", "null"]],
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            )
            .with_engine(engine);
            assert_eq!(grid.text_kind(0, 0), Some(db::TextKind::Json));
            assert_eq!(grid.text_kind(0, 1), Some(db::TextKind::Plain));
        }
    }

    /// A table's rows of `id`, a binary `payload` and a text `label`, keyed
    /// by the columns `keys` names, read through `engine`'s own driver.
    fn bytes_grid(
        engine: db::Engine,
        data_type: &str,
        payloads: &[&str],
        keys: Vec<usize>,
    ) -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![
                    column("id"),
                    typed("payload", data_type),
                    typed("label", "text"),
                ],
                rows: rows(
                    payloads
                        .iter()
                        .enumerate()
                        .map(|(id, payload)| {
                            vec![
                                Some(id.to_string()),
                                Some(payload.to_string()),
                                Some("l".into()),
                            ]
                        })
                        .collect(),
                ),
                edit: Some(EditTarget {
                    schema: "s".into(),
                    table: "t".into(),
                    columns: vec![
                        Some("id".into()),
                        Some("payload".into()),
                        Some("label".into()),
                    ],
                    keys,
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_target(db::Target::built_in(engine))
    }

    #[test]
    fn key_preview_uses_bytes_before_and_after_a_staged_edit() {
        let mut grid = bytes_grid(db::Engine::Postgres, "bytea", &[r"\x6869"], vec![0]);
        grid.mark_foreign_keys(&["payload".into()]);
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(grid.can_preview_key(0, 1));
        assert_eq!(grid.key_value(0, 1), Some(NewValue::Bytes(b"hi".to_vec())));
        assert!(grid.set_pending(0, 1, value("hey")));
        assert_eq!(grid.key_value(0, 1), Some(NewValue::Bytes(b"hey".to_vec())));
        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert!(!grid.can_preview_key(0, 1));
    }

    #[test]
    fn an_added_rows_binary_cell_stays_read_only_while_a_fetched_one_takes_bytes() {
        let mut grid = bytes_grid(db::Engine::Postgres, "bytea", &[r"\x6869"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Text);
        assert_eq!(grid.add_row(), Some(1));
        assert!(!grid.editable(1, 1) && !grid.set_pending(1, 1, value("hi")));
        assert_eq!(
            grid.bytes_refusal(1, 1),
            Some("Binary values cannot be set in an added row.")
        );
        assert!(
            grid.set_pending(1, 2, value("l")),
            "its other cells take values"
        );
        assert!(grid.draft_inserts().is_ok_and(|inserts| inserts.len() == 1));

        // Beside it, a fetched row's binary cell stages the bytes its form reads.
        assert!(grid.set_pending(0, 1, value("hey")));
        assert_eq!(
            grid.pending_value(0, 1),
            Some(&NewValue::Bytes(b"hey".to_vec()))
        );
    }

    #[test]
    fn a_binary_cell_committed_as_it_was_seeded_is_no_edit_even_when_not_bytes() {
        // SQLite keeps text in a blob column; `6869` would read as hex `hi`.
        let mut grid = bytes_grid(db::Engine::Sqlite, "blob", &["6869", "x'6869'"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(!grid.editable(0, 1));
        for form in [BinaryForm::Hex, BinaryForm::Base64] {
            grid.set_binary_form(1, form);
            assert!(grid.set_pending(0, 1, value("4142")));
            let seed = grid.fetched_seed(0, 1).into_owned();
            assert_eq!(seed, "6869", "{form:?}");
            assert_eq!(grid.staging_refusal(0, 1, &value(&seed)), None);
            assert!(grid.set_pending(0, 1, value(&seed)), "{form:?}");
            assert!(!grid.has_pending(), "{form:?}");
        }
        grid.set_binary_form(1, BinaryForm::Base64);
        assert!(grid.set_pending(1, 1, value("aGk=")));
        assert!(!grid.has_pending());
    }

    #[test]
    fn the_servers_spelling_typed_as_text_is_text_where_the_bytes_are_not() {
        let mut grid = bytes_grid(db::Engine::Postgres, "bytea", &[r"\xff"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Hex);
        assert!(grid.set_pending(0, 1, value("6869")));
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(grid.editable(0, 1));
        assert!(grid.set_pending(0, 1, value(r"\xff")));
        assert_eq!(
            grid.pending_value(0, 1),
            Some(&NewValue::Bytes(br"\xff".to_vec()))
        );
    }

    #[test]
    fn a_staged_value_that_is_not_utf8_leaves_its_cell_read_only_as_text() {
        let mut grid = bytes_grid(db::Engine::Sqlite, "blob", &["x'6869'"], vec![0]);
        grid.set_binary_form(1, BinaryForm::Hex);
        assert!(grid.set_pending(0, 1, value("FF")));
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(!grid.editable(0, 1));
        assert!(grid.bytes_refusal(0, 1).is_some());
        assert!(!grid.set_pending(0, 1, value("x'FF'")));
        assert_eq!(grid.pending_value(0, 1), Some(&NewValue::Bytes(vec![0xff])));

        // Staged text is as editable as fetched text, and seeds as itself.
        grid.set_binary_form(1, BinaryForm::Hex);
        assert!(grid.set_pending(0, 1, value("686921")));
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(grid.editable(0, 1));
        assert_eq!(grid.edit_seed(0, 1), "hi!");
    }

    #[test]
    fn a_new_form_closes_an_input_open_on_its_column_and_no_other() {
        let mut grid = bytes_grid(db::Engine::Sqlite, "blob", &["x'6869'"], vec![0]);
        assert!(grid.begin_edit(0, 2));
        assert!(!grid.set_binary_form(1, BinaryForm::Text));
        assert!(grid.editing.is_some());

        // `x'6869'` typed in Hex would otherwise stage as seven characters.
        assert!(grid.begin_edit(0, 1));
        assert!(grid.set_binary_form(1, BinaryForm::Hex));
        assert!(grid.editing.is_none());
        assert!(!grid.has_pending());
    }

    #[test]
    fn a_binary_cell_is_written_as_the_bytes_its_form_reads_and_never_as_its_text() {
        let staged = |grid: &ResultGrid| grid.pending_value(0, 1).cloned();
        for (engine, data_type, held, edited, literal) in [
            (
                db::Engine::Postgres,
                "bytea",
                r"\x6869",
                r"\x4869",
                r"E'\\x4869'",
            ),
            (
                db::Engine::MySql,
                "varbinary(8)",
                "0x6869",
                "0x4869",
                "X'4869'",
            ),
            (db::Engine::MariaDb, "blob", "0x6869", "0x4869", "X'4869'"),
            (db::Engine::Sqlite, "blob", "x'6869'", "x'4869'", "X'4869'"),
            (db::Engine::Turso, "blob", "x'6869'", "x'4869'", "X'4869'"),
            (
                db::Engine::SqlServer,
                "varbinary",
                "0x6869",
                "0x4869",
                "0x4869",
            ),
        ] {
            let mut grid = bytes_grid(engine, data_type, &[held], vec![0]);
            assert!(grid.editable(0, 1), "{engine:?}");
            assert_eq!(grid.edit_seed(0, 1), held);
            // The same bytes, however they are spelled, are no edit.
            assert!(grid.set_pending(0, 1, value(held)));
            assert!(grid.set_pending(0, 1, value("6869")));
            assert!(!grid.has_pending(), "{engine:?}");

            assert!(grid.set_pending(0, 1, value(edited)));
            assert_eq!(staged(&grid), Some(NewValue::Bytes(b"Hi".to_vec())));
            assert_eq!(
                grid.pending_at(0, 1).unwrap().shown.as_deref(),
                Some(edited)
            );
            let batch = crate::sql::update_batch(engine, &grid.pending_updates()).unwrap();
            assert!(batch.contains(&format!("= {literal} WHERE")), "{batch}");
            assert!(crate::sql::is_generated_write_on(engine, &batch), "{batch}");

            // Each form reads its own text, and a staged edit is redrawn in
            // whichever form the column is now parsed as.
            grid.set_binary_form(1, BinaryForm::Text);
            assert_eq!(grid.pending_at(0, 1).unwrap().shown.as_deref(), Some("Hi"));
            assert_eq!(grid.edit_seed(0, 1), "Hi");
            assert_eq!(
                grid.copied_value(0, 1),
                edited,
                "copied as the driver spells it"
            );
            assert!(grid.set_pending(0, 1, value("hello")));
            assert_eq!(staged(&grid), Some(NewValue::Bytes(b"hello".to_vec())));
            assert_eq!(grid.fields(0)[1].value.as_deref(), Some("hello"));

            grid.set_binary_form(1, BinaryForm::Base64);
            assert!(grid.set_pending(0, 1, value("/wA=")));
            assert_eq!(staged(&grid), Some(NewValue::Bytes(vec![0xff, 0])));
            let not_base64 = value("not base64!");
            assert_eq!(
                grid.staging_refusal(0, 1, &not_base64),
                Some("This is not base64, so it was not staged.")
            );
            assert!(!grid.set_pending(0, 1, not_base64));
            assert_eq!(staged(&grid), Some(NewValue::Bytes(vec![0xff, 0])));

            grid.set_binary_form(1, BinaryForm::Hex);
            assert!(grid.staging_refusal(0, 1, &value("0xZZ")).is_some());
            assert!(grid.staging_refusal(0, 1, &value("486")).is_some());

            // Empty text is no bytes, in every form, where the engine has a
            // literal for none.
            let empty = grid.staging_refusal(0, 1, &value(""));
            assert_eq!(
                empty.is_some(),
                engine == db::Engine::SqlServer,
                "{engine:?}"
            );
            assert_eq!(grid.set_pending(0, 1, value("")), empty.is_none());
            // The label beside it is written as text, as ever.
            assert!(grid.set_pending(0, 2, value("0x4869")));
            let batch = crate::sql::update_batch(engine, &grid.pending_updates()).unwrap();
            assert!(crate::sql::is_generated_write_on(engine, &batch), "{batch}");
        }
    }

    #[test]
    fn a_binary_cell_stays_read_only_where_its_bytes_cannot_be_named_or_written() {
        // Not UTF-8, judged on the whole value and not the part a cell draws:
        // not as text, still as hex.
        let long = format!(r"\x{}ff", "41".repeat(CELL_DISPLAY_LIMIT * 2));
        let mut grid = bytes_grid(
            db::Engine::Postgres,
            "bytea",
            &[r"\xff00", r"\x6869", &long],
            vec![0],
        );
        grid.set_binary_form(1, BinaryForm::Text);
        assert!(!grid.editable(0, 1) && grid.editable(1, 1) && !grid.editable(2, 1));
        assert_eq!(
            grid.bytes_refusal(0, 1),
            Some("These bytes are not UTF-8 text. Parse the column as Hex or Base64 to edit them.")
        );
        assert!(!grid.set_pending(0, 1, value("x")));
        assert!(grid.editable(0, 2), "the rest of the row edits as ever");
        grid.set_binary_form(1, BinaryForm::Hex);
        assert!(grid.editable(0, 1) && grid.editable(2, 1));

        // A row named by bytes keeps them; its other cells edit as before.
        let grid = bytes_grid(db::Engine::SqlServer, "varbinary", &["0x6869"], vec![1]);
        assert!(!grid.editable(0, 1) && grid.editable(0, 2));
        assert_eq!(
            grid.bytes_refusal(0, 1),
            Some("This row is named by a binary value, so its binary values cannot be edited.")
        );
        let mut every = bytes_grid(db::Engine::Postgres, "bytea", &[r"\x6869"], vec![0]);
        Arc::make_mut(&mut every.result)
            .edit
            .as_mut()
            .unwrap()
            .row_match = db::RowMatch::EveryColumn { fixed: Vec::new() };
        assert!(!every.editable(0, 1));

        // Where nothing writes bytes back, they stay as they are.
        for engine in [
            db::Engine::DuckDb,
            db::Engine::Snowflake,
            db::Engine::ClickHouse,
            db::Engine::Generic,
        ] {
            let grid = bytes_grid(engine, "blob", &["6869"], vec![0]);
            assert!(!grid.editable(0, 1), "{engine:?}");
            assert_eq!(
                grid.bytes_refusal(0, 1),
                Some("Binary values cannot be edited on this connection.")
            );
        }
        // The engine alone, as a plugin's grid has it.
        let mut grid = bytes_grid(db::Engine::Postgres, "bytea", &[r"\x6869"], vec![0]);
        grid.edits_bytes = false;
        assert!(!grid.editable(0, 1) && !grid.set_pending(0, 1, value(r"\x4869")));
    }

    #[test]
    fn a_document_field_parses_only_the_cells_that_hold_bytes() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("_id"), column("blob")],
                rows: rows(vec![
                    vec![Some("1".into()), Some("BinData(0, '3q2+7w==')".into())],
                    vec![Some("2".into()), Some("plain".into())],
                    vec![
                        Some("3".into()),
                        Some("0e5c1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".into()),
                    ],
                ]),
                cell_types: vec![
                    vec!["int", "binData"],
                    vec!["int", "string"],
                    vec!["int", "binData"],
                ],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);
        assert!(grid.holds_bytes(1));
        assert_eq!(grid.binary_form(1), None, "drawn as the shell spells it");

        grid.set_binary_form(1, BinaryForm::Hex);
        assert_eq!(grid.painted(0, 1), Some(("DEADBEEF".into(), false)));
        assert_eq!(grid.painted(1, 1), Some(("plain".into(), false)));
        assert_eq!(
            grid.painted(2, 1),
            Some(("0e5c1a2b-3c4d-4e5f-8a9b-0c1d2e3f4a5b".into(), true))
        );
    }

    #[test]
    fn a_redis_grid_edits_what_it_holds_whole_and_renames_by_its_key() {
        use crate::redis_cmd::edit::{BYTES, INTEGER, STRING, SUMMARY, TRUNCATED};
        let keys = |cells: Vec<Vec<Option<&str>>>, tags: Vec<Vec<&'static str>>| {
            ResultGrid::new(
                QueryResult {
                    columns: ["key", "type", "ttl", "value"].map(column).to_vec(),
                    rows: rows(
                        cells
                            .into_iter()
                            .map(|row| row.into_iter().map(|cell| cell.map(String::from)).collect())
                            .collect(),
                    ),
                    cell_types: tags,
                    edit: Some(EditTarget {
                        schema: "db0".into(),
                        table: "keys".into(),
                        columns: vec![
                            Some("key".into()),
                            None,
                            Some("ttl".into()),
                            Some("value".into()),
                        ],
                        keys: vec![0],
                        ..Default::default()
                    }),
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            )
            .with_engine(db::Engine::Redis)
        };
        let mut grid = keys(
            vec![
                vec![Some("greeting"), Some("string"), None, Some("hello")],
                vec![Some("long"), Some("string"), None, Some("xx…")],
                vec![Some("user:1"), Some("hash"), Some("60"), Some("3 fields")],
                vec![Some("\"\\xff\""), Some("string"), None, Some("\"\\xfe\"")],
            ],
            vec![
                vec![STRING, STRING, INTEGER, STRING],
                vec![STRING, STRING, INTEGER, TRUNCATED],
                vec![STRING, STRING, INTEGER, SUMMARY],
                vec![BYTES, STRING, INTEGER, BYTES],
            ],
        );
        let editable = |grid: &ResultGrid, row| {
            (0..4)
                .map(|col| grid.editable(row, col))
                .collect::<Vec<_>>()
        };
        assert_eq!(editable(&grid, 0), [true, false, true, true]);
        assert_eq!(editable(&grid, 1), [true, false, true, false]);
        assert_eq!(editable(&grid, 2), [true, false, true, false]);
        // A name that is not text can be named, not typed.
        assert_eq!(editable(&grid, 3), [false, false, true, false]);

        assert!(grid.set_pending(0, 0, value("salutation")));
        assert!(grid.set_pending(3, 2, value("30")));
        let batch = crate::sql::update_batch(db::Engine::Redis, &grid.pending_updates()).unwrap();
        assert_eq!(batch, "RENAMENX greeting salutation\nEXPIRE \"\\xff\" 30");
        assert!(crate::sql::is_generated_write_on(db::Engine::Redis, &batch));

        // The same grid on an engine that never edits a key column.
        let postgres = keys(vec![vec![Some("k"), None, None, Some("v")]], Vec::new())
            .with_engine(db::Engine::Postgres);
        assert!(!postgres.editable(0, 0) && postgres.editable(0, 3));
    }

    #[test]
    fn an_image_column_is_binary_only_on_sql_server() {
        // A SQLite column declared `image` holds whatever it is given, and a
        // Postgres domain may be called anything.
        let grid = |engine: db::Engine| {
            ResultGrid::new(
                QueryResult {
                    columns: vec![
                        column("id"),
                        DbColumn {
                            name: "picture".into(),
                            data_type: Some("image".into()),
                        },
                    ],
                    rows: rows(vec![vec![Some("7".into()), Some("cat.png".into())]]),
                    edit: Some(EditTarget {
                        schema: "main".into(),
                        table: "pets".into(),
                        columns: vec![Some("id".into()), Some("picture".into())],
                        keys: vec![0],
                        ..Default::default()
                    }),
                    ..QueryResult::default()
                },
                Mode::ReadWrite,
            )
            .with_engine(engine)
        };
        assert!(grid(db::Engine::Sqlite).editable(0, 1));
        assert!(grid(db::Engine::Postgres).editable(0, 1));
        assert!(!grid(db::Engine::SqlServer).editable(0, 1));
    }

    /// Two editable value columns, so one row can hold two edits.
    fn two_column_grid() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note"), column("total")],
                rows: rows(vec![vec![
                    Some("7".into()),
                    Some("first".into()),
                    Some("1".into()),
                ]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into()), Some("total".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    #[test]
    fn reverting_a_cell_leaves_the_rows_other_edits_and_its_refusal_until_the_last() {
        let mut grid = two_column_grid();
        assert!(grid.set_pending(0, 1, value("changed")));
        assert!(grid.set_pending(0, 2, value("9")));
        grid.set_send_failure(0, "refused".into());

        assert!(grid.discard_cell(0, 1));
        assert_eq!(grid.pending_value(0, 1), None);
        assert_eq!(grid.pending_value(0, 2), Some(&value("9")));
        assert!(
            grid.send_failure().is_some(),
            "still holds an edit it refused"
        );

        assert!(grid.discard_cell(0, 2));
        assert!(!grid.row_has_pending(0));
        assert!(grid.send_failure().is_none());
    }

    #[test]
    fn a_cell_with_nothing_staged_a_cell_out_in_a_send_and_an_added_row_stay_as_they_are() {
        let mut grid = two_column_grid();
        assert!(!grid.can_revert(0, 1));
        assert!(!grid.discard_cell(0, 1));

        assert!(grid.set_pending(0, 1, value("changed")));
        let sent = grid.pending_cells(0);
        grid.begin_send(0, &sent);
        assert!(!grid.discard_cell(0, 1), "the server is writing it");
        assert_eq!(grid.pending_value(0, 1), Some(&value("changed")));
        grid.end_send(false);

        let added = grid.add_row().expect("a Read-write grid adds rows");
        assert!(grid.set_pending(added, 1, value("new")));
        assert!(
            !grid.discard_cell(added, 1),
            "no fetched value to return to"
        );
        assert_eq!(grid.pending_value(added, 1), Some(&value("new")));
    }

    #[test]
    fn a_value_that_did_not_change_records_nothing() {
        // An input seeds itself with the fetched value, so opening an edit and
        // pressing Enter arrives here with that value: two keystrokes must not
        // become a write.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("first")));
        assert!(!grid.has_pending());

        // Typed back to what the server sent, an edit already recorded goes.
        assert!(grid.set_pending(0, 1, value("changed")));
        assert!(grid.has_pending());
        assert!(grid.set_pending(0, 1, value("first")));
        assert!(!grid.has_pending());

        // Emptying a cell that holds text is still a deliberate edit.
        assert!(grid.set_pending(0, 1, value("")));
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), value(""))]
        );
    }

    #[test]
    fn a_staged_null_is_an_absence_and_not_the_empty_string() {
        let mut grid = editable_grid();

        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), NewValue::Null)]
        );

        assert!(grid.set_pending(0, 1, value("")));
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), value(""))]
        );

        // It paints the word a fetched NULL paints: the absent `shown` is what
        // sends it down the cell's own italic branch.
        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert!(grid.pending_at(0, 1).unwrap().shown.is_none());
    }

    #[test]
    fn one_gesture_stages_a_null_and_closes_the_input_over_it() {
        // Both ways of asking end here: the action on the active cell, and the
        // editor's own affordance, which dispatches that same action rather
        // than doing this a second time.
        let mut grid = editable_grid();

        assert!(grid.begin_edit(0, 1));
        assert!(grid.stage(0, 1, NewValue::Null));
        assert!(
            grid.editing.is_none(),
            "an input left open over a nulled cell would commit its text back"
        );
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), NewValue::Null)]
        );

        // A key column is no more nullable than it is editable, and the same
        // predicate refuses both.
        assert!(!grid.stage(0, 0, NewValue::Null));
        assert!(!grid.stage(0, 2, NewValue::Null));
    }

    #[test]
    fn a_staged_default_reaches_the_update_as_the_keyword() {
        // The one value dbdelve cannot write as a literal: what the column's
        // default resolves to is the server's answer, so the statement has to
        // carry the word and let the server give it.
        let mut grid = editable_grid();
        assert!(grid.stage(0, 1, NewValue::Default));
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), NewValue::Default)]
        );

        let batch =
            crate::sql::update_batch(db::Engine::Postgres, &grid.pending_updates()).unwrap();
        assert_eq!(
            batch,
            r#"UPDATE "public"."measurements" SET "body" = DEFAULT WHERE "id" = '7';"#
        );
        // The gate has to take it, the way it takes `SET x = NULL`. If the
        // grammar ever stops reading the keyword as part of an `update`, the
        // menu entry becomes a statement dbdelve refuses to run.
        assert!(
            crate::sql::is_generated_write(&batch),
            "{batch} was refused"
        );

        // Painted as its own word: `shown` is absent, which is what sends both
        // keywords down the cell's italic branch, and only the value says which.
        assert!(grid.pending_at(0, 1).unwrap().shown.is_none());
    }

    #[test]
    fn staging_a_default_is_never_the_no_op_an_unchanged_value_is() {
        // Every other staged value can equal what the server sent. This one
        // cannot be compared against anything, so it always records.
        let mut grid = grid_with_a_null();
        assert!(grid.stage(0, 1, NewValue::Default));
        assert!(grid.has_pending());
    }

    #[test]
    fn the_cell_menu_hides_an_entry_the_column_would_only_refuse() {
        let grid = marked_grid();

        // Declared NOT NULL, and an empty string is a value it can hold.
        assert!(!grid.offers_null(1));
        assert!(grid.offers_empty(1));
        assert!(!grid.offers_default(1));

        // A number takes a NULL and a default, and never the empty string.
        assert!(grid.offers_null(2));
        assert!(!grid.offers_empty(2));
        assert!(grid.offers_default(2));
    }

    #[test]
    fn a_column_nothing_has_been_said_about_offers_everything_but_the_default() {
        // Every column of a query tab: there is no one relation behind the
        // result, so there is no structure to mark it from. A NULL or an empty
        // string the column refuses comes back as the server's own error, which
        // is a truthful answer; `DEFAULT` without a default is a keyword the
        // statement could not carry.
        let grid = editable_grid();

        assert!(grid.offers_null(1));
        assert!(grid.offers_empty(1));
        assert!(!grid.offers_default(1));
    }

    #[test]
    fn the_empty_string_over_a_null_is_an_edit() {
        // It was not, while the two were the same three characters of SQL.
        // What keeps an untouched input on a NULL from writing an empty string
        // over it is `commit_text`'s seed rule, on every row, not `set_pending`,
        // which cannot tell a typed empty string from a seeded one and must not
        // try: it records the empty string over a NULL, as `SetEmpty` needs.
        let mut grid = grid_with_a_null();

        assert!(grid.set_pending(0, 1, value("")));
        assert_eq!(
            grid.pending_updates()[0].sets,
            vec![("body".to_string(), value(""))]
        );
    }

    #[test]
    fn nulling_a_cell_the_server_already_left_null_records_nothing() {
        // Same reason an untouched value records nothing: this is not an edit.
        let mut grid = grid_with_a_null();

        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert!(!grid.has_pending());
        assert!(grid.pending_updates().is_empty());
    }

    #[test]
    fn a_row_is_editable_when_any_cell_of_it_is() {
        assert!(editable_grid().row_editable(0));
        assert!(!editable_grid().row_editable(2));
        assert!(!grid_of(&[Some("x")]).row_editable(0));
    }

    #[test]
    fn a_new_grid_or_a_sort_puts_other_rows_at_the_same_indices() {
        // What the row panel's inputs check before staging text typed against
        // a row index: a record at that index now may not be the one typed at.
        let mut grid = editable_grid();
        let before = grid.rows_id();
        assert_ne!(editable_grid().rows_id(), before);

        grid.append_rows(Vec::new());
        assert_eq!(grid.rows_id(), before);
        grid.sort_in_memory(vec![(1, false)]);
        assert_ne!(grid.rows_id(), before);
    }

    #[test]
    fn nothing_is_editable_without_an_edit_target() {
        // A join, an aggregate, or a select that dropped the key: `db` says the
        // rows cannot be addressed, and the grid stays read-only.
        let mut grid = grid_of(&[Some("x")]);

        assert!(!grid.editable(0, 0));
        assert!(!grid.begin_edit(0, 0));
        assert!(!grid.set_pending(0, 0, value("y")));
        assert!(grid.pending_updates().is_empty());
    }

    #[test]
    fn discarding_leaves_the_grid_as_fetched() {
        // Discarding is dropping a collection, which is the whole reason the
        // fetched rows are never written.
        let mut grid = editable_grid();
        grid.set_pending(0, 1, value("changed"));
        grid.begin_edit(1, 1);

        grid.discard_pending();

        assert!(!grid.has_pending());
        assert!(grid.editing.is_none());
        assert!(grid.pending_updates().is_empty());
        assert_eq!(grid.cell(0, 1), Some("first"));
    }

    #[test]
    fn a_long_pending_value_is_clipped_for_the_column_but_not_for_the_update() {
        // The same split as `shown` against `cell`: the column paints what
        // fits, the statement carries the value.
        let long = "x".repeat(CELL_DISPLAY_LIMIT * 2);
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value(&long)));

        let pending = grid.pending_at(0, 1).unwrap();
        assert_eq!(pending.value, value(&long));
        assert_eq!(
            pending.shown.as_ref().unwrap().chars().count(),
            CELL_DISPLAY_LIMIT + 1
        );
        assert_eq!(grid.pending_updates()[0].sets[0].1, value(&long));
    }

    #[test]
    fn numbers_paint_as_stored_whether_or_not_they_are_keys() {
        // The grid and the row panel show the same text for a value: the
        // panel is where it is edited, so the grid adds no separators.
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![
                    typed("id", "int8"),
                    typed("account_id", "int8"),
                    typed("amount", "numeric"),
                ],
                rows: rows(vec![vec![
                    Some("3841".into()),
                    Some("42000".into()),
                    Some("1234567.5".into()),
                ]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "orders".into(),
                    columns: vec![
                        Some("id".into()),
                        Some("account_id".into()),
                        Some("amount".into()),
                    ],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.mark_foreign_keys(&["account_id".to_string()]);
        let painted: Vec<_> = (0..3).map(|col| grid.shown(0, col)).collect();
        assert_eq!(
            painted,
            [
                Some("3841".into()),
                Some("42000".into()),
                Some("1234567.5".into())
            ]
        );

        assert!(grid.set_pending(0, 2, value("7654321")));
        let pending = grid.pending_at(0, 2).unwrap();
        assert_eq!(pending.shown.as_deref(), Some("7654321"));
        assert_eq!(grid.pending_updates()[0].sets[0].1, value("7654321"));
    }

    #[test]
    fn the_active_cell_is_scrolled_back_only_when_the_grid_is_relaid_out_at_a_new_width() {
        // Three columns of 180: the active one spans 360..540.
        let mut grid = editable_grid();
        grid.set_drawn_widths(&[px(180.), px(180.), px(180.)]);
        assert_eq!(grid.relaid_out(px(800.), px(0.)), None);
        grid.set_active(0, 2);
        assert_eq!(grid.relaid_out(px(800.), px(0.)), None);
        assert_eq!(grid.relaid_out(px(500.), px(0.)), Some(2));
        assert_eq!(grid.relaid_out(px(500.), px(0.)), None);
        // Off the right edge of the old 300 viewport, then off its left edge
        // once scrolled 540 along: scrolled away from, so left where it is.
        assert_eq!(grid.relaid_out(px(300.), px(0.)), Some(2));
        assert_eq!(grid.relaid_out(px(250.), px(0.)), None);
        assert_eq!(grid.relaid_out(px(300.), px(-540.)), None);
    }

    #[test]
    fn a_column_from_structure_is_found_by_its_source_name_before_its_header() {
        // `editable_grid` shows `note` for the relation's `body`: Structure
        // lists `body`, and that is the column it has to land on.
        let grid = editable_grid();
        assert_eq!(grid.column_named("body"), Some(1));
        assert_eq!(grid.column_named("id"), Some(0));
        // `total` has no source column; its header is all there is.
        assert_eq!(grid.column_named("total"), Some(2));
        // Identifiers are compared exactly: a quoted `"ID"` is another column.
        assert_eq!(grid.column_named("ID"), None);
        assert_eq!(grid.column_named("missing"), None);
    }

    fn abcd() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: ["a", "b", "c", "d"].map(column).to_vec(),
                ..QueryResult::default()
            },
            Mode::default(),
        )
    }

    #[test]
    fn a_hidden_column_comes_back_where_it_was_fetched() {
        let mut grid = abcd();
        grid.hide_column(1);
        grid.hide_column(2);
        assert_eq!(grid.view, [0, 3]);
        assert_eq!(grid.hidden_columns(), 2);
        // The library's index skips the gutter; a hidden column has none.
        assert_eq!(grid.table_col(3), Some(1 + GUTTER));
        assert_eq!(grid.table_col(1), None);
        grid.show_column(2);
        assert_eq!(grid.view, [0, 2, 3]);
        grid.show_all_columns();
        assert_eq!(grid.view, [0, 1, 2, 3]);
    }

    #[test]
    fn the_last_drawn_column_stays() {
        let mut grid = abcd();
        for col in 0..4 {
            grid.hide_column(col);
        }
        assert_eq!(grid.view, [3]);
    }

    #[test]
    fn pinned_columns_lead_in_the_order_pinned_and_unpin_to_their_place() {
        let mut grid = abcd();
        grid.toggle_pinned(2);
        grid.toggle_pinned(0);
        assert_eq!(
            (grid.view.as_slice(), grid.pinned),
            ([2, 0, 1, 3].as_slice(), 2)
        );
        assert!(grid.is_pinned(0) && !grid.is_pinned(1));
        grid.toggle_pinned(2);
        assert_eq!(
            (grid.view.as_slice(), grid.pinned),
            ([0, 1, 2, 3].as_slice(), 1)
        );
        // Hiding a pinned column takes it out of the pinned run too.
        grid.hide_column(0);
        assert_eq!(
            (grid.view.as_slice(), grid.pinned),
            ([1, 2, 3].as_slice(), 0)
        );
        // Showing everything again keeps what is still pinned in front.
        grid.toggle_pinned(3);
        grid.show_all_columns();
        assert_eq!(
            (grid.view.as_slice(), grid.pinned),
            ([3, 0, 1, 2].as_slice(), 1)
        );
    }

    #[test]
    fn a_column_step_from_a_pinned_column_goes_to_the_one_drawn_beside_it() {
        let mut grid = abcd();
        grid.toggle_pinned(1);
        grid.toggle_pinned(3);
        assert_eq!(grid.view, [1, 3, 0, 2]);
        grid.set_active(0, 3);
        assert_eq!(grid.step_from_active(&Step::Cols(1), 1), Some((0, 0)));
        assert_eq!(grid.step_from_active(&Step::Cols(-1), 1), Some((0, 1)));
        grid.set_active(0, 2);
        assert_eq!(grid.step_from_active(&Step::Cols(1), 1), None);
    }

    #[test]
    fn a_rerun_keeps_hidden_and_pinned_columns_and_draws_one_just_added() {
        let mut grid = abcd();
        grid.hide_column(1);
        grid.toggle_pinned(3);
        let kept = grid.column_view();

        // The same columns, as a refresh or the next page brings them.
        let again = abcd().with_column_view(&kept);
        assert_eq!(
            (again.view.as_slice(), again.pinned),
            ([3, 0, 2].as_slice(), 1)
        );

        // The `SELECT` grew a column `e` and lost `c`: `e` is drawn, not
        // taken for hidden because the last run never listed it.
        let grown = ResultGrid::new(
            QueryResult {
                columns: ["a", "b", "d", "e"].map(column).to_vec(),
                ..QueryResult::default()
            },
            Mode::default(),
        )
        .with_column_view(&kept);
        assert_eq!(
            (grown.view.as_slice(), grown.pinned),
            ([2, 0, 3].as_slice(), 1)
        );
    }

    #[test]
    fn hidden_and_pinned_columns_survive_a_snapshot() {
        let mut grid = abcd();
        grid.hide_column(1);
        grid.toggle_pinned(3);
        let mut stored = grid.stored();
        // A column the result no longer has is ignored, not an error.
        stored.hidden.push(("gone".into(), 0));
        stored.pinned.push(("gone".into(), 0));

        let restored = ResultGrid::restored(&stored, Mode::default());
        assert_eq!(
            (restored.view.as_slice(), restored.pinned),
            ([3, 0, 2].as_slice(), 1)
        );
    }

    /// `names` over two rows, every cell `x`.
    fn filled(names: &[&str]) -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: names.iter().map(|name| column(name)).collect(),
                rows: rows(vec![names.iter().map(|_| Some("x".into())).collect(); 2]),
                ..QueryResult::default()
            },
            Mode::default(),
        )
    }

    #[test]
    fn many_customized_columns_number_duplicates_in_fetch_order() {
        let mut grid = filled(&["x"; 40]);
        grid.toggle_pinned(39);
        for col in 0..33 {
            grid.hide_column(col);
        }
        let view = grid.column_view();
        assert_eq!(view.pinned, [("x".into(), 39)]);
        assert_eq!(
            view.hidden,
            (0..33).map(|i| ("x".into(), i)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn column_picker_cannot_hide_an_open_input() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.set_active(0, 1);
        grid.editing = Some(Editing {
            row: 0,
            col: 1,
            input: None,
        });
        grid.toggle_picker_column(1);
        grid.show_only_columns(&[0]);
        assert_eq!(grid.view, [0, 1, 2]);
        assert_eq!(grid.active(), Some((0, 1)));
        assert!(grid.input_open());
    }

    #[test]
    fn column_picker_leaves_columns_alone_while_an_edit_is_pending() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));
        assert!(!grid.can_choose_columns());
        grid.toggle_picker_column(1);
        grid.show_only_columns(&[0]);
        assert_eq!(grid.view, [0, 1, 2]);
        assert!(grid.has_pending());
    }

    #[test]
    fn showing_only_matches_keeps_matching_pins_and_ignores_missing_indices() {
        let mut grid = abcd();
        grid.toggle_pinned(3);
        grid.toggle_pinned(0);
        grid.hide_column(2);
        grid.show_only_columns(&[1, 2, 3, 1, 42]);
        assert_eq!(grid.view, [3, 1, 2]);
        assert_eq!(grid.pinned, 1);
        grid.show_only_columns(&[]);
        assert_eq!(grid.view, [3, 1, 2]);
        grid.show_all_columns();
        assert_eq!(grid.view, [3, 0, 1, 2]);
    }

    #[test]
    fn restoring_many_hidden_columns_keeps_the_last_distinct_column() {
        let mut view = ColumnView {
            pinned: vec![("x".into(), 39), ("x".into(), 2)],
            hidden: (0..40).rev().map(|i| ("x".into(), i)).collect(),
            ..Default::default()
        };
        view.hidden.insert(1, ("x".into(), 39));
        view.hidden.insert(2, ("gone".into(), 0));
        let mut grid = filled(&["x"; 40]);
        grid.set_active(0, 1);
        let restored = grid.with_column_view(&view);
        assert_eq!(restored.view, [0]);
        assert_eq!(restored.pinned, 0);
        assert_eq!(restored.active, None);
    }

    #[test]
    fn hidden_columns_keep_fetch_order_even_when_duplicates_are_pinned() {
        let mut grid = filled(&["x", "y", "x", "x"]);
        grid.toggle_pinned(2);
        assert!(grid.column_view().hidden.is_empty());
        grid.hide_column(3);
        grid.hide_column(0);
        let view = grid.column_view();
        assert_eq!(view.hidden, [("x".into(), 0), ("x".into(), 2)]);
        assert_eq!(view.pinned, [("x".into(), 1)]);
    }

    #[test]
    fn a_second_column_of_the_same_name_stays_hidden_through_a_rerun() {
        // `SELECT a, a, b`, and the second `a` hidden.
        let mut grid = filled(&["a", "a", "b"]);
        grid.hide_column(1);
        let again = filled(&["a", "a", "b"]).with_column_view(&grid.column_view());
        assert_eq!(again.view, [0, 2]);

        // Both hidden, and the second pinned before that in another run.
        grid.hide_column(0);
        let again = filled(&["a", "a", "b"]).with_column_view(&grid.column_view());
        assert_eq!(again.view, [2]);
        let mut grid = filled(&["a", "a", "b"]);
        grid.toggle_pinned(1);
        let again = filled(&["a", "a", "b"]).with_column_view(&grid.column_view());
        assert_eq!(
            (again.view.as_slice(), again.pinned),
            ([1, 0, 2].as_slice(), 1)
        );
    }

    #[test]
    fn an_arrow_key_with_nothing_active_lands_on_the_first_column_drawn() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.hide_column(0);
        grid.select_row(1);
        assert_eq!(grid.active(), Some((1, 1)));

        let mut grid = filled(&["a", "b", "c"]);
        grid.toggle_pinned(2);
        grid.select_row(0);
        assert_eq!(grid.active(), Some((0, 2)));
    }

    #[test]
    fn hiding_the_column_under_the_ring_lets_the_ring_go() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.select_col(1);
        grid.hide_column(1);
        assert_eq!(grid.active(), None);
    }

    #[test]
    fn hiding_the_column_being_edited_closes_its_input() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.set_active(0, 1);
        grid.editing = Some(Editing {
            row: 0,
            col: 1,
            input: None,
        });
        grid.hide_column(1);
        assert!(grid.editing.is_none());

        // An input in another column stays open.
        let mut grid = filled(&["a", "b", "c"]);
        grid.set_active(0, 2);
        grid.editing = Some(Editing {
            row: 0,
            col: 2,
            input: None,
        });
        grid.hide_column(1);
        assert!(grid.editing.is_some());
    }

    #[test]
    fn the_column_selection_follows_the_ring_when_the_columns_move() {
        // `a b c d`, the ring on `c`: pinned, `c` is drawn first.
        let mut grid = filled(&["a", "b", "c", "d"]);
        grid.select_col(2);
        assert_eq!(grid.ring_table_col(), Some(2 + GUTTER));
        grid.toggle_pinned(2);
        assert_eq!(grid.ring_table_col(), Some(GUTTER));
        // `a` hidden: `c` stays first.
        grid.hide_column(0);
        assert_eq!(grid.ring_table_col(), Some(GUTTER));
        // `c` hidden: the selection has nowhere to be.
        grid.hide_column(2);
        assert_eq!(grid.ring_table_col(), None);
    }

    #[test]
    fn a_row_is_as_wide_as_the_columns_drawn() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.set_drawn_widths(&[px(100.), px(100.), px(100.)]);
        let full = grid.content_width();
        grid.hide_column(0);
        grid.hide_column(2);
        assert_eq!(grid.content_width(), full - 200.);
    }

    #[test]
    fn a_selection_carried_onto_a_hidden_column_is_refused() {
        let mut grid = filled(&["a", "b", "c"]);
        grid.select_col(1);
        let selection = grid.selection();
        let mut again = filled(&["a", "b", "c"]);
        again.hide_column(1);
        assert!(!again.select(selection));
        assert_eq!(again.active(), None);
    }

    #[test]
    fn a_resize_measures_the_active_cell_among_the_columns_that_scroll() {
        let mut grid = filled(&["id", "note", "total"]);
        grid.set_drawn_widths(&[px(180.), px(180.), px(180.)]);
        assert_eq!(grid.relaid_out(px(300.), px(0.)), None);
        grid.set_active(0, 2);
        // `note` hidden: `total` is drawn at 180..360, half in at 300.
        grid.hide_column(1);
        assert_eq!(grid.relaid_out(px(250.), px(0.)), Some(2));
        // `id` pinned too: `total` is the first column that scrolls.
        grid.toggle_pinned(0);
        assert_eq!(grid.relaid_out(px(200.), px(0.)), Some(2));
        // A pinned column is always in view; nothing to bring back.
        grid.set_active(0, 0);
        assert_eq!(grid.relaid_out(px(150.), px(0.)), None);
    }

    #[test]
    fn a_column_picked_on_a_result_with_no_rows_puts_the_ring_nowhere() {
        // "Copy row" slices the ring's row out of the result, so a ring on
        // row 0 of an empty one took the app down.
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a"), column("b")],
                ..QueryResult::default()
            },
            Mode::default(),
        );
        grid.select_col(1);
        assert_eq!(grid.active(), None);
    }

    #[test]
    fn a_clicked_cell_is_remembered_as_the_active_one() {
        // gpui-component has no cell selection -- `set_selected_row` and
        // `set_selected_col` are mutually exclusive modes, not two halves of a
        // coordinate -- so if the grid forgets this, `Enter` has no target.
        let mut grid = editable_grid();
        assert!(grid.active().is_none());

        grid.set_active(1, 1);
        assert_eq!(grid.active(), Some((1, 1)));
        grid.set_active(0, 2);
        assert_eq!(grid.active(), Some((0, 2)));
    }

    #[test]
    fn enter_opens_an_input_on_the_active_cell_and_refuses_where_it_must() {
        // The two halves of the keystroke: the active cell is what `Enter`
        // acts on, and being active does not make an unwritable cell writable.
        let mut grid = editable_grid();

        grid.set_active(1, 1);
        let (row, col) = grid.active().unwrap();
        assert!(grid.begin_edit(row, col));
        assert!(grid.editing.is_some());

        grid.cancel_edit();
        grid.set_active(1, 0);
        let (row, col) = grid.active().unwrap();
        assert!(!grid.begin_edit(row, col));
        assert!(grid.editing.is_none());
    }

    #[test]
    fn an_input_open_elsewhere_closes_when_another_cell_becomes_active() {
        // Two cells claiming the keyboard -- one holding a focused input, the
        // other wearing the ring `Enter` follows -- is a grid nobody can read.
        let mut grid = editable_grid();
        grid.set_active(0, 1);
        assert!(grid.begin_edit(0, 1));

        grid.set_active(1, 1);

        assert!(grid.editing.is_none());
    }

    #[test]
    fn a_double_click_opens_the_editor_when_the_cell_allows_one() {
        // GPUI's click plumbing needs a window this module does not build, so
        // this drives `begin_edit`, the function the listener calls, rather
        // than the listener itself. Copy-on-double-click is gone -- `cmd+c`
        // covers it -- so `begin_edit`'s answer is the whole outcome: an
        // editable cell opens, the primary key column (read-only) stays closed.
        let mut grid = editable_grid();

        assert!(grid.begin_edit(0, 1));
        assert!(grid.editing.is_some());

        grid.cancel_edit();
        assert!(!grid.begin_edit(0, 0));
        assert!(grid.editing.is_none());
    }

    #[test]
    fn folding_a_selected_row_keeps_the_column_and_a_selected_column_keeps_the_row() {
        // The library moves a row *or* a column; the ring is a cell. If a fold
        // dropped the other half, an arrow key would send the ring back to the
        // first column or the first row instead of one cell over.
        let mut grid = editable_grid();
        grid.set_active(1, 2);

        grid.select_row(0);
        assert_eq!(grid.active(), Some((0, 2)));
        grid.select_col(1);
        assert_eq!(grid.active(), Some((0, 1)));
    }

    #[test]
    fn folding_with_nothing_active_yet_lands_on_a_cell_that_exists() {
        // The first arrow key of a session arrives with no ring on screen. A
        // half-coordinate is not a cell, so the missing half has to be an
        // origin rather than nothing at all.
        let mut grid = editable_grid();
        grid.select_row(1);
        assert_eq!(grid.active(), Some((1, 0)));

        let mut grid = editable_grid();
        grid.select_col(2);
        assert_eq!(grid.active(), Some((0, 2)));
    }

    #[test]
    fn a_click_and_the_selection_event_it_causes_converge_on_one_cell() {
        // A cell click sets the coordinate here and makes the library emit
        // `SelectRow` for the same row. Whichever arrives first, both have to
        // leave the ring on the clicked cell -- a listener order that decided
        // the answer would be the same two-notions-of-position bug again.
        let mut clicked_first = editable_grid();
        clicked_first.set_active(1, 2);
        clicked_first.select_row(1);

        let mut event_first = editable_grid();
        event_first.select_row(1);
        event_first.set_active(1, 2);

        assert_eq!(clicked_first.active(), Some((1, 2)));
        assert_eq!(event_first.active(), Some((1, 2)));
    }

    #[test]
    fn a_step_off_the_edge_of_the_grid_goes_nowhere() {
        // At an edge the ring goes nowhere and never wraps; what an edge key
        // does with the input is `Workspace::step_past_edge`'s.
        assert_eq!(step_target((1, 1), &Step::Rows(1), 3, 3), Some((2, 1)));
        assert_eq!(step_target((1, 1), &Step::Cols(-1), 3, 3), Some((1, 0)));
        assert_eq!(step_target((0, 1), &Step::Rows(-1), 3, 3), None);
        assert_eq!(step_target((2, 1), &Step::Rows(1), 3, 3), None);
        assert_eq!(step_target((1, 0), &Step::Cols(-1), 3, 3), None);
        assert_eq!(step_target((1, 2), &Step::Cols(1), 3, 3), None);
    }

    #[test]
    fn an_input_does_not_survive_the_ring_moving_off_its_cell() {
        // An arrow key routes through the same guard a click does. An input
        // holding focus on one cell while the ring sits on another is two cells
        // claiming the keyboard, and `Enter` acting on neither.
        let mut grid = editable_grid();
        grid.set_active(0, 1);
        assert!(grid.begin_edit(0, 1));

        grid.select_row(1);

        assert!(grid.editing.is_none());
        assert_eq!(grid.active(), Some((1, 1)));
    }

    #[test]
    fn a_copy_offers_the_whole_value_and_not_the_string_the_column_shows() {
        // `cmd+c` on a value wider than its column has to carry the value. The
        // clipped display string is what the previous copy gesture deliberately
        // did not read, and the reason it read the fetched row instead.
        let value = "x".repeat(CELL_DISPLAY_LIMIT * 2);
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a"), column("b")],
                rows: rows(vec![vec![Some(value.clone()), None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        // Nothing active, nothing to copy.
        assert!(grid.active_value().is_none());

        grid.select_row(0);
        assert_eq!(grid.active_value(), Some(value.as_str()));
        assert_ne!(grid.shown(0, 0).as_deref(), Some(value.as_str()));

        // A NULL is an absent value, not the word the grid paints for one.
        grid.select_col(1);
        assert!(grid.active_value().is_none());
    }

    #[test]
    fn a_copy_stays_out_of_the_way_of_an_open_input() {
        // Inside an input `cmd+c` is the text selection's. A grid copy firing
        // there would replace what the user just selected with the whole cell.
        let mut grid = editable_grid();
        grid.set_active(0, 1);
        assert_eq!(grid.active_value(), Some("first"));

        assert!(grid.begin_edit(0, 1));
        assert!(grid.active_value().is_none());

        grid.cancel_edit();
        assert_eq!(grid.active_value(), Some("first"));
    }

    #[test]
    fn a_read_only_cell_still_has_a_value_to_copy() {
        // The point of the gesture: a join, an aggregate or a key column can
        // never open an input, and every one of them has values worth copying.
        let mut keyless = grid_of(&[Some("joined")]);
        keyless.select_row(0);
        assert!(!keyless.editable(0, 0));
        assert_eq!(keyless.active_value(), Some("joined"));

        let mut grid = editable_grid();
        grid.set_active(0, 0);
        assert!(!grid.editable(0, 0));
        assert_eq!(grid.active_value(), Some("7"));
    }

    #[test]
    fn a_fresh_result_set_starts_with_no_active_cell() {
        // A coordinate outliving its rows is what `render_td`'s bounds checks
        // are about: it would put the ring on a cell nobody clicked and point
        // `Enter` at a row that no longer exists. Dropped with the delegate.
        let mut grid = editable_grid();
        grid.set_active(1, 1);

        let replaced = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![Some("only".into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        assert!(replaced.active().is_none());
        // And an index that did outlive its rows opens nothing.
        assert!(!grid.begin_edit(9, 1));
    }

    /// A grid over `id, account_id, sku` — one key column between two that are
    /// not, so a mark by position would be visible as a mark on the wrong one.
    fn keyed_grid() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("account_id"), column("sku")],
                rows: rows(vec![vec![
                    Some("7".into()),
                    Some("42".into()),
                    Some("x".into()),
                ]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    #[test]
    fn a_column_other_relations_point_at_lists_them_by_table_and_column() {
        let mut grid = keyed_grid();
        let reference = |schema: &str, table: &str, column: &str, referenced: &str| db::Reference {
            schema: schema.into(),
            table: table.into(),
            column: column.into(),
            referenced_column: referenced.into(),
        };
        grid.mark_references(
            &[
                reference("public", "orders", "account_id", "id"),
                reference("audit", "log", "subject", "id"),
                reference("public", "tags", "sku", "sku"),
            ],
            "public",
        );

        let labels: Vec<_> = grid
            .reference_menu(0)
            .expect("id is pointed at")
            .iter()
            .map(|(index, label)| (*index, label.as_ref()))
            .collect();
        assert_eq!(labels, [(0, "orders.account_id"), (1, "audit.log.subject")]);
        assert!(grid.reference_menu(1).is_none());
        assert_eq!(grid.reference_menu(2).map(|menu| menu[0].0), Some(2));
    }

    #[test]
    fn only_the_columns_a_key_names_offer_to_follow_it() {
        let mut grid = keyed_grid();
        grid.mark_foreign_keys(&["account_id".to_string()]);

        assert!(!grid.follows_a_key(0));
        assert!(grid.follows_a_key(1));
        assert!(!grid.follows_a_key(2));
        // One hover group per key column, built here rather than per cell per
        // frame, and none at all for a column with nothing to follow.
        assert_eq!(grid.follow_group(0), None);
        assert_eq!(
            grid.follow_group(1).map(SharedString::as_ref),
            Some("follow-key-1")
        );
        assert_eq!(grid.follow_group(2), None);
    }

    #[test]
    fn a_key_naming_a_column_this_result_does_not_have_marks_nothing() {
        // The aliased-projection case: the structure names `account_id` and the
        // projection called it something else, so nothing is marked -- rather
        // than the column that happens to sit where `account_id` sat.
        let mut grid = keyed_grid();
        grid.mark_foreign_keys(&["owner_id".to_string()]);

        assert!((0..3).all(|col| !grid.follows_a_key(col)));
    }

    #[test]
    fn a_fresh_result_follows_nothing_until_the_structure_says_so() {
        // Every run replaces the delegate whole, so the marks are reapplied
        // from the structure rather than assumed to have survived.
        let mut grid = keyed_grid();
        grid.mark_foreign_keys(&["account_id".to_string()]);
        assert!(grid.follows_a_key(1));

        assert!(!keyed_grid().follows_a_key(1));
    }

    #[test]
    fn a_fitted_width_is_the_wider_of_header_and_value_between_the_minimum_and_the_cap() {
        assert_eq!(fitted_width(90.4, 120.2, 400., 0.), 121.);
        assert_eq!(fitted_width(20., 30., 400., 0.), MIN_COLUMN_WIDTH);
        assert_eq!(fitted_width(100., 2_000., 400., 0.), 400.);
        // A width carried from the last run wins over a narrower fit, and
        // over the cap too: it was on screen at that width.
        assert_eq!(fitted_width(100., 150., 400., 180.), 180.);
        assert_eq!(fitted_width(100., 150., 400., 520.), 520.);
    }

    /// A grid fitted in a face whose every character is 10px wide.
    fn measured(columns: Vec<DbColumn>, values: Vec<Vec<Option<String>>>) -> ResultGrid {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns,
                rows: rows(values),
                ..QueryResult::default()
            },
            Mode::default(),
        );
        grid.advances = Advances {
            value: 10.,
            name: 10.,
            data_type: 10.,
        };
        grid.refit();
        grid
    }

    fn widths(grid: &ResultGrid) -> Vec<Pixels> {
        grid.columns.iter().map(|column| column.width).collect()
    }

    #[test]
    fn a_column_is_fitted_to_what_its_cells_and_its_header_show() {
        let uuid = "77dd89bb-469c-4dad-9c3e-5f2a8b1c0d4e";
        let grid = measured(
            vec![
                typed("id", "uuid"),
                typed("created_at", "timestamp with time zone"),
                typed("total", "integer"),
                column("n"),
            ],
            vec![vec![
                Some(uuid.into()),
                Some("2024-01-02 03:04:05.678901+00".into()),
                Some("1234567".into()),
                None,
            ]],
        );
        // The value whole, inside the cell's padding and border.
        assert_eq!(grid.columns[0].width, px(18. + 360.));
        // The header whole: padding and the library's sort room, the name,
        // the type label and the sort control.
        assert_eq!(grid.columns[1].width, px(25. + 100. + 4. + 240. + 16.));
        // What the cell paints, and a NULL as the word painted for it.
        assert_eq!(grid.widest[2], "1234567".len());
        assert_eq!(grid.widest[3], NULL_LABEL.len());
        // Narrow, but still something to grab.
        assert_eq!(grid.columns[3].width, px(MIN_COLUMN_WIDTH));
    }

    #[test]
    fn matching_structure_keeps_repeated_headers_and_the_first_enum_with_choices() {
        let mut columns = vec![column("mood"), column("Mood"), column("mood")];
        let names: Vec<_> = (0..40).map(|i| format!("field{i}")).collect();
        columns.extend(names.iter().map(|name| column(name)));
        let mut grid = measured(columns, Vec::new());
        let mut keys = names;
        keys.push("mood".into());
        keys.reverse();
        grid.mark_columns(&keys, &[]);
        assert_eq!(
            grid.not_nullable,
            (0..43).filter(|&i| i != 1).collect::<Vec<_>>()
        );

        let mood = |choices| db::ColumnDefinition {
            name: "mood".into(),
            data_type: "enum".into(),
            nullable: false,
            default: None,
            comment: None,
            choices,
        };
        grid.mark_enums(&[
            mood(vec![]),
            mood(vec!["ok".into()]),
            mood(vec!["sad".into()]),
        ]);
        for index in [0, 2] {
            assert_eq!(
                grid.enum_column(index).unwrap().choices,
                choices_text(&["ok".into()])
            );
        }
        assert!(grid.enum_column(1).is_none());
        grid.mark_enums(&[]);
        assert!(grid.enums_marked());
        assert!(grid.enum_column(0).is_none());
    }

    #[test]
    fn a_header_tooltip_holds_the_comment_and_an_enums_values_within_bounds() {
        let names = ["id", "mood", "note", "id", "blank", "only_choices"];
        let mut grid = measured(names.map(column).to_vec(), Vec::new());
        let defined = |name: &str, comment: &str, choices: &[&str]| db::ColumnDefinition {
            name: name.into(),
            data_type: "text".into(),
            nullable: false,
            default: None,
            comment: Some(comment.into()),
            choices: choices.iter().map(ToString::to_string).collect(),
        };
        let long = "x".repeat(TOOLTIP_COMMENT_CHARS + 1);
        let structure = [
            defined("id", "The row's\r\n  own key", &[]),
            defined("mood", "How it felt", &["sad", "ok"]),
            defined("note", &long, &[]),
            defined("blank", " \n", &[]),
            defined("only_choices", " ", &["a", "b"]),
        ];
        grid.mark_tooltips(&structure);
        // What an unfocused pane draws.
        let grid = grid.preview();
        let shown = |col| {
            grid.header_tooltip(col)
                .map(|sections| sections.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        assert_eq!(shown(0).unwrap(), ["The row's own key"]);
        assert_eq!(shown(1).unwrap(), ["How it felt", "sad\nok"]);
        assert_eq!(shown(2).unwrap(), [format!("{}…", &long[1..])]);
        assert_eq!(shown(3), shown(0));
        assert_eq!(shown(4), None);
        assert_eq!(shown(5).unwrap(), ["a\nb"]);
    }

    #[test]
    fn an_enum_columns_header_is_fitted_to_its_label() {
        let spelled = "Enum8('sad' = 1, 'ok' = 2)";
        let mut grid = measured(vec![typed("mood", spelled)], Vec::new());
        assert_eq!(grid.columns[0].width, px(25. + 40. + 4. + 260. + 16.));
        let mood = || db::ColumnDefinition {
            name: "mood".into(),
            data_type: spelled.into(),
            nullable: false,
            default: None,
            comment: None,
            choices: vec!["sad".into(), "ok".into()],
        };
        grid.mark_enums(&[mood()]);
        let labelled = px(25. + 40. + 4. + 40. + 16.);
        assert_eq!(grid.columns[0].width, labelled);

        // Rows that landed before the structure carry the spelled-out width.
        let (names, widths) = measured(vec![typed("mood", spelled)], Vec::new()).layout();
        let mut landed =
            measured(vec![typed("mood", spelled)], Vec::new()).with_layout(&names, &widths);
        assert!(!landed.enums_marked());
        landed.mark_enums(&[mood()]);
        assert!(landed.enums_marked());
        assert_ne!(landed.columns[0].width, labelled);
        landed.refit_enums();
        assert_eq!(landed.columns[0].width, labelled);
        // The same tab in an unfocused pane.
        assert_eq!(landed.preview().type_label(0), Some("enum"));
    }

    #[test]
    fn hidden_types_leave_a_header_only_its_name() {
        let mut grid = measured(
            vec![typed("created_at", "timestamp with time zone")],
            Vec::new(),
        );
        grid.show_types = false;
        grid.refit();
        assert_eq!(grid.columns[0].width, px(25. + 100. + 16.));
        assert!(grid.resized);
    }

    #[test]
    fn hiding_types_narrows_a_column_whose_width_was_carried_over() {
        let typed_header = px(25. + 100. + 4. + 240. + 16.);
        let mut grid = measured(
            vec![typed("created_at", "timestamp with time zone")],
            Vec::new(),
        );
        grid.sizing[0] = Sizing::Fitted {
            floor: f32::from(typed_header),
        };
        grid.refit();
        assert_eq!(grid.columns[0].width, typed_header);

        grid.hide_types();
        assert_eq!(grid.columns[0].width, px(25. + 100. + 16.));
        assert_eq!(grid.layout().1[0].width, px(25. + 100. + 16.));
    }

    #[test]
    fn a_rerun_with_types_hidden_keeps_the_width_it_carried() {
        let mut grid = measured(vec![column("v")], vec![vec![Some("short".into())]]);
        grid.carry_widths(&[ColumnWidth {
            width: px(300.),
            dragged: false,
        }]);
        grid.show_types = false;
        grid.refit();
        assert_eq!(grid.columns[0].width, px(300.));
    }

    #[test]
    fn a_key_column_makes_room_for_its_icon() {
        let mut grid = measured(vec![column("identifier")], vec![]);
        let plain = grid.columns[0].width;
        grid.mark_primary_key(&["identifier".into()]);
        assert_eq!(grid.columns[0].width, plain + px(16.));
    }

    #[test]
    fn streamed_rows_widen_a_column_until_enough_are_in_and_never_narrow_it() {
        let mut grid = measured(vec![column("v")], Vec::new());
        grid.append_rows(rows(vec![vec![Some("x".repeat(20))]]));
        assert_eq!(widths(&grid), [px(218.)]);
        assert!(std::mem::take(&mut grid.resized));

        grid.append_rows(rows(vec![vec![Some("short".into())]]));
        assert_eq!(widths(&grid), [px(218.)]);
        assert!(!grid.resized);

        // Past the rows a column is fitted to, a wider value ellipsizes.
        grid.append_rows(rows(vec![vec![Some("y".repeat(20))]; FITTED_ROWS]));
        grid.append_rows(rows(vec![vec![Some("z".repeat(30))]]));
        assert_eq!(widths(&grid), [px(218.)]);
    }

    #[test]
    fn a_long_value_is_fitted_no_wider_than_the_cap() {
        let grid = measured(vec![column("doc")], vec![vec![Some("{}".repeat(500))]]);
        assert_eq!(widths(&grid), [px(MAX_FITTED_WIDTH)]);
    }

    #[test]
    fn a_dragged_column_is_never_fitted_again() {
        let mut grid = measured(vec![column("a"), column("b")], Vec::new());
        let b = grid.columns[1].width;
        grid.set_drawn_widths(&[px(90.), b]);
        grid.append_rows(rows(vec![vec![Some("x".repeat(30)), Some("y".repeat(30))]]));
        assert_eq!(widths(&grid), [px(90.), px(318.)]);
    }

    #[test]
    fn a_rerun_keeps_dragged_widths_and_fits_no_narrower_than_before() {
        let long = vec![vec![Some("x".repeat(30)), Some("y".repeat(30))]];
        let mut first = measured(vec![column("a"), column("b")], long);
        let b = first.columns[1].width;
        first.set_drawn_widths(&[px(90.), b]);
        let (names, carried) = first.layout();

        let short = vec![vec![Some("x".into()), Some("y".into())]];
        let mut again =
            measured(vec![column("a"), column("b")], short).with_layout(&names, &carried);
        assert_eq!(widths(&again), [px(90.), px(318.)]);

        again.append_rows(rows(vec![vec![Some("x".repeat(36)), Some("y".repeat(36))]]));
        assert_eq!(widths(&again), [px(90.), px(378.)]);
    }

    #[test]
    fn a_restore_keeps_what_was_dragged_and_never_goes_below_the_minimum() {
        let mut grid = editable_grid();
        let total = grid.columns[2].width;
        grid.set_drawn_widths(&[px(20.), px(190.), total]);

        let (_, carried) = ResultGrid::restored(&grid.stored(), Mode::ReadWrite).layout();
        assert_eq!(
            carried,
            [
                ColumnWidth {
                    width: px(MIN_COLUMN_WIDTH),
                    dragged: true,
                },
                ColumnWidth {
                    width: px(190.),
                    dragged: true,
                },
                ColumnWidth {
                    width: total,
                    dragged: false,
                },
            ]
        );
    }

    fn four_row_grid() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: vec![column("id")],
                rows: rows((0..4).map(|row| vec![Some(row.to_string())]).collect()),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    #[test]
    fn a_plain_click_replaces_the_selection_a_shift_click_extends_it_and_a_toggle_click_adds_or_removes_one()
     {
        let mut grid = four_row_grid();
        grid.click_row(1, false, false);
        assert_eq!(grid.selected_row_indices(), vec![1]);

        grid.click_row(3, true, false);
        assert_eq!(grid.selected_row_indices(), vec![1, 2, 3]);

        grid.click_row(0, false, true);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 2, 3]);

        // Toggling an already-selected row removes just that one.
        grid.click_row(2, false, true);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 3]);

        // A plain click replaces the whole selection with the one row.
        grid.click_row(3, false, false);
        assert_eq!(grid.selected_row_indices(), vec![3]);

        grid.clear_row_selection();
        assert!(grid.selected_row_indices().is_empty());
    }

    #[test]
    fn with_nothing_selected_the_active_cells_row_is_what_copies() {
        let mut grid = four_row_grid();
        assert!(grid.selected_row_indices().is_empty());
        grid.set_active(2, 0);
        assert_eq!(grid.selected_row_indices(), vec![2]);
    }

    #[test]
    fn shift_click_keeps_the_first_click_as_anchor_when_the_range_shrinks_or_reverses() {
        let mut grid = four_row_grid();
        grid.click_row(1, false, false);
        grid.set_active(1, 0);

        for (row, expected) in [(3, vec![1, 2, 3]), (2, vec![1, 2]), (0, vec![0, 1])] {
            grid.click_row(row, true, false);
            grid.set_active(row, 0);
            assert_eq!(grid.selected_row_indices(), expected);
            assert_eq!(grid.row_selection_anchor, Some(1));
        }
    }

    #[test]
    fn keyboard_movement_folds_into_the_selection_like_a_plain_click() {
        // `select_row` is what `TableEvent::SelectRow` -- the library's own
        // arrow-key movement -- folds into. Without updating the selection
        // too, the ring would move off a multi-row selection while the old
        // rows kept their tint and "Copy Rows As" kept copying them.
        let mut grid = four_row_grid();
        grid.click_row(1, false, false);
        grid.click_row(3, true, false);
        assert_eq!(grid.selected_row_indices(), vec![1, 2, 3]);

        grid.select_row(2);
        assert_eq!(grid.selected_row_indices(), vec![2]);
        assert_eq!(grid.row_selection_anchor, Some(2));
    }

    #[test]
    fn a_column_step_keeps_the_row_panels_row() {
        // The library stops reporting its selected row once `right` switches
        // it to selecting a column, and the row panel closed on every other
        // arrow press while it read that.
        let mut grid = four_row_grid();
        grid.select_row(2);
        grid.select_col(1);
        assert_eq!(grid.selected_row(), Some(2));
    }

    #[test]
    fn the_echo_of_a_pointer_selection_keeps_the_rows_it_chose() {
        // A shift- or toggle-click tells the library its row, and the library
        // answers with the same `SelectRow` a keyboard move sends. Folding that
        // echo like a keystroke collapsed every range to the clicked row.
        let mut grid = four_row_grid();
        grid.click_row(0, false, false);
        grid.click_row(2, true, false);
        grid.pointer_row = Some(2);
        grid.select_row(2);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 2]);

        grid.click_row(3, false, true);
        grid.pointer_row = Some(3);
        grid.select_row(3);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 2, 3]);

        // Spent by its echo: the next keyboard move collapses as before.
        grid.select_row(1);
        assert_eq!(grid.selected_row_indices(), vec![1]);
    }

    #[test]
    fn a_right_click_outside_the_selection_replaces_it_and_inside_it_leaves_it_alone() {
        // Scenario: left-click row 1, right-click row 3 -- "Copy Row(s) As"
        // must act on row 3, the row actually under the pointer, not the
        // stale selection from before.
        let mut grid = four_row_grid();
        grid.click_row(1, false, false);
        grid.right_click_cell(3, 0);
        assert_eq!(grid.selected_row_indices(), vec![3]);

        grid.click_row(1, false, false);
        grid.click_row(2, true, false);
        grid.right_click_cell(2, 0);
        assert_eq!(grid.selected_row_indices(), vec![1, 2]);
    }

    fn people_grid() -> ResultGrid {
        ResultGrid::new(
            QueryResult {
                columns: ["id", "name", "email", "created_at"].map(column).to_vec(),
                rows: rows(
                    (0..4)
                        .map(|row| {
                            ["id", "name", "email", "at"]
                                .map(|field| Some(format!("{field}{row}")))
                                .to_vec()
                        })
                        .collect(),
                ),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
    }

    fn copied_text(grid: &ResultGrid) -> Option<String> {
        grid.rows_as(FixedCopy::Text).and_then(|item| item.text())
    }

    /// A copy that waits for its table's fills writes the rows selected when
    /// it was asked for, not the ones selected by the time it writes.
    #[test]
    fn a_waiting_copy_keeps_the_rows_it_was_asked_for() {
        let mut grid = people_grid();
        grid.click_row(1, false, false);
        grid.click_row(2, true, false);
        let rows = grid.pick_rows_as(FixedCopy::Text).unwrap();
        let cells = grid.pick_copy(ExportFormat::Tsv).unwrap();
        grid.click_row(3, false, false);
        let text = grid
            .render_rows_as(FixedCopy::Text, &rows, None)
            .and_then(|item| item.text());
        assert_eq!(
            text.as_deref(),
            Some("id1\tname1\temail1\tat1\nid2\tname2\temail2\tat2")
        );
        let copied = grid
            .render_copy(ExportFormat::Tsv, &cells, None)
            .unwrap()
            .item
            .text();
        let copied = copied.unwrap();
        assert!(
            copied.contains("name1") && copied.contains("name2"),
            "{copied}"
        );
        assert!(!copied.contains("name3"), "{copied}");
    }

    /// The fixed Copy Rows As → INSERT SQL joins its statements with a line
    /// break and ends on none, as it always has; only an export ends each one.
    #[test]
    fn copy_rows_as_insert_sql_ends_on_no_line_break() {
        let mut grid = people_grid();
        grid.click_row(1, false, false);
        grid.click_row(2, true, false);
        let text = grid
            .rows_as(FixedCopy::InsertSql)
            .and_then(|item| item.text())
            .unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(!text.ends_with('\n'), "{text:?}");
    }

    /// A result with no table of its own behind it, a view, still names the
    /// tab's relation in a copy as INSERTs, as Copy Results does.
    #[test]
    fn a_copy_as_inserts_names_the_relation_the_tab_gives_a_view() {
        let mut grid = people_grid();
        grid.click_row(1, false, false);
        let picked = grid.pick_rows_as(FixedCopy::InsertSql).unwrap();
        let text = |relation| {
            grid.render_rows_as(FixedCopy::InsertSql, &picked, relation)
                .and_then(|item| item.text())
                .unwrap()
        };
        assert!(text(None).contains("INTO table_name "));
        let named = text(Some(("public".into(), "people_view".into())));
        assert!(
            named.contains("INTO \"public\".\"people_view\" "),
            "{named}"
        );
    }

    /// Text is what it was before the TSV writer: a NULL spelled out, so
    /// rows that end in one are still rows on paste.
    #[test]
    fn a_text_copy_spells_out_its_nulls() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![Some("a".into())], vec![None], vec![None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.click_row(0, false, false);
        grid.click_row(2, true, false);
        assert_eq!(copied_text(&grid).as_deref(), Some("a\nNULL\nNULL"));
    }

    /// A copy as HTML is the table, offered as HTML and, to what takes only
    /// text, as its markup: what the user chose, as a file export writes it.
    #[test]
    fn a_copy_as_html_is_its_markup_as_html_and_as_text() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![Some("<x>".into())], vec![None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.click_row(0, false, false);
        grid.click_row(1, true, false);
        let picked = grid.pick_copy(ExportFormat::Html).unwrap();
        let copied = grid.render_copy(ExportFormat::Html, &picked, None).unwrap();
        assert!(copied.html);
        let html = copied.item.text().unwrap();
        assert!(html.contains("<tr><td>&lt;x&gt;</td></tr>"), "{html}");
        assert!(html.contains("<tr><td>NULL</td></tr>"), "{html}");
        assert!(
            copied.item.metadata().is_some(),
            "a paste back takes the rows"
        );
    }

    /// Two cells in different rows and columns copy two rows of two fields:
    /// the values where the rows and the columns they cover cross.
    #[test]
    fn picked_cells_copy_the_rows_and_columns_they_cover() {
        let mut grid = people_grid();
        grid.click_cell(1, 1, false, false);
        grid.click_cell(3, 3, false, true);
        assert_eq!(grid.covered(), Some((vec![1, 3], vec![1, 3])));
        // Painted as copied: the crossings nobody clicked too, and nothing else.
        assert!(grid.cell_picked(1, 3) && grid.cell_picked(3, 1));
        assert!(!grid.cell_picked(2, 1) && !grid.cell_picked(1, 2));
        assert_eq!(
            copied_text(&grid).as_deref(),
            Some("name1\tat1\nname3\tat3")
        );
        assert_eq!(grid.copied_row_count(), 2);
        // The rows are what a row action acts on.
        assert_eq!(grid.selected_row_indices(), vec![1, 3]);

        // An INSERT takes its rows whole.
        let inserts = grid
            .rows_as(FixedCopy::InsertSql)
            .and_then(|item| item.text())
            .unwrap();
        assert!(
            inserts.contains("id1") && inserts.contains("email3"),
            "{inserts}"
        );

        // Toggled back to one cell, the selection is the ring's row again.
        grid.click_cell(3, 3, false, true);
        assert_eq!(grid.covered(), None);
        assert_eq!(grid.selected_row_indices(), vec![1]);
    }

    /// A toggle that leaves one cell copies that cell, and one that leaves
    /// none copies nothing: never the cell the toggle just took out.
    #[test]
    fn a_toggled_off_cell_is_never_what_a_copy_takes() {
        let mut grid = people_grid();
        let copied = |grid: &ResultGrid| grid.copy().and_then(|item| item.text());
        grid.click_cell(0, 1, false, false);
        grid.click_cell(2, 3, false, true);
        grid.click_cell(2, 3, false, true);
        assert_eq!(grid.active(), Some((0, 1)));
        assert_eq!(copied(&grid).as_deref(), Some("name0"));

        grid.click_cell(0, 1, false, true);
        assert_eq!(copied(&grid), None);
        assert!(grid.rows_as(FixedCopy::Text).is_none());
    }

    /// The last column toggled off copies nothing, and neither does the last
    /// cell, until the ring moves: then the cell it moved to copies.
    #[test]
    fn an_emptied_selection_copies_nothing_until_the_ring_moves() {
        let mut grid = people_grid();
        let copied = |grid: &ResultGrid| grid.copy().and_then(|item| item.text());
        grid.click_column(2, false, true);
        grid.click_column(2, false, true);
        assert_eq!(copied(&grid), None);
        assert!(grid.rows_as(FixedCopy::Text).is_none());

        grid.click_cell(0, 1, false, false);
        grid.click_cell(0, 1, false, true);
        assert_eq!(copied(&grid), None);
        grid.select_col(2);
        assert_eq!(copied(&grid).as_deref(), Some("email0"));
        assert_eq!(grid.selected_row_indices(), vec![0]);
    }

    /// A column picked again before any row arrives copies once rows do.
    #[test]
    fn a_column_picked_again_before_rows_arrive_copies_them() {
        let mut grid = people_grid();
        let rows = grid.take_rows();
        grid.click_column(2, false, true);
        grid.click_column(2, false, true);
        grid.click_column(2, false, true);
        grid.append_rows(rows);
        assert_eq!(grid.active(), Some((0, 2)));
        let copied = grid.copy().and_then(|item| item.text());

        // The finished result, a fresh grid, takes the ring the same way.
        let mut early = people_grid();
        let _ = early.take_rows();
        early.click_column(2, false, true);
        let mut fresh = people_grid();
        assert!(fresh.select(early.selection()));
        assert_eq!(fresh.active(), Some((0, 2)));
        assert_eq!(
            copied.as_deref(),
            Some("email\nemail0\nemail1\nemail2\nemail3\n")
        );
    }

    /// A refreshed grid keeps an emptied selection empty.
    #[test]
    fn an_emptied_selection_stays_empty_across_a_refresh() {
        let mut grid = people_grid();
        grid.click_cell(0, 1, false, false);
        grid.click_cell(0, 1, false, true);
        let mut fresh = people_grid();
        assert!(fresh.select(grid.selection()));
        assert_eq!(fresh.copy().and_then(|item| item.text()), None);
    }

    /// A column picked with no ring, as a sort in memory leaves it, puts the
    /// ring on that column, which the palette's copies are asked of.
    #[test]
    fn a_picked_column_takes_the_ring() {
        let mut grid = people_grid();
        assert_eq!(grid.active(), None);
        grid.click_column(2, false, true);
        assert_eq!(grid.active(), Some((0, 2)));
        assert_eq!(grid.covered(), Some((vec![0, 1, 2, 3], vec![2])));
    }

    #[test]
    fn a_shift_click_picks_the_rectangle_from_the_anchor_in_drawn_order() {
        let mut grid = people_grid();
        grid.click_cell(2, 2, false, false);
        grid.click_cell(0, 1, true, false);
        assert_eq!(grid.covered(), Some((vec![0, 1, 2], vec![1, 2])));
        // A hidden column is not drawn, so it is neither spanned nor copied.
        grid.hide_column(2);
        assert_eq!(grid.covered(), Some((vec![0, 1, 2], vec![1])));
    }

    /// A modified click after the gutter picked rows adds to those rows, whole,
    /// and takes a row out or extends them as a click in the gutter would.
    #[test]
    fn a_toggled_cell_adds_to_rows_the_gutter_picked() {
        let mut grid = people_grid();
        grid.click_row(0, false, false);
        grid.rows_from_gutter = true;
        grid.click_cell(2, 1, false, true);
        assert_eq!(grid.covered(), None);
        assert_eq!(grid.selected_row_indices(), vec![0, 2]);
        assert_eq!(
            copied_text(&grid).as_deref(),
            Some("id0\tname0\temail0\tat0\nid2\tname2\temail2\tat2")
        );

        grid.click_cell(0, 3, false, true);
        assert_eq!(grid.selected_row_indices(), vec![2]);
        assert_eq!(
            grid.copy().and_then(|item| item.text()).as_deref(),
            Some("id\tname\temail\tcreated_at\nid2\tname2\temail2\tat2\n")
        );

        grid.click_cell(3, 0, true, false);
        assert_eq!(grid.covered(), None);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 2, 3]);
    }

    /// Once the gutter has taken its last row out, a cmd-click on a cell
    /// picks that cell, not its row.
    #[test]
    fn a_cmd_click_after_the_gutter_emptied_picks_the_cell() {
        let mut grid = people_grid();
        grid.click_row(3, false, false);
        grid.rows_from_gutter = true;
        grid.click_row(3, false, true);
        grid.rows_from_gutter = true;
        grid.click_cell(1, 2, false, true);
        assert!(!grid.rows_from_gutter);
        assert_eq!(grid.selected_row_indices(), vec![1]);
        assert_eq!(
            grid.copy().and_then(|item| item.text()).as_deref(),
            Some("email1")
        );
    }

    /// A shift-click down a long result is one rectangle, not a cell per row
    /// and column, and a toggle inside it splits it rather than walking it.
    #[test]
    fn a_rectangle_is_kept_as_one_pick_however_many_cells_it_covers() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: ["a", "b", "c", "d"].map(column).to_vec(),
                rows: rows((0..10_000).map(|_| vec![Some("x".into()); 4]).collect()),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        grid.click_cell(0, 0, false, false);
        grid.click_cell(9_999, 3, true, false);
        assert_eq!(grid.cell_picks.len(), 1);
        assert_eq!(grid.copied_row_count(), 10_000);

        grid.click_cell(5_000, 2, false, true);
        assert_eq!(grid.cell_picks.len(), 2);
        assert_eq!(grid.copied_row_count(), 9_999);
        assert!(!grid.cell_picked(5_000, 0) && grid.cell_picked(5_001, 0));

        let mut fresh = ResultGrid::new(grid.result().clone(), Mode::ReadWrite);
        assert!(fresh.select(grid.selection()));
        assert_eq!(fresh.cell_picks, grid.cell_picks);
        assert_eq!(fresh.covered(), grid.covered());
    }

    /// Inside a rectangle a cell cannot leave alone, so a toggle takes its
    /// row out; the ring stays on a cell still picked, or goes to the
    /// nearest one, in its column first.
    #[test]
    fn a_toggle_inside_a_rectangle_takes_its_row_out() {
        let mut grid = people_grid();
        grid.click_cell(0, 1, false, false);
        grid.click_cell(3, 2, true, false);
        assert_eq!(grid.active(), Some((3, 2)));

        grid.click_cell(2, 1, false, true);
        assert_eq!(grid.covered(), Some((vec![0, 1, 3], vec![1, 2])));
        assert!(!grid.cell_picked(2, 1) && !grid.cell_picked(2, 2));
        assert_eq!(grid.active(), Some((3, 2)), "still picked, so it stays");

        grid.click_cell(3, 1, false, true);
        assert_eq!(grid.covered(), Some((vec![0, 1], vec![1, 2])));
        assert_eq!(grid.active(), Some((1, 2)), "the nearest in its column");
        assert_eq!(
            copied_text(&grid).as_deref(),
            Some("name0\temail0\nname1\temail1")
        );
    }

    /// A cmd-click on a crossing nobody clicked takes its row out rather than
    /// adding a pick that changes nothing painted.
    #[test]
    fn a_cmd_click_on_a_crossing_takes_its_row_out() {
        let mut grid = people_grid();
        grid.click_cell(1, 1, false, false);
        grid.click_cell(3, 3, false, true);
        assert!(grid.cell_picked(1, 3));
        grid.click_cell(1, 3, false, true);
        assert!(!grid.covers(1, 3) && !grid.covers(1, 1));
        assert_eq!(grid.selected_row_indices(), vec![3]);
        assert_eq!(grid.active(), Some((3, 3)));
        assert_eq!(
            grid.copy().and_then(|item| item.text()).as_deref(),
            Some("at3")
        );
    }

    /// A cell in one rectangle whose row another rectangle also covers
    /// leaves with its row, from both.
    #[test]
    fn a_cmd_click_where_rectangles_overlap_takes_the_row_from_both() {
        let mut grid = people_grid();
        grid.click_cell(0, 1, false, false);
        grid.click_cell(2, 2, true, false);
        grid.click_cell(1, 3, false, true);
        grid.click_cell(3, 3, true, true);
        assert_eq!(grid.covered(), Some((vec![0, 1, 2, 3], vec![1, 2, 3])));
        grid.click_cell(1, 1, false, true);
        assert!(!grid.cell_picked(1, 1));
        assert_eq!(grid.covered(), Some((vec![0, 2, 3], vec![1, 2, 3])));
    }

    /// A one-row rectangle loses just the cell toggled, and the ring goes to
    /// the nearest cell left in its row.
    #[test]
    fn a_toggle_in_a_one_row_rectangle_takes_the_cell_out() {
        let mut grid = people_grid();
        grid.click_cell(1, 0, false, false);
        grid.click_cell(1, 3, true, false);
        grid.click_cell(1, 3, false, true);
        assert_eq!(grid.covered(), Some((vec![1], vec![0, 1, 2])));
        assert_eq!(grid.active(), Some((1, 2)));
    }

    /// An arrow off picked cells leaves the ring's row alone selected, as
    /// `up` and `down` do, and off rows the gutter picked leaves them picked.
    #[test]
    fn an_arrow_off_picked_cells_selects_the_rings_row_alone() {
        let mut grid = people_grid();
        grid.click_cell(1, 1, false, false);
        grid.click_cell(3, 3, false, true);
        grid.select_col(2);
        assert_eq!(grid.covered(), None);
        assert_eq!(grid.selected_rows, [3].into());
        assert_eq!(grid.row_selection_anchor, Some(3));
        assert_eq!(
            grid.copy().and_then(|item| item.text()).as_deref(),
            Some("email3")
        );

        grid.click_row(0, false, false);
        grid.click_row(2, true, false);
        grid.rows_from_gutter = true;
        grid.select_col(1);
        assert_eq!(grid.selected_row_indices(), vec![0, 1, 2]);
    }

    /// A plain click keeps its row through an arrow, so the gutter extends
    /// from it.
    #[test]
    fn an_arrow_after_a_plain_click_keeps_its_row_for_the_gutter() {
        let mut grid = people_grid();
        grid.click_cell(1, 2, false, false);
        grid.select_col(3);
        assert_eq!(grid.selected_rows, [1].into());
        assert_eq!(grid.row_selection_anchor, Some(1));
        grid.click_row(3, true, false);
        assert_eq!(grid.selected_row_indices(), vec![1, 2, 3]);
    }

    #[test]
    fn picked_columns_keep_nulls_and_pad_short_rows_in_display_order() {
        let mut grid = filled(&["a", "b", "c"]);
        Arc::make_mut(&mut grid.result).rows = rows(vec![
            vec![None, Some("b".into()), Some("c".into())],
            vec![Some("a".into())],
        ]);
        let picked = grid.cells_of(&[1, 0], &[2, 0]).unwrap();
        assert_eq!(
            picked.rows,
            rows(vec![
                vec![None, Some("a".into())],
                vec![Some("c".into()), None]
            ])
        );
    }

    #[test]
    fn picked_columns_copy_every_row_and_pick_no_row() {
        let mut grid = people_grid();
        grid.set_active(2, 0);
        grid.click_column(1, false, true);
        grid.click_column(3, false, true);
        assert_eq!(grid.covered(), Some((vec![0, 1, 2, 3], vec![1, 3])));
        assert_eq!(grid.copied_row_count(), 4);
        let json = grid
            .rows_as(FixedCopy::Json)
            .and_then(|item| item.text())
            .unwrap();
        assert!(
            json.contains("name0") && json.contains("at3") && !json.contains("email"),
            "{json}"
        );
        // Delete row acts on the ring's row, as after any header click.
        assert_eq!(grid.selected_row_indices(), vec![2]);

        grid.click_column(2, true, false);
        assert_eq!(grid.covered(), Some((vec![0, 1, 2, 3], vec![2, 3])));

        // An arrow moves the ring off what was picked.
        grid.select_col(0);
        assert_eq!(grid.covered(), None);
    }

    #[test]
    fn a_cell_selection_survives_a_refresh_that_keeps_its_cells() {
        let mut grid = people_grid();
        grid.click_cell(0, 1, false, false);
        grid.click_cell(1, 2, false, true);
        let picked = grid.covered();
        let mut fresh = people_grid();
        assert!(fresh.select(grid.selection()));
        assert_eq!(fresh.covered(), picked);
    }

    #[test]
    fn toggle_can_remove_the_last_row_without_copying_the_active_cell_instead() {
        let mut grid = four_row_grid();
        grid.click_row(1, false, false);
        grid.set_active(1, 0);
        grid.click_row(1, false, true);
        assert!(grid.selected_row_indices().is_empty());
        assert!(grid.rows_as(FixedCopy::Text).is_none());
    }

    #[test]
    fn shift_alone_replaces_disjoint_rows_and_secondary_shift_adds_a_range() {
        let mut grid = four_row_grid();
        grid.click_row(0, false, false);
        grid.click_row(2, false, true);
        grid.click_row(3, true, true);
        assert_eq!(grid.selected_row_indices(), vec![0, 2, 3]);
        grid.click_row(3, true, false);
        assert_eq!(grid.selected_row_indices(), vec![2, 3]);

        grid.clear_row_selection();
        grid.click_row(1, true, false);
        grid.click_row(3, true, false);
        assert_eq!(grid.selected_row_indices(), vec![1, 2, 3]);
    }

    #[test]
    fn copy_rows_as_text_joins_every_selected_row_in_order() {
        let mut grid = four_row_grid();
        grid.click_row(2, false, false);
        grid.click_row(0, true, false);
        assert_eq!(
            grid.rows_as(FixedCopy::Text).and_then(|item| item.text()),
            Some("0\n1\n2".into())
        );
    }

    #[test]
    fn the_row_panel_stages_into_any_cell_and_reads_back_what_is_staged() {
        // The panel stages into the field it was typed in, which need not be
        // the active cell, and shows what the grid paints there.
        let mut grid = editable_grid();
        grid.active = Some((0, 0));
        let edited = NewValue::Value("edited".into());
        assert!(grid.stage(1, 1, edited.clone()));
        assert_eq!(grid.pending_value(1, 1), Some(&edited));
        assert_eq!(grid.pending_value(0, 1), None);
        assert_eq!(grid.edit_seed(1, 1), "edited");
        assert_eq!(grid.edit_seed(0, 1), "first");
        let fields = grid.fields(1);
        assert_eq!(fields[1].value.as_deref(), Some("edited"));
        assert_eq!(fields[1].edit, Some(edited));
        assert!(fields[0].edit.is_none());

        // A keyword is no text: an input on it starts empty, and the field
        // has no value to show, only the edit saying which keyword it is.
        assert!(grid.stage(1, 1, NewValue::Default));
        assert_eq!(grid.edit_seed(1, 1), "");
        let field = grid.fields(1).remove(1);
        assert!(field.value.is_none());
        assert_eq!(field.edit, Some(NewValue::Default));

        // Typing the fetched value back is no edit at all.
        assert!(grid.stage(1, 1, NewValue::Value("second".into())));
        assert_eq!(grid.pending_value(1, 1), None);
        assert!(grid.fields(1)[1].edit.is_none());
    }

    #[test]
    fn a_row_reads_out_as_its_named_and_typed_fields() {
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![
                    DbColumn {
                        name: "id".into(),
                        data_type: Some("int4".into()),
                    },
                    column("note"),
                ],
                rows: rows(vec![vec![Some("7".into()), None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        let fields = grid.fields(0);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "id");
        assert_eq!(
            fields[0].data_type.as_ref().map(SharedString::as_ref),
            Some("int4")
        );
        assert_eq!(
            fields[0].value.as_ref().map(SharedString::as_ref),
            Some("7")
        );
        // A NULL has to stay absent rather than becoming the word for one.
        assert!(fields[1].value.is_none());
        // A type dbdelve could not learn is shown as nothing, never as a guess.
        assert!(fields[1].data_type.is_none());
        // A selection can outlive the rows it was made against.
        assert!(grid.fields(4).is_empty());
    }

    #[test]
    fn the_inspector_breaks_a_json_document_up_and_leaves_everything_else_alone() {
        let document = indented_json(r#"{"aoi":{"acres":69.7},"tags":[1,2]}"#).unwrap();
        assert!(document.starts_with("{\n"), "{document}");
        assert!(document.contains("\n  \"tags\""), "{document}");

        // All valid JSON, and all already spelled the only way they can be.
        // Reformatting a scalar is the characters back again, so the parser is
        // never worth reaching for one.
        for scalar in ["22.38", "true", "null", "\"quoted\""] {
            assert_eq!(indented_json(scalar), None);
        }
        // Shaped like a document without being one -- a truncated value, or
        // prose that opens with a brace. Not a document, so `None`, and `fields`
        // keeps the original text.
        for other in ["{not json at all", "[1, 2", "an ordinary sentence", ""] {
            assert_eq!(indented_json(other), None);
        }
    }

    #[test]
    fn a_field_is_json_only_when_it_parsed_as_a_document() {
        let grid = grid_of(&[Some(r#"{"a":1}"#), Some("[not json")]);
        assert!(grid.fields(0)[0].json);
        assert!(!grid.fields(1)[0].json);
        assert_eq!(grid.fields(1)[0].value.as_deref(), Some("[not json"));
    }

    #[test]
    fn a_clipped_document_ends_after_a_complete_line() {
        let document = format!(
            "[{}]",
            (0..2_000)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let grid = grid_of(&[Some(&document)]);
        let shown = grid.fields(0).remove(0).value.unwrap();

        assert!(shown.len() < document.len());
        assert!(shown.ends_with(",\n…"), "{}", &shown[shown.len() - 20..]);
    }

    #[test]
    fn the_inspector_shows_more_of_a_value_than_the_column_does() {
        let value = "x".repeat(FIELD_DISPLAY_LIMIT * 2);
        let grid = grid_of(&[Some(&value)]);
        let field = grid.fields(0).remove(0);
        let shown = field.value.unwrap();

        assert!(shown.chars().count() > CELL_DISPLAY_LIMIT);
        assert_eq!(shown.chars().count(), FIELD_DISPLAY_LIMIT + 1);
    }

    #[test]
    fn group_separators_take_room_in_the_grid_but_copy_and_edit_as_one_byte() {
        let raw = "é<GS>\x1d\x1d2110";
        let mut grid = grid_of(&[Some(raw)]);
        grid.click_cell(0, 0, false, false);
        assert_eq!(grid.copy().unwrap().text().as_deref(), Some(raw));
        let csv = grid.rows_as(FixedCopy::Csv).unwrap().text().unwrap();
        assert!(csv.contains(raw));
        assert_eq!(grid.edit_seed(0, 0), raw);
        assert_eq!(grid.fields(0)[0].value.as_deref(), Some(raw));
        assert_eq!(grid.widest[0], "é<GS><GS><GS>2110".chars().count());
    }

    #[test]
    fn a_short_value_is_left_alone() {
        assert_eq!(clip("SELECT"), "SELECT");
    }

    #[test]
    fn a_value_with_line_breaks_paints_as_one_line_from_its_start() {
        assert_eq!(
            clip("create table t (\n    id int,\r\n\n    note text\n)"),
            "create table t ( id int, note text )"
        );
        // Only what is painted: the grid still holds what the server sent.
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![Default::default()],
                rows: rows(vec![vec![Some("a\nb".to_string())]]),
                ..Default::default()
            },
            Mode::ReadWrite,
        );
        assert_eq!(grid.result.rows[0].get(0), Some("a\nb"));
    }

    #[test]
    fn clipping_never_splits_a_multibyte_character() {
        // Byte-slicing this at CELL_DISPLAY_LIMIT would panic mid-codepoint.
        let value = "🌍".repeat(CELL_DISPLAY_LIMIT * 2);
        let clipped = clip(&value);

        assert_eq!(clipped.chars().count(), CELL_DISPLAY_LIMIT + 1);
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().take(CELL_DISPLAY_LIMIT).all(|c| c == '🌍'));
    }

    #[test]
    fn streamed_flattening_paints_what_flattening_the_whole_value_did() {
        fn whole(value: &str) -> String {
            let flattened = value
                .split(['\n', '\r'])
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            clip_to(&flattened, CELL_DISPLAY_LIMIT)
        }
        let long = "é".repeat(CELL_DISPLAY_LIMIT);
        let inputs = [
            "a\nb".to_string(),
            "\n\n  lead \t  inner  \r\n\r\n\n trail  \n".to_string(),
            "\r\n".to_string(),
            " \n \n ".to_string(),
            format!("é\n{long}"),
            format!("{}\n{}", "x".repeat(150), "y".repeat(149)),
            format!("{}\n{}", "x".repeat(150), "y".repeat(150)),
            format!("{}\n{}", "x".repeat(150), "y".repeat(151)),
            format!("x\n{}  {}", "y".repeat(297), "z".repeat(10)),
            format!("x\n{}", " ".repeat(CELL_DISPLAY_LIMIT * 2)),
        ];
        for input in &inputs {
            assert_eq!(clip(input), whole(input), "{input:?}");
        }

        // No break inside the part that shows: the cell is the value's start,
        // whatever lies past it.
        let huge = format!("{}\nend", "g".repeat(4_000_000));
        assert_eq!(clip(&huge), clip_to(&huge, CELL_DISPLAY_LIMIT));
    }

    #[test]
    fn a_copy_takes_the_whole_value_the_column_could_not_show() {
        let value = "x".repeat(CELL_DISPLAY_LIMIT * 3);
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a")],
                rows: rows(vec![vec![Some(value.clone())], vec![None]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        assert_eq!(grid.cell(0, 0), Some(value.as_str()));
        assert_ne!(grid.shown(0, 0).as_deref(), Some(value.as_str()));
        // A NULL is an absent value, not the string the cell paints for one.
        assert_eq!(grid.cell(1, 0), None);
        assert_eq!(grid.cell(9, 9), None);
    }

    #[test]
    fn a_short_row_reads_as_absent_rather_than_panicking() {
        // A ragged result set must not be able to abort the render pass.
        let grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("a"), column("b")],
                rows: rows(vec![vec![Some("only one cell".into())]]),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        assert_eq!(grid.shown(0, 0).as_deref(), Some("only one cell"));
        assert!(
            grid.shown(0, 1).is_none(),
            "row should be short, not padded"
        );
        assert!(grid.shown(9, 9).is_none());
    }

    #[test]
    fn repeated_sorts_remap_rows_and_keep_a_streamed_suffix_on_restore() {
        let mut grid = grid_of(&[Some("c"), Some("a"), Some("b")]);
        grid.marked.insert(0);
        grid.sort_in_memory(vec![(0, true)]);
        assert_eq!(grid.fetched, [1, 2, 0]);
        assert!(grid.marked.contains(&2));
        grid.sort_in_memory(vec![(0, false)]);
        assert_eq!(grid.fetched, [0, 2, 1]);
        assert!(grid.marked.contains(&0));
        grid.append_rows(rows(vec![vec![Some("d".into())]]));
        grid.marked.insert(3);
        grid.sort_in_memory(Vec::new());
        assert_eq!(
            column_values(&grid, 0),
            [Some("c"), Some("a"), Some("b"), Some("d")]
        );
        assert!(grid.fetched.is_empty());
        assert!(grid.marked.contains(&0));
        assert!(grid.marked.contains(&3));
    }

    #[test]
    fn an_in_memory_sort_carries_pending_edits_with_their_rows() {
        // The edit is what the user typed against id 7's row. Left at index
        // 0 it would be applied to id 8, which the sort put there.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, value("changed")));

        grid.sort_in_memory(vec![(0, false)]);

        assert_eq!(grid.cell(0, 0), Some("8"));
        assert_eq!(
            grid.pending_at(1, 1).map(|edit| edit.value.clone()),
            Some(value("changed"))
        );
        assert!(grid.pending_at(0, 1).is_none());
        let updates = grid.pending_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].keys, vec![("id".to_string(), "7".to_string())]);
    }

    #[test]
    fn clicking_the_last_key_away_puts_the_rows_back_in_the_order_they_came() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![typed("n", "int4"), typed("tag", "text")],
                rows: rows(
                    [("2", "x"), ("3", "y"), ("1", "x")]
                        .iter()
                        .map(|(n, tag)| vec![Some(n.to_string()), Some(tag.to_string())])
                        .collect(),
                ),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        grid.sort_in_memory(vec![(1, true)]);
        // The two `x` rows tie, and keep the server's order between them.
        assert_eq!(column_values(&grid, 0), [Some("2"), Some("1"), Some("3")]);
        grid.sort_in_memory(vec![(1, true), (0, false)]);
        grid.sort_in_memory(Vec::new());
        assert_eq!(column_values(&grid, 0), [Some("2"), Some("3"), Some("1")]);
    }

    /// One column's cells, top to bottom.
    fn column_values(grid: &ResultGrid, col: usize) -> Vec<Option<&str>> {
        (0..grid.result.rows.len())
            .map(|row| grid.cell(row, col))
            .collect()
    }

    #[test]
    fn an_in_memory_sort_moves_each_cells_type_with_its_row() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![DbColumn {
                    name: "v".into(),
                    data_type: Some("mixed".into()),
                }],
                rows: rows(vec![vec![None], vec![Some("1".into())]]),
                cell_types: vec![vec![db::MISSING], vec!["int"]],
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );

        grid.sort_in_memory(vec![(0, true)]);

        assert_eq!(grid.cell(0, 0), Some("1"));
        assert!(!grid.missing(0, 0));
        assert!(grid.missing(1, 0));
    }

    #[test]
    fn an_in_memory_sort_drops_the_ring_and_the_selection_and_lights_every_header() {
        // Each names a position, and a different row is there now -- the same
        // reason a sort the server runs drops them by replacing the grid.
        let mut grid = four_row_grid();
        grid.set_active(2, 0);
        grid.click_row(1, false, false);
        grid.editing = Some(Editing {
            row: 2,
            col: 0,
            input: None,
        });

        grid.sort_in_memory(vec![(0, false)]);

        assert_eq!(grid.active, None);
        assert!(grid.editing.is_none());
        assert!(grid.selected_row_indices().is_empty());
        assert_eq!(grid.sort, vec![(0, false)]);
        assert!(grid.sortable);
        assert_eq!(grid.cell(0, 0), Some("3"));
    }

    #[test]
    fn an_in_memory_sort_moves_a_refused_rows_mark_and_the_row_the_ring_left_with_the_row() {
        // Both name a row by its index, so each follows the row through the
        // permutation as its staged edits do.
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(
                    (0..4)
                        .map(|row| vec![Some(row.to_string()), Some("n".into())])
                        .collect(),
                ),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert!(grid.set_pending(0, 1, NewValue::Value("x".into())));
        grid.set_send_failure(0, "refused".into());
        grid.left_row = Some(0);

        grid.sort_in_memory(vec![(0, false)]);

        assert_eq!(grid.cell(3, 0), Some("0"), "row 0 is now last");
        assert!(grid.row_has_pending(3));
        assert_eq!(grid.send_failure(), Some((3, "refused")));
        assert_eq!(grid.take_left_row(), Some(3));
        grid.discard_row(3);
        assert_eq!(grid.send_failure(), None, "the mark went with its row");
    }

    #[test]
    fn a_snapshot_of_rows_sorted_in_memory_keeps_the_order_on_screen() {
        let mut grid = four_row_grid();
        grid.sort_in_memory(vec![(0, false)]);

        let restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);

        assert_eq!(restored.result.rows, grid.result.rows);
        assert_eq!(restored.cell(0, 0), Some("3"));
        assert_eq!(restored.sort, vec![(0, false)]);
    }

    #[test]
    fn re_sorting_restored_rows_keeps_the_active_cell() {
        let mut grid = four_row_grid();
        grid.sort_in_memory(vec![(0, false)]);
        grid.set_active(2, 0);

        let mut restored = ResultGrid::restored(&grid.stored(), Mode::ReadWrite);
        assert_eq!(restored.active(), Some((2, 0)));
        restored.sort_restored_in_memory(vec![(0, false)]);

        assert_eq!(restored.active(), Some((2, 0)));
        assert_eq!(restored.result.rows, grid.result.rows);
    }

    #[test]
    fn a_copy_past_the_limit_carries_its_columns_but_not_its_rows() {
        let columns = vec![db::Column {
            name: "v".into(),
            ..Default::default()
        }];
        let rows = vec![db::Row::new(vec![Some("x".to_string())]).unwrap()];
        let metadata = |item: ClipboardItem| {
            item.entries().iter().find_map(|entry| match entry {
                gpui::ClipboardEntry::String(string) => string.metadata.clone(),
                _ => None,
            })
        };

        let small = metadata(copied_row_slice(
            "v\nx\n".into(),
            true,
            &columns,
            &rows,
            &[],
        ));
        assert_eq!(
            small.as_deref(),
            Some(r#"{"dbdelve":2,"columns":[{"name":"v","type":null}],"rows":[{"v":"x"}]}"#)
        );

        let large = "x".repeat(COPIED_ROWS_TEXT_LIMIT + 1);
        assert_eq!(
            metadata(copied_row_slice(large.clone(), true, &columns, &rows, &[])).as_deref(),
            Some(r#"{"dbdelve":2,"columns":[{"name":"v","type":null}]}"#)
        );
        assert_eq!(
            metadata(copied_row_slice(large, false, &columns, &rows, &[])).as_deref(),
            Some(r#"{"dbdelve":2,"columns":[{"name":"v","type":null}],"header":false}"#)
        );
    }

    #[test]
    fn an_added_row_sits_after_the_fetched_rows_and_stays_last_through_a_memory_sort() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![
                    vec![Some("1".into()), Some("b".into())],
                    vec![Some("2".into()), Some("c".into())],
                    vec![Some("3".into()), Some("a".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "notes".into(),
                    columns: vec![Some("id".into()), Some("note".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert_eq!(grid.add_row(), Some(3));
        assert!(grid.set_pending(3, 1, NewValue::Value("zz".into())));

        grid.sort_in_memory(vec![(1, false)]);

        assert_eq!(
            grid.cell(0, 1),
            Some("c"),
            "the fetched rows were reordered"
        );
        assert_eq!(grid.cell(2, 1), Some("a"));
        assert_eq!(grid.fetched_rows() + grid.added_count(), 4);
        assert_eq!(grid.cell(3, 1), None, "never a fetched value");
        assert_eq!(
            grid.pending_value(3, 1),
            Some(&NewValue::Value("zz".into())),
            "the added row is still last, with its cell"
        );

        // Rows 0 and 3 selected: the added one is no row of the result, so
        // neither the copy nor the label counts it.
        grid.click_row(0, false, false);
        grid.click_row(3, false, true);
        assert_eq!(grid.selected_row_indices(), vec![0]);
        let copied = grid
            .rows_of(&grid.selected_row_indices())
            .expect("a fetched row is selected");
        assert_eq!(copied.rows.len(), 1);

        grid.click_row(3, false, false);
        assert!(grid.selected_row_indices().is_empty());
        assert!(grid.copy().is_none(), "an added row alone copies nothing");
    }

    #[test]
    fn the_gutter_is_wide_enough_for_an_added_rows_number() {
        let mut grid = editable_grid();
        let narrow = grid.gutter_width();
        for _ in 0..8 {
            assert!(grid.add_row().is_some());
        }
        // Ten rows in all: the last number has a digit more than nine did.
        assert_eq!(grid.fetched_rows() + grid.added_count(), 10);
        assert!(grid.gutter_width() > narrow);
    }

    #[test]
    fn an_added_row_reads_out_its_fields_with_what_is_typed() {
        let mut grid = editable_grid();
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.set_pending(2, 1, NewValue::Value("third".into())));
        let fields = grid.fields(2);
        assert_eq!(
            fields.len(),
            grid.result.columns.len(),
            "the inspector has a field per column"
        );
        assert_eq!(fields[0].value, None);
        assert_eq!(fields[1].value.as_deref(), Some("third"));
        assert!(grid.fields(3).is_empty());
    }

    #[test]
    fn an_added_row_writes_only_the_cells_it_touches() {
        let mut grid = editable_grid();
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.set_pending(2, 1, NewValue::Value("third".into())));
        // Default is the server's own, so it is no more a value than leaving
        // the cell alone.
        assert!(grid.set_pending(2, 0, NewValue::Default));

        let inserts = grid.draft_inserts().expect("the row holds a touched cell");
        assert_eq!(inserts.len(), 1);
        assert_eq!(
            (inserts[0].schema.as_str(), inserts[0].table.as_str()),
            ("public", "measurements")
        );
        assert_eq!(
            inserts[0].columns,
            [("body".to_string(), Some("third".to_string()))]
        );

        assert!(grid.set_pending(2, 0, NewValue::Null));
        let inserts = grid.draft_inserts().expect("the row holds touched cells");
        assert_eq!(
            inserts[0].columns,
            [
                ("id".to_string(), None),
                ("body".to_string(), Some("third".to_string()))
            ],
            "column order, NULL as None"
        );

        assert_eq!(
            grid.pending_value(2, 1),
            Some(&NewValue::Value("third".into()))
        );
        assert_eq!(grid.cell(2, 1), None, "never a fetched value");
        assert_eq!(grid.fetched_rows(), 2);
        assert_eq!(grid.added_count(), 1);
        assert!(grid.pending_updates().is_empty(), "no fetched row changed");
    }

    #[test]
    fn a_key_column_takes_a_value_on_an_added_row_and_a_generated_column_does_not() {
        let mut grid = editable_grid();
        assert!(!grid.editable(0, 0), "a fetched row's key stays fixed");
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.editable(2, 0), "the user types an added row's key");
        assert!(
            !grid.editable(2, 2),
            "a computed column names no real column"
        );

        grid.mark_generated(&["id".to_string()]);
        assert!(!grid.editable(2, 0));
        assert!(!grid.set_pending(2, 0, NewValue::Value("9".into())));
        assert!(grid.editable(2, 1));
        assert!(grid.set_pending(2, 1, NewValue::Value("third".into())));

        grid.set_mode(Mode::ReadOnly);
        assert!(!grid.set_pending(2, 1, NewValue::Value("fourth".into())));
        assert_eq!(grid.add_row(), None, "a Read-only grid adds nothing");
        assert_eq!(grid.added_count(), 1);
    }

    /// `commit_text` with the seed the cell's input would have opened with now.
    fn commit_unseeded(grid: &mut ResultGrid, row: usize, col: usize, text: &str) -> bool {
        let seed = grid.edit_seed(row, col).into_owned();
        grid.commit_text(row, col, text.into(), &seed)
    }
    #[test]
    fn closing_an_untouched_added_cell_without_typing_does_not_touch_it() {
        let mut grid = editable_grid();
        grid.add_row();
        assert!(grid.begin_edit(2, 1));
        // The input seeds empty and closes empty: that is not a value, so the
        // column stays out of the INSERT and the server's default applies.
        assert!(commit_unseeded(&mut grid, 2, 1, ""));
        assert_eq!(grid.pending_value(2, 1), None);
        assert_eq!(grid.draft_inserts().err(), Some(2));

        // Set Value to Empty is the one way to write the empty string.
        assert!(grid.stage(2, 1, NewValue::Value("".into())));
        assert_eq!(grid.pending_value(2, 1), Some(&NewValue::Value("".into())));
        let inserts = grid.draft_inserts().expect("the cell is now touched");
        assert_eq!(
            inserts[0].columns,
            [("body".to_string(), Some(String::new()))]
        );

        // Reopened and closed unchanged, a staged NULL stays one.
        assert!(grid.set_pending(2, 1, NewValue::Null));
        assert!(grid.begin_edit(2, 1));
        assert!(commit_unseeded(&mut grid, 2, 1, ""));
        assert_eq!(grid.pending_value(2, 1), Some(&NewValue::Null));
    }

    #[test]
    fn an_input_closed_as_it_opened_records_nothing_on_a_fetched_row_and_asks_no_mode() {
        let mut grid = grid_with_a_null();
        assert!(grid.begin_edit(0, 1));
        assert!(commit_unseeded(&mut grid, 0, 1, ""));
        assert_eq!(grid.pending_value(0, 1), None, "a NULL stays a NULL");

        assert!(grid.set_pending(0, 1, NewValue::Default));
        assert!(grid.begin_edit(0, 1));
        assert!(commit_unseeded(&mut grid, 0, 1, ""));
        assert_eq!(grid.pending_value(0, 1), Some(&NewValue::Default));

        // `set_pending` takes nulling a fetched NULL for no edit, so the staged
        // NULL it has to be kept over sits on a cell with a value.
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, NewValue::Null));
        assert!(grid.begin_edit(0, 1));
        assert!(commit_unseeded(&mut grid, 0, 1, ""));
        assert_eq!(grid.pending_value(0, 1), Some(&NewValue::Null));

        let mut grid = grid_with_a_null();
        grid.set_mode(Mode::ReadOnly);
        assert!(
            commit_unseeded(&mut grid, 0, 1, ""),
            "nothing was typed, so no mode is asked for"
        );
        assert_eq!(grid.pending_count(), 0);
        assert!(
            !commit_unseeded(&mut grid, 0, 1, "x"),
            "typed text still meets the mode"
        );
    }

    #[test]
    fn an_added_row_with_no_touched_cell_blocks_the_draft() {
        let mut grid = editable_grid();
        assert_eq!(grid.add_row(), Some(2));
        assert_eq!(grid.add_row(), Some(3));
        assert!(grid.set_pending(3, 1, NewValue::Value("fourth".into())));
        assert_eq!(
            grid.draft_inserts().err(),
            Some(2),
            "the first added row's display index"
        );
        assert!(grid.set_pending(2, 1, NewValue::Value("third".into())));
        assert_eq!(
            grid.draft_inserts().expect("both rows are touched").len(),
            2
        );
    }

    #[test]
    fn a_by_default_identity_takes_a_value_on_an_added_row() {
        let definition = |name: &str, default: &str| db::ColumnDefinition {
            choices: Vec::new(),
            name: name.into(),
            data_type: "int4".into(),
            nullable: false,
            default: Some(default.into()),
            comment: None,
        };
        let generated = |engine: db::Engine, columns: &[db::ColumnDefinition]| -> Vec<String> {
            columns
                .iter()
                .filter(|column| engine.generates(column))
                .map(|column| column.name.clone())
                .collect()
        };
        let postgres = generated(
            db::Engine::Postgres,
            &[
                definition("id", "GENERATED BY DEFAULT AS IDENTITY"),
                definition("total", "GENERATED ALWAYS AS (a + 1) STORED"),
            ],
        );
        assert_eq!(postgres, ["total"]);

        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("total")],
                rows: rows(vec![vec![Some("7".into()), Some("8".into())]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("total".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Postgres);
        grid.mark_generated(&postgres);
        assert_eq!(grid.add_row(), Some(1));
        assert!(grid.editable(1, 0), "BY DEFAULT takes a value");
        assert!(!grid.editable(1, 1), "GENERATED ALWAYS does not");

        let mysql = generated(
            db::Engine::MySql,
            &[
                definition("id", "AUTO_INCREMENT"),
                definition("body", "'none'"),
            ],
        );
        assert_eq!(mysql, ["id"]);
    }

    #[test]
    fn the_draft_order_names_each_statement_of_the_batch_in_turn() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![
                    vec![Some("7".into()), Some("first".into())],
                    vec![Some("8".into()), Some("second".into())],
                    vec![Some("9".into()), Some("third".into())],
                    vec![Some("10".into()), None],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("body".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        // Staged in an order that is not the grid's.
        assert!(grid.toggle_marks(&[3]));
        assert!(grid.toggle_marks(&[1]));
        assert!(grid.set_pending(2, 1, NewValue::Value("edited".into())));
        assert!(grid.set_pending(0, 1, NewValue::Value("also".into())));
        assert_eq!(grid.add_row(), Some(4));
        assert!(grid.set_pending(4, 1, NewValue::Value("new".into())));

        let order = grid.draft_order();
        let id = |row: usize| ["7", "8", "9", "10"][row];
        let deletes: Vec<_> = grid
            .draft_deletes()
            .iter()
            .map(|delete| delete.keys[0].1.clone())
            .collect();
        let updates: Vec<_> = grid
            .pending_updates()
            .iter()
            .map(|update| update.keys[0].1.clone())
            .collect();
        let marked: Vec<usize> = order
            .iter()
            .filter_map(|row| match row {
                DraftRow::Marked(row) => Some(*row),
                _ => None,
            })
            .collect();
        let updated: Vec<usize> = order
            .iter()
            .filter_map(|row| match row {
                DraftRow::Updated(row) => Some(*row),
                _ => None,
            })
            .collect();
        assert_eq!(
            marked.iter().map(|&row| id(row)).collect::<Vec<_>>(),
            deletes,
            "each mark is the row its DELETE names"
        );
        assert_eq!(
            updated.iter().map(|&row| id(row)).collect::<Vec<_>>(),
            updates,
            "each edited row is the row its UPDATE names"
        );
        assert_eq!(updated, [2, 0], "in the order the rows were first edited");
        assert_eq!(marked.len(), 2);
        let mut sequence = order.iter();
        for row in &marked {
            assert_eq!(sequence.next(), Some(&DraftRow::Marked(*row)));
        }
        for row in &updated {
            assert_eq!(sequence.next(), Some(&DraftRow::Updated(*row)));
        }
        assert_eq!(sequence.next(), Some(&DraftRow::Added(0)));
        assert_eq!(sequence.next(), None);
        assert_eq!(
            order.len(),
            deletes.len() + updates.len() + grid.draft_inserts().unwrap().len()
        );

        assert_eq!(grid.row_label(0).as_deref(), Some("id = 7"));
        assert_eq!(grid.row_label(4), None, "an added row has no key");
    }

    #[test]
    fn a_fetched_row_is_copied_by_real_column_name_and_a_row_is_named_by_its_key() {
        let grid = editable_grid();
        let cells = grid.fetched_cells(1);
        assert_eq!(
            cells
                .iter()
                .map(|cell| (cell.column.as_str(), cell.text.as_deref()))
                .collect::<Vec<_>>(),
            [("id", Some("8")), ("body", Some("second"))],
            "the computed column is not in it, the alias is the real name"
        );
        assert!(grid.fetched_cells(9).iter().all(|cell| cell.text.is_none()));

        let mut keyless = ResultGrid::new(
            QueryResult {
                columns: vec![column("a"), column("b"), column("c"), column("d")],
                rows: rows(vec![vec![
                    Some("1".into()),
                    None,
                    Some("3".into()),
                    Some("4".into()),
                ]]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "t".into(),
                    columns: vec![
                        Some("a".into()),
                        Some("b".into()),
                        Some("c".into()),
                        Some("d".into()),
                    ],
                    keys: vec![0, 1, 2, 3],
                    row_match: db::RowMatch::EveryColumn { fixed: Vec::new() },
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert_eq!(
            keyless.row_label(0).as_deref(),
            Some("a = 1, b IS NULL, c = 3, \u{2026}"),
            "at most three terms, then an ellipsis"
        );
        Arc::make_mut(&mut keyless.result)
            .edit
            .as_mut()
            .unwrap()
            .keys = vec![1];
        assert_eq!(keyless.row_label(0).as_deref(), Some("b IS NULL"));
    }

    #[test]
    fn the_draft_count_counts_cells_added_rows_and_marks() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(0, 1, NewValue::Value("edited".into())));
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.toggle_marks(&[1]));

        assert_eq!(grid.pending_count(), 3);
        assert_eq!(grid.marked_count(), 1);
        assert_eq!(grid.added_count(), 1);
        assert!(grid.has_pending());
        assert!(grid.holds_rows());

        grid.discard_pending();
        assert_eq!(grid.pending_count(), 0);
        assert_eq!(grid.marked_count(), 0);
        assert_eq!(grid.added_count(), 0);
        assert!(!grid.has_pending());
        assert!(!grid.holds_rows());

        // A mark alone is a draft, and says changes rather than edits.
        assert!(grid.toggle_marks(&[0]));
        assert!(grid.has_pending() && grid.holds_rows());
    }

    #[test]
    fn marking_a_row_clears_its_edits_and_unmarking_does_not_restore_them() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(1, 1, NewValue::Value("changed".into())));
        assert!(grid.set_pending(0, 1, NewValue::Value("kept".into())));

        assert!(grid.toggle_marks(&[1]));
        assert!(grid.is_marked(1));
        assert_eq!(grid.pending_value(1, 1), None);
        assert_eq!(
            grid.pending_value(0, 1),
            Some(&NewValue::Value("kept".into())),
            "another row's edit stays"
        );
        let updates = grid.pending_updates();
        assert_eq!(updates.len(), 1, "only the unmarked row is updated");
        assert_eq!(updates[0].keys, [("id".to_string(), "7".to_string())]);

        let deletes = grid.draft_deletes();
        assert_eq!(deletes.len(), 1);
        assert_eq!(
            (deletes[0].schema.as_str(), deletes[0].table.as_str()),
            ("public", "measurements")
        );
        assert_eq!(deletes[0].keys, [("id".to_string(), "8".to_string())]);

        assert!(grid.toggle_marks(&[1]));
        assert!(!grid.is_marked(1));
        assert_eq!(grid.pending_value(1, 1), None, "the cleared edit is gone");
        assert!(grid.draft_deletes().is_empty());
    }

    #[test]
    fn marks_follow_their_rows_through_a_memory_sort() {
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![
                    vec![Some("8".into()), Some("a".into())],
                    vec![Some("7".into()), Some("b".into())],
                    vec![Some("9".into()), Some("c".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("note".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert!(grid.toggle_marks(&[0]));

        grid.sort_in_memory(vec![(0, false)]);

        assert_eq!(
            grid.cell(1, 0),
            Some("8"),
            "the marked row moved to the middle"
        );
        assert!(grid.is_marked(1) && !grid.is_marked(0) && !grid.is_marked(2));
        let deletes = grid.draft_deletes();
        assert_eq!(deletes.len(), 1);
        assert_eq!(deletes[0].keys, [("id".to_string(), "8".to_string())]);

        grid.sort_in_memory(vec![(0, true)]);
        assert_eq!(grid.cell(1, 0), Some("8"));
        grid.sort_in_memory(vec![(1, false)]);
        assert_eq!(grid.cell(2, 1), Some("a"), "the marked row is last by note");
        assert!(grid.is_marked(2) && !grid.is_marked(0) && !grid.is_marked(1));
        assert_eq!(
            grid.draft_deletes()[0].keys,
            [("id".to_string(), "8".to_string())]
        );
    }

    #[test]
    fn marking_an_added_row_removes_it() {
        let mut grid = editable_grid();
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.set_pending(2, 1, NewValue::Value("third".into())));
        assert_eq!(grid.add_row(), Some(3));
        assert!(grid.set_pending(3, 1, NewValue::Value("fourth".into())));

        assert!(grid.toggle_marks(&[2]));

        assert_eq!(grid.added_count(), 1);
        assert_eq!(
            grid.marked_count(),
            0,
            "an added row is removed, not marked"
        );
        assert_eq!(
            grid.pending_value(2, 1),
            Some(&NewValue::Value("fourth".into())),
            "the other added row moved up into the place"
        );
        assert_eq!(grid.pending_value(3, 1), None);
        assert!(grid.active().is_none_or(|(row, _)| row < 3));

        assert!(grid.toggle_marks(&[2]));
        assert_eq!(grid.added_count(), 0);
        assert!(!grid.has_pending());
        assert_eq!(grid.active().map(|(row, _)| row), Some(1));

        // The table's own selection can still name the row that went, and a
        // step down from it lands on nothing.
        grid.select_row(2);
        assert_eq!(grid.active().map(|(row, _)| row), Some(1));
        assert!(grid.selected_draft_rows().iter().all(|&row| row < 2));
    }

    #[test]
    fn the_draft_by_row_is_each_rows_pending_cells() {
        let mut grid = editable_grid();
        assert!(grid.set_pending(1, 1, NewValue::Value("b".into())));
        assert!(grid.set_pending(0, 1, NewValue::Value("a".into())));
        assert_eq!(grid.add_row(), Some(2));
        assert!(grid.set_pending(2, 1, NewValue::Value("added".into())));
        let expected: Vec<_> = (0..grid.result.rows.len())
            .map(|row| (row, grid.pending_cells(row)))
            .filter(|(_, cells)| !cells.is_empty())
            .collect();
        assert_eq!(grid.pending_by_row(), expected);
    }

    #[test]
    fn a_refused_value_leaves_the_rows_failure_mark() {
        let mut grid = editable_grid();
        grid.set_send_failure(0, "refused".into());
        grid.mode = Mode::ReadOnly;
        assert!(!grid.set_pending(0, 1, NewValue::Value("late".into())));
        assert_eq!(grid.send_failure(), Some((0, "refused")));

        grid.mode = Mode::ReadWrite;
        assert!(grid.set_pending(0, 1, NewValue::Value("late".into())));
        assert_eq!(grid.send_failure(), None);
    }

    #[test]
    fn a_marked_row_refuses_staging() {
        let mut grid = editable_grid();
        assert!(grid.toggle_marks(&[1]));

        assert!(!grid.editable(1, 1));
        assert!(!grid.begin_edit(1, 1));
        assert!(!grid.set_pending(1, 1, NewValue::Value("late".into())));
        assert!(!grid.stage(1, 1, NewValue::Null));
        assert_eq!(grid.pending_value(1, 1), None);
        assert!(!grid.row_editable(1));
        assert!(grid.editable(0, 1), "another row is still editable");
        assert!(grid.begin_edit(0, 1));
    }

    #[test]
    fn a_mixed_selection_marks_every_unmarked_row_and_a_marked_selection_unmarks() {
        let mut grid = editable_grid();
        assert!(grid.toggle_marks(&[0]));

        assert!(grid.toggle_marks(&[0, 1]));
        assert!(grid.is_marked(0) && grid.is_marked(1), "a mixed one marks");
        assert!(grid.toggle_marks(&[0, 1]));
        assert!(
            !grid.is_marked(0) && !grid.is_marked(1),
            "a marked one unmarks"
        );
        assert_eq!(grid.marked_count(), 0);

        // A row with no key to name it refuses the whole selection.
        let mut grid = ResultGrid::new(
            QueryResult {
                columns: vec![column("id"), column("note")],
                rows: rows(vec![
                    vec![Some("7".into()), Some("a".into())],
                    vec![None, Some("b".into())],
                ]),
                edit: Some(EditTarget {
                    schema: "public".into(),
                    table: "measurements".into(),
                    columns: vec![Some("id".into()), Some("note".into())],
                    keys: vec![0],
                    ..Default::default()
                }),
                ..QueryResult::default()
            },
            Mode::ReadWrite,
        );
        assert!(!grid.toggle_marks(&[0, 1]));
        assert_eq!(
            grid.marked_count(),
            0,
            "the nameable row was not marked either"
        );
        assert!(grid.toggle_marks(&[0]));

        grid.set_mode(Mode::ReadOnly);
        assert!(!grid.toggle_marks(&[0]), "below Read-write nothing toggles");
        assert!(grid.is_marked(0));
        assert!(!grid.toggle_marks(&[]), "nothing picked changes nothing");
    }

    /// A document's fields that cannot be written (an operator-like or dotted
    /// name, the empty name) are still part of it, and the re-read holds them:
    /// left out of the fetched cells, the document would never compare whole.
    /// A SQL result's column that is not the target's stays out.
    #[test]
    fn a_documents_fetched_cells_hold_the_fields_it_cannot_write() {
        let result = |engine_columns: Vec<Option<String>>| QueryResult {
            columns: vec![
                typed("_id", "int"),
                typed("$set", "string"),
                typed("a.b", "string"),
            ],
            rows: rows(vec![vec![
                Some("1".into()),
                Some("x".into()),
                Some("y".into()),
            ]]),
            cell_types: vec![vec!["int", "string", "string"]],
            edit: Some(EditTarget {
                schema: "dbdelve_dev".into(),
                table: "accounts".into(),
                columns: engine_columns,
                keys: vec![0],
                ..Default::default()
            }),
            ..QueryResult::default()
        };
        let names = |grid: &ResultGrid| -> Vec<String> {
            grid.fetched_cells(0)
                .into_iter()
                .map(|cell| cell.column)
                .collect()
        };
        let document = ResultGrid::new(
            result(vec![Some("_id".into()), None, None]),
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::MongoDb);
        assert_eq!(names(&document), ["_id", "$set", "a.b"]);
        let table = ResultGrid::new(
            result(vec![Some("_id".into()), None, None]),
            Mode::ReadWrite,
        )
        .with_engine(db::Engine::Sqlite);
        assert_eq!(names(&table), ["_id"]);
    }
}
