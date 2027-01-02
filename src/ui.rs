//! The shared widget vocabulary: the buttons, icons, chrome and readouts every
//! surface is assembled from.
//!
//! Every item here was a free function at the crate root that took a `Theme` and
//! returned an element. They moved out whole; nothing changed but their
//! visibility. Shared so two panels asking the same kind of question cannot end
//! up looking like two different applications.

use gpui::{
    AnyElement, App, Decorations, Div, FontWeight, HighlightStyle, InteractiveElement, IntoElement,
    Keystroke, MAX_BUTTONS_PER_SIDE, MouseButton, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, WindowButton, WindowButtonLayout, div,
    prelude::FluentBuilder, px,
};
use gpui_component::{
    Disableable, InteractiveElementExt, POPOVER_BLUR, Selectable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    highlighter::{GrammarConfig, HighlightTheme, LanguageRegistry, SyntaxHighlighter},
    input::{Input, InputState, Rope},
    kbd::Kbd,
};

use std::{cell::RefCell, collections::HashMap, ops::Range};

use crate::{
    actions::RefreshConnection,
    db::{Engine, RelationKind, RoutineKind, Syntax, Target},
    explorer::ObjectKind,
    icons::icon,
    keybindings,
    session::ProfileState,
    sql::Mode,
    theme::{self, ConnectionColor, Theme, color::Srgb, layout},
};

/// The icon a sidebar row carries: a grid for a table, layers for one split
/// into partitions, an eye for the kinds that are a saved query over a table, a
/// disk for the one that stores its answer, and a globe for the one that lives
/// on another server entirely.
pub(crate) fn object_icon(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Relation(RelationKind::Table) => icon::TABLE,
        ObjectKind::Relation(RelationKind::PartitionedTable) => icon::PARTITIONED_TABLE,
        ObjectKind::Relation(RelationKind::View) => icon::VIEW,
        ObjectKind::Relation(RelationKind::MaterializedView) => icon::MATERIALIZED_VIEW,
        ObjectKind::Relation(RelationKind::ForeignTable) => icon::FOREIGN_TABLE,
        ObjectKind::Relation(RelationKind::Dictionary) => icon::TABLE,
        ObjectKind::Routine(RoutineKind::Function) => icon::FUNCTION,
        ObjectKind::Routine(RoutineKind::Procedure) => icon::PROCEDURE,
        ObjectKind::Sequence => icon::SEQUENCE,
    }
}

/// `text` with the byte `ranges` a filter matched drawn in the accent, bolder.
pub(crate) fn highlighted(
    text: impl Into<SharedString>,
    ranges: &[Range<usize>],
    t: Theme,
) -> StyledText {
    let style = HighlightStyle {
        color: Some(t.accent.into()),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let text = StyledText::new(text);
    if ranges.is_empty() {
        return text;
    }
    text.with_highlights(ranges.iter().map(|range| (range.clone(), style)))
}

/// What a piece of code is to its grammar, which reads an expression on its
/// own as a broken statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Code {
    Statement,
    Expression,
}

thread_local! {
    // Building one compiles the grammar's highlight query, which is far too
    // slow to pay for every expression on every frame it is drawn.
    static HIGHLIGHTERS: RefCell<HashMap<&'static str, SyntaxHighlighter>> =
        RefCell::default();
}

/// `text` highlighted as the editor would highlight it in `syntax`. An SQL
/// expression is parsed behind a `SELECT `; what the grammar still cannot read
/// is left unstyled, never dropped.
pub(crate) fn code_highlights(
    text: &str,
    syntax: Syntax,
    code: Code,
    theme: &HighlightTheme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let (prefix, suffix) = match (syntax, code) {
        // A bare `{` opens a block, so a document is read as the object it is.
        (Syntax::Mongo, _) => ("(", ")"),
        (Syntax::Sql, Code::Expression) => ("SELECT ", ""),
        _ => ("", ""),
    };
    grammar_highlights(text, syntax.highlighter(), prefix, suffix, theme)
}

fn grammar_highlights(
    text: &str,
    grammar: &'static str,
    prefix: &str,
    suffix: &str,
    theme: &HighlightTheme,
) -> Highlights {
    let wrapped = format!("{prefix}{text}{suffix}");
    HIGHLIGHTERS
        .with_borrow_mut(|highlighters| {
            let highlighter = highlighters
                .entry(grammar)
                .or_insert_with(|| SyntaxHighlighter::new(grammar));
            highlighter.update(None, &Rope::from_str(&wrapped), None);
            highlighter.styles(&(prefix.len()..prefix.len() + text.len()), theme)
        })
        .into_iter()
        .map(|(range, style)| {
            (
                range.start.saturating_sub(prefix.len())..range.end.saturating_sub(prefix.len()),
                style,
            )
        })
        .filter(|(range, _)| !range.is_empty())
        .collect()
}

/// A statement as the editor colours it, one run per line: a single run
/// carrying newlines is one line to the layout.
pub(crate) fn code_lines(text: &str, syntax: Syntax, theme: &HighlightTheme) -> Vec<StyledText> {
    split_highlights(text, &code_highlights(text, syntax, Code::Statement, theme))
        .into_iter()
        .map(|(line, runs)| StyledText::new(line.to_string()).with_highlights(runs))
        .collect()
}

type Highlights = Vec<(Range<usize>, HighlightStyle)>;

/// `highlights` over `text` cut at its line breaks, each run re-based onto
/// its own line, so a comment or string spanning lines keeps its colour on
/// every one.
fn split_highlights<'a>(
    text: &'a str,
    highlights: &[(Range<usize>, HighlightStyle)],
) -> Vec<(&'a str, Highlights)> {
    text.lines()
        .map(|line| {
            let start = line.as_ptr() as usize - text.as_ptr() as usize;
            let end = start + line.len();
            let runs = highlights
                .iter()
                .filter_map(|(range, style)| {
                    let clipped = range.start.max(start)..range.end.min(end);
                    (!clipped.is_empty())
                        .then(|| (clipped.start - start..clipped.end - start, *style))
                })
                .collect();
            (line, runs)
        })
        .collect()
}

/// A statement's text as it is drawn for a human who must read what the
/// server will read: every character that is invisible, blank, drawn as
/// something it is not, or that reorders what is around it is shown as an
/// ASCII `[U+XXXX]` marker (see [`hides_in_text`]). For display only; what
/// runs, and what is compared against it, is always the source text (D-29).
pub(crate) struct Visible {
    pub(crate) display: String,
    /// One entry per replaced character: its bytes in the source and its
    /// marker's bytes in the display, in source order.
    map: Vec<(Range<usize>, Range<usize>)>,
    /// For each entry of `map`, how many bytes longer the display is than the
    /// source once that entry and every one before it are replaced, so a
    /// lookup is a binary search rather than a walk of the whole map.
    grown: Vec<usize>,
}

impl Visible {
    /// `highlights` over the source text, moved onto the display. An end inside
    /// a replaced character lands on its marker's end, so a colour never stops
    /// halfway through a marker.
    pub(crate) fn remap(&self, highlights: &[(Range<usize>, HighlightStyle)]) -> Highlights {
        highlights
            .iter()
            .map(|(range, style)| (self.at(range.start)..self.at(range.end), *style))
            .filter(|(range, _)| !range.is_empty())
            .collect()
    }

    fn at(&self, offset: usize) -> usize {
        // The entries that start before `offset`; only the last of them can
        // hold it, as they are disjoint and in order.
        let before = self
            .map
            .partition_point(|(source, _)| source.start < offset);
        let Some(last) = before.checked_sub(1) else {
            return offset;
        };
        let (source, shown) = &self.map[last];
        if offset < source.end {
            return shown.end;
        }
        offset + self.grown[last]
    }
}

/// The code points beyond the control characters that draw as nothing, as a
/// blank or as something they are not: Unicode 16.0's
/// Default_Ignorable_Code_Point (the tag characters, the variation selectors,
/// the Hangul fillers among them) and general category Cf (format), merged,
/// with U+2800 BRAILLE PATTERN BLANK and the private-use areas (Co), which
/// draw as whatever a font puts there; planes 15 and 16 are taken whole, their
/// last two code points being noncharacters. Sorted and disjoint, for a binary
/// search.
///
/// Unassigned code points (Cn) outside Default_Ignorable are not here: which
/// are unassigned changes with each Unicode version, and the standard library
/// has no table of them. A font draws one it has no glyph for as a box.
const HIDDEN_RANGES: &[(char, char)] = &[
    ('\u{ad}', '\u{ad}'),
    ('\u{34f}', '\u{34f}'),
    ('\u{600}', '\u{605}'),
    ('\u{61c}', '\u{61c}'),
    ('\u{6dd}', '\u{6dd}'),
    ('\u{70f}', '\u{70f}'),
    ('\u{890}', '\u{891}'),
    ('\u{8e2}', '\u{8e2}'),
    ('\u{115f}', '\u{1160}'),
    ('\u{17b4}', '\u{17b5}'),
    ('\u{180b}', '\u{180f}'),
    ('\u{200b}', '\u{200f}'),
    ('\u{202a}', '\u{202e}'),
    ('\u{2060}', '\u{206f}'),
    ('\u{2800}', '\u{2800}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{e000}', '\u{f8ff}'),
    ('\u{fe00}', '\u{fe0f}'),
    ('\u{feff}', '\u{feff}'),
    ('\u{ffa0}', '\u{ffa0}'),
    ('\u{fff0}', '\u{fffb}'),
    ('\u{110bd}', '\u{110bd}'),
    ('\u{110cd}', '\u{110cd}'),
    ('\u{13430}', '\u{1343f}'),
    ('\u{1bca0}', '\u{1bca3}'),
    ('\u{1d173}', '\u{1d17a}'),
    ('\u{e0000}', '\u{e0fff}'),
    ('\u{f0000}', '\u{10ffff}'),
];

/// Characters that read as nothing, read as something they are not, or move
/// what is around them, in a statement the server reads byte for byte. `\n`
/// and `\t` are drawn as themselves; every other control character is not,
/// nor any space but the ASCII one, which the server does not read as a
/// space, nor anything in [`HIDDEN_RANGES`]. An emoji's variation selector is
/// marked with the rest: what is drawn is what the server reads, not what the
/// emoji would look like.
fn hides_in_text(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_control() && c != '\n' && c != '\t';
    }
    c.is_control()
        || c.is_whitespace()
        || HIDDEN_RANGES
            .binary_search_by(|&(low, high)| {
                if high < c {
                    std::cmp::Ordering::Less
                } else if low > c {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
}

pub(crate) fn display_path(path: &std::path::Path) -> String {
    visible(&path.display().to_string())
        .display
        .replace('\n', "\\n")
        .replace('\t', "\\t")
        .replace('\r', "\\r")
}

pub(crate) fn visible(text: &str) -> Visible {
    let mut display = String::with_capacity(text.len());
    let mut map = Vec::new();
    for (start, c) in text.char_indices() {
        if hides_in_text(c) {
            let from = display.len();
            display.push_str(&format!("[U+{:04X}]", c as u32));
            map.push((start..start + c.len_utf8(), from..display.len()));
        } else {
            display.push(c);
        }
    }
    let grown = map
        .iter()
        .scan(
            0,
            |grown, (source, shown): &(Range<usize>, Range<usize>)| {
                *grown += shown.len() - source.len();
                Some(*grown)
            },
        )
        .collect();
    Visible {
        display,
        map,
        grown,
    }
}

/// A statement as the editor colours it, one run per line, with every
/// character [`visible`] marks drawn as its marker in `marker`'s style. The
/// colours come from the source text and are moved onto the display, so a
/// marker cannot change what the grammar made of the statement. Lines break at
/// `\n` only: `str::lines` would drop a carriage return and the empty line
/// after a final newline, which are the things a reader needs to see.
pub(crate) fn code_lines_visible(
    text: &str,
    syntax: Syntax,
    theme: &HighlightTheme,
    marker: HighlightStyle,
) -> Vec<StyledText> {
    visible_lines(text, syntax, theme, marker)
        .into_iter()
        .map(|(line, runs)| StyledText::new(line).with_highlights(runs))
        .collect()
}

fn visible_lines(
    text: &str,
    syntax: Syntax,
    theme: &HighlightTheme,
    marker: HighlightStyle,
) -> Vec<(String, Highlights)> {
    marked_lines(
        text,
        &code_highlights(text, syntax, Code::Statement, theme),
        marker,
    )
}

pub(crate) fn luau_grammar() -> &'static str {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        // The upstream query uses Lua-specific predicates and gives generic
        // identifiers priority over calls in GPUI. Use the editor's token roles.
        let grammar = GrammarConfig::new(
            "luau",
            tree_sitter_luau::LANGUAGE.into(),
            vec![],
            include_str!("ui/luau.scm"),
            "",
            "",
        );
        LanguageRegistry::singleton().register("luau", &grammar);
    });
    "luau"
}

pub(crate) fn dashboard_grammar(mut source: impl Iterator<Item = char>) -> &'static str {
    if source.find(|c| !c.is_whitespace()) == Some('{') {
        "json"
    } else {
        luau_grammar()
    }
}

/// A fenced example can use any bundled grammar, independently of the
/// connected database. Never cache a grammar name supplied by a message.
pub(crate) fn example_lines(
    text: &str,
    grammar: &'static str,
    theme: &HighlightTheme,
    marker: HighlightStyle,
) -> Vec<(String, Highlights)> {
    let styles = if grammar == "text" {
        Vec::new()
    } else {
        grammar_highlights(text, grammar, "", "", theme)
    };
    marked_lines(text, &styles, marker)
}

fn marked_lines(
    text: &str,
    styles: &[(Range<usize>, HighlightStyle)],
    marker: HighlightStyle,
) -> Vec<(String, Highlights)> {
    let seen = visible(text);
    let markers: Vec<Range<usize>> = seen.map.iter().map(|(_, shown)| shown.clone()).collect();
    let runs = with_markers(seen.remap(styles), &markers, marker);
    // The runs are in order and disjoint, so each line starts from the first
    // run not yet behind it: a run that spans a newline stays for the next.
    let mut start = 0;
    let mut first = 0;
    seen.display
        .split('\n')
        .map(|line| {
            let end = start + line.len();
            while runs.get(first).is_some_and(|(range, _)| range.end <= start) {
                first += 1;
            }
            let own = runs[first..]
                .iter()
                .take_while(|(range, _)| range.start < end)
                .filter_map(|(range, style)| {
                    let clipped = range.start.max(start)..range.end.min(end);
                    (!clipped.is_empty())
                        .then(|| (clipped.start - start..clipped.end - start, *style))
                })
                .collect();
            start = end + 1;
            (line.to_string(), own)
        })
        .collect()
}

/// `runs` with every marker cut out of them and drawn in `marker` instead,
/// in order and never overlapping, as a text's highlights must be: a run that
/// spans a marker (a string holding one) is split around it. `markers` are in
/// order and disjoint, as [`visible`] makes them.
fn with_markers(runs: Highlights, markers: &[Range<usize>], marker: HighlightStyle) -> Highlights {
    let mut out = Vec::with_capacity(runs.len() + markers.len() * 2);
    for (range, style) in runs {
        let mut at = range.start;
        let first = markers.partition_point(|shown| shown.end <= range.start);
        for shown in markers[first..]
            .iter()
            .take_while(|shown| shown.start < range.end)
        {
            if at < shown.start {
                out.push((at..shown.start, style));
            }
            at = at.max(shown.end);
        }
        if at < range.end {
            out.push((at..range.end, style));
        }
    }
    out.extend(markers.iter().map(|shown| (shown.clone(), marker)));
    out.sort_by_key(|(range, _)| range.start);
    out
}

/// How big a statement is as the reader sees it: the lines drawn, and its bytes
/// as UTF-8, which is what the server is sent.
pub(crate) fn size_fact(text: &str) -> String {
    let lines = text.split('\n').count();
    let bytes = text.len();
    let key = match (lines, bytes) {
        (1, 1) => "ui.line_byte",
        (1, _) => "ui.line_bytes",
        (_, 1) => "ui.lines_byte",
        _ => "ui.lines_bytes",
    };
    crate::i18n::tf(
        key,
        &[
            ("lines", &group_digits(&lines.to_string())),
            ("bytes", &group_digits(&bytes.to_string())),
        ],
    )
}

/// One column of icons down the sidebar, so every label starts at the same x
/// whether its row is a folder or an object.
pub(crate) fn row_icon(t: Theme, path: &'static str) -> impl IntoElement {
    row_icon_tinted(t, path, kind_color(path))
}

/// The hue an object's or a query's icon always wears, wherever it is drawn:
/// tables and views blue, queries red, functions and structure yellow,
/// procedures orange.
/// Keyed by the icon rather than passed by each caller, so the sidebar, the
/// tabs, the palette and the toggles cannot disagree. The tab strip is the one
/// place it gives way: a tab behind the front one, and every tab of a coloured
/// connection, draws its icon in another ink (`render_tab_strip`).
pub(crate) fn kind_color(path: &str) -> Option<ConnectionColor> {
    match path {
        icon::TABLE | icon::PARTITIONED_TABLE | icon::VIEW | icon::MATERIALIZED_VIEW => {
            Some(ConnectionColor::Blue)
        }
        icon::SCRATCH_QUERY
        | icon::SAVED_QUERY
        | icon::SAVED_QUERY_MONGO
        | icon::SAVED_QUERY_REDIS => Some(ConnectionColor::Red),
        icon::FUNCTION | icon::STRUCTURE => Some(ConnectionColor::Yellow),
        icon::PROCEDURE => Some(ConnectionColor::Orange),
        _ => None,
    }
}

/// `row_icon`, in a connection's own colour. Without one it is `row_icon`
/// exactly, so an uncoloured connection is drawn the way it always was. An
/// engine's logo without one wears its brand; with one, the colour the user
/// chose wins, since it is how they tell production from the rest.
pub(crate) fn row_icon_tinted(
    t: Theme,
    path: &'static str,
    color: Option<ConnectionColor>,
) -> impl IntoElement {
    let brand = || {
        Engine::ALL
            .into_iter()
            .find(|engine| engine.logo() == path)
            .map_or(t.text_faint, |engine| {
                theme::engine_brand(engine, t, &t.logo_planes())
            })
    };
    icon(path)
        .size(px(layout::chrome(layout::ICON_SIZE)))
        .text_color(color.map_or_else(brand, ConnectionColor::swatch))
}

/// A target's logo in its engine's brand hue, at a lightness that stands off
/// every one of `planes`: for a surface whose colour is not the theme's own.
pub(crate) fn engine_logo(t: Theme, target: Target, planes: &[Srgb]) -> impl IntoElement {
    icon(target.logo())
        .size(px(layout::chrome(layout::ICON_SIZE)))
        .text_color(theme::engine_brand(target.engine, t, planes))
}

/// A connection's state, apart from the connection itself, for a list built
/// once and drawn after.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Status {
    Idle,
    Connecting,
    Connected,
    Failed,
}

impl From<&ProfileState> for Status {
    fn from(state: &ProfileState) -> Self {
        match state {
            ProfileState::Idle => Status::Idle,
            ProfileState::Connecting { .. } => Status::Connecting,
            ProfileState::Connected(_) => Status::Connected,
            ProfileState::Failed(_) => Status::Failed,
        }
    }
}

/// A connection's state as one dot, the same in the status bar and the
/// palette: faint idle, muted while connecting, green connected, red failed
/// or lost. Never the connection's own colour: a red one would read as lost,
/// and a gray one as idle.
pub(crate) fn status_dot(t: Theme, status: impl Into<Status>) -> Div {
    let fill = match status.into() {
        Status::Idle => t.text_faint,
        Status::Connecting => t.text_muted,
        Status::Connected => t.success,
        Status::Failed => t.danger,
    };
    dot(fill)
}

/// A state marked beside what it is about, small enough to sit by a label
/// without reading as part of it.
pub(crate) fn dot(fill: Srgb) -> Div {
    div()
        .flex_shrink_0()
        .size(px(layout::SPACE_XS + 2.))
        .rounded_full()
        .bg(fill)
}

/// The way back from a failed or dropped connection, wherever that failure is
/// on screen: beside the status bar's message and under a query's error.
pub(crate) fn reconnect_button(id: &'static str, t: Theme) -> Button {
    button(
        id,
        crate::i18n::t("palette.reconnect"),
        Tone::Quiet,
        Control::Compact,
        t,
    )
    .on_click(|_, window, cx| {
        window.dispatch_action(Box::new(RefreshConnection), cx);
    })
}

/// What this connection is allowed to do, drawn beside its name because "which
/// database am I on" and "what can I do to it" are read in one glance or not at
/// all.
///
/// Drawn as the same tinted pill as the connection switcher beside it, in a
/// hue that climbs with what the mode lets through: green reads, yellow
/// writes, red can do anything.
///
/// A `Button` rather than the plain `Div` this drew as before Task 7: the
/// titlebar hangs a `dropdown_menu` off it, and that trait is bounded on
/// `Selectable`, which `Div` does not implement.
pub(crate) fn mode_pill(t: Theme, mode: Option<Mode>) -> Button {
    let (color, path) = match mode {
        Some(Mode::ReadOnly) => (ConnectionColor::Green, icon::READ_ONLY),
        Some(Mode::ReadWrite) => (ConnectionColor::Yellow, icon::READ_WRITE),
        Some(Mode::Full) => (ConnectionColor::Red, icon::FULL_ACCESS),
        None => (ConnectionColor::Yellow, icon::REFRESH),
    };
    // The look is set on a plain `Div` inside rather than on the `Button`, so
    // the button's own label sizing cannot drift it from the switcher's.
    control("connection-mode", Tone::Quiet, Control::Compact)
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .bg(color.chip(t))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text)
                .font_weight(FontWeight::MEDIUM)
                .child(row_icon_tinted(t, path, Some(color)))
                .child(mode.map_or(crate::i18n::t("ui.retry_mode"), Mode::label))
                .child(row_icon(t, icon::CHEVRON_DOWN)),
        )
}

/// A newer release, quiet at the far end of the titlebar: news, not an alarm.
/// It reads as the update's progress while one is being installed.
pub(crate) fn update_pill(t: Theme, label: String) -> Button {
    control("newer-release", Tone::Quiet, Control::Compact)
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(t.text_muted)
                .child(label)
                .child(row_icon(t, icon::CHEVRON_DOWN)),
        )
}

/// What the titlebar's agent mark says. There is no third state here: with
/// agent access off nothing is drawn at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentMark {
    /// DBDelve is listening and no agent is attached.
    Listening,
    /// An agent is attached or a call is waiting; `waiting` is how many calls
    /// wait on the person at the window.
    Connected { waiting: usize },
}

/// The agent mark: the MCP logo, dim while DBDelve only listens and lit once an agent
/// is there, with the number of calls waiting beside it when there are any.
///
/// A `Button` like [`mode_pill`], so the titlebar can hang its popover off it.
/// Drawn still: nothing here moves.
pub(crate) fn agent_mark(t: Theme, mark: AgentMark) -> Button {
    let (color, selector, waiting) = match mark {
        AgentMark::Listening => (t.text_muted, "agent-mark-listening", 0),
        AgentMark::Connected { waiting } => (t.accent, "agent-mark-connected", waiting),
    };
    control("agent-mark", Tone::Quiet, Control::Compact)
        .px(px(layout::SPACE_SM))
        .rounded(px(layout::RADIUS_CONTROL))
        .child(
            div()
                .debug_selector(|| selector.into())
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(color)
                .child(
                    icon(icon::AGENT_MARK)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(color),
                )
                .when(waiting > 0, |mark| mark.child(waiting.to_string())),
        )
}

/// macOS draws its window buttons over a transparent titlebar, and Windows
/// draws none at all into one, so both leave the strip to dbdelve. Linux asks
/// for the system bar, and draws its own only where the compositor declines to
/// (see [`Titlebar`]).
pub(crate) const CLIENT_TITLEBAR: bool = !cfg!(target_os = "linux");

/// dbdelve's own titlebar, drawn where the platform's would be.
///
/// On macOS and Windows the system titlebar is transparent (see `main`), so
/// this row is what runs to the top of the window. It is also the drag handle
/// the platform no longer provides — which is why the drag region is a child
/// covering what is left of the row rather than the row itself: a drag region
/// swallows the clicks a button needs, so anything interactive goes in
/// `leading`, outside it. macOS draws its window buttons over the row's
/// leading inset; Windows gets `caption_buttons` at the trailing end.
///
/// On Linux the window asks for a real system titlebar, and where it gets one
/// (KDE, Sway) this row keeps only the job the system one cannot do — saying,
/// through the connection switcher in `leading`, which database is in front of
/// you. Mutter grants none, so on GNOME under Wayland GPUI falls back to
/// client-side decorations and nothing else would move the window or close it:
/// there the row also takes the drag, the window menu and the buttons the
/// desktop's `button-layout` asks for.
pub(crate) fn titlebar(
    t: Theme,
    tint: Option<ConnectionColor>,
    pills: Vec<AnyElement>,
    leading: Vec<AnyElement>,
    trailing: Vec<AnyElement>,
) -> Titlebar {
    Titlebar {
        t,
        tint,
        pills,
        leading,
        trailing,
    }
}

#[derive(IntoElement)]
pub(crate) struct Titlebar {
    t: Theme,
    tint: Option<ConnectionColor>,
    pills: Vec<AnyElement>,
    leading: Vec<AnyElement>,
    trailing: Vec<AnyElement>,
}

impl RenderOnce for Titlebar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            t,
            tint,
            pills,
            leading,
            trailing,
        } = self;
        let client_drawn = cfg!(target_os = "linux")
            && matches!(window.window_decorations(), Decorations::Client { .. });
        // A coloured titlebar paints the window's top edge; a transparent one
        // lets the rounded window surface show through.
        let window_radii = gpui_component::window_corner_radii(window);
        let (start_buttons, end_buttons) = if client_drawn {
            let layout = cx.button_layout().unwrap_or(WindowButtonLayout {
                left: [None; MAX_BUTTONS_PER_SIDE],
                right: [
                    Some(WindowButton::Minimize),
                    Some(WindowButton::Maximize),
                    Some(WindowButton::Close),
                ],
            });
            let controls = window.window_controls();
            let offered = |side: [Option<WindowButton>; MAX_BUTTONS_PER_SIDE]| {
                side.into_iter()
                    .flatten()
                    .filter(|button| match button {
                        WindowButton::Minimize => controls.minimize,
                        WindowButton::Maximize => controls.maximize,
                        WindowButton::Close => true,
                    })
                    .collect::<Vec<_>>()
            };
            (offered(layout.left), offered(layout.right))
        } else {
            (Vec::new(), Vec::new())
        };
        // Set by a press on the free strip and spent by the first move after
        // it, rather than moving on the press itself: once the compositor
        // takes the pointer for a move the release never comes back, and with
        // it goes the double click that maximises.
        let pressed =
            client_drawn.then(|| window.use_keyed_state("titlebar-drag", cx, |_, _| false));

        div()
            .h(px(layout::TITLEBAR_HEIGHT))
            .w_full()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .border_b_1()
            .border_color(t.border)
            .rounded_tl(window_radii.top_left)
            .rounded_tr(window_radii.top_right)
            .when_some(tint, |row, color| row.bg(color.band(t)))
            .pl(px(if cfg!(target_os = "macos") {
                layout::TITLEBAR_LEADING_INSET
            } else if start_buttons.is_empty() {
                layout::SPACE_SM
            } else {
                layout::SPACE_XS
            }))
            .when(!cfg!(target_os = "windows"), |row| {
                row.pr(px(if end_buttons.is_empty() {
                    layout::SPACE_SM
                } else {
                    layout::SPACE_XS
                }))
            })
            .when(!start_buttons.is_empty(), |row| {
                row.child(window_buttons(t, start_buttons, window))
            })
            .children(leading)
            .child(
                div()
                    .id("titlebar")
                    .when(CLIENT_TITLEBAR, |strip| {
                        strip
                            .window_control_area(gpui::WindowControlArea::Drag)
                            .on_double_click(|_, window, _| window.titlebar_double_click())
                    })
                    .when_some(pressed, |strip, pressed| {
                        strip
                            .on_mouse_down(MouseButton::Left, {
                                let pressed = pressed.clone();
                                // A pill's button marks its press this way, and
                                // a press there must stay a click. Assigned
                                // rather than only set, so it also clears what a
                                // release outside the strip left behind.
                                move |_, window, cx| {
                                    let armed = !window.default_prevented();
                                    pressed.update(cx, |pressed, _| *pressed = armed)
                                }
                            })
                            .on_mouse_up(MouseButton::Left, {
                                let pressed = pressed.clone();
                                move |_, _, cx| pressed.update(cx, |pressed, _| *pressed = false)
                            })
                            .on_mouse_down_out({
                                let pressed = pressed.clone();
                                move |_, _, cx| pressed.update(cx, |pressed, _| *pressed = false)
                            })
                            .on_mouse_move(move |event, window, cx| {
                                if pressed.update(cx, |pressed, _| std::mem::take(pressed))
                                    && event.pressed_button == Some(MouseButton::Left)
                                {
                                    window.start_window_move();
                                }
                            })
                            .on_mouse_down(MouseButton::Right, |event, window, _| {
                                window.show_window_menu(event.position)
                            })
                            .on_double_click(|_, window, _| window.zoom_window())
                    })
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(layout::SPACE_SM))
                    .children(pills),
            )
            .children(trailing)
            .when(!end_buttons.is_empty(), |row| {
                row.child(window_buttons(t, end_buttons, window))
            })
            .when(cfg!(target_os = "windows"), |row| {
                row.child(caption_buttons(t))
            })
    }
}

/// Minimise, maximise and close for a Linux window the compositor left
/// undecorated, in the order the desktop's `button-layout` lists them. Unlike
/// Windows' caption buttons nothing hit-tests these for us, so each one does
/// its own work on click.
fn window_buttons(t: Theme, buttons: Vec<WindowButton>, window: &Window) -> impl IntoElement {
    let maximized = window.is_maximized();
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .children(buttons.into_iter().map(move |button| {
            let (path, hover): (_, gpui::Hsla) = match button {
                WindowButton::Minimize => (icon::MINIMIZE, t.element_hover.into()),
                WindowButton::Maximize if maximized => (icon::RESTORE, t.element_hover.into()),
                WindowButton::Maximize => (icon::MAXIMIZE, t.element_hover.into()),
                WindowButton::Close => (icon::CLOSE_WINDOW, t.danger.into()),
            };
            div()
                .id(button.id())
                .size(px(layout::CONTROL_HEIGHT_COMPACT))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(layout::RADIUS_CONTROL))
                .hover(move |style| style.bg(hover))
                .child(
                    icon(path)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.text),
                )
                .on_click(move |_, window, cx| match button {
                    WindowButton::Minimize => window.minimize_window(),
                    WindowButton::Maximize => window.zoom_window(),
                    // As Quit goes, which asks first over an open
                    // transaction: closing the one window quits.
                    WindowButton::Close => window.dispatch_action(Box::new(crate::Quit), cx),
                })
        }))
}

/// Minimise, maximise and close, for Windows, which draws none into a
/// transparent titlebar. Each is only marked with its control area: Windows
/// hit-tests it as its own caption button, so the click, the snap-layout flyout
/// on maximise and closing the window stay the system's.
///
/// ponytail: one square for maximise whether or not the window already is;
/// Windows' restore glyph is two, and `window.is_maximized()` picks it if that
/// ever reads wrong.
fn caption_buttons(t: Theme) -> impl IntoElement {
    let button = |id: &'static str, path: &'static str, area, hover: gpui::Hsla| {
        div()
            .id(id)
            .w(px(layout::TITLEBAR_HEIGHT * 1.25))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .window_control_area(area)
            .hover(move |style| style.bg(hover))
            .child(
                icon(path)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(t.text),
            )
    };
    div()
        .h_full()
        .flex()
        .flex_shrink_0()
        .child(button(
            "minimize",
            icon::MINIMIZE,
            gpui::WindowControlArea::Min,
            t.element_hover.into(),
        ))
        .child(button(
            "maximize",
            icon::MAXIMIZE,
            gpui::WindowControlArea::Max,
            t.element_hover.into(),
        ))
        .child(button(
            "close",
            icon::CLOSE_WINDOW,
            gpui::WindowControlArea::Close,
            t.danger.into(),
        ))
}

/// The card every modal is drawn on. Shared so two panels asking the same kind
/// of question cannot end up looking like two different applications.
pub(crate) fn dialog(t: Theme) -> gpui::Div {
    // `occlude`, or a click on one of its buttons also lands on whatever is
    // drawn beneath -- a grid header that re-sorts and re-runs, a cell that
    // moves the selection.
    div()
        .occlude()
        .w(px(layout::DIALOG_WIDTH))
        .p(px(layout::SPACE_LG))
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_MD))
        .border_1()
        .border_color(t.border_strong)
        .rounded(px(layout::RADIUS_PANEL))
        .map(|card| raised_card(card, t))
}

/// A floating card's fill, frosted when it lets the window through. Decided by
/// the fill, as gpui-component decides for its own popups, rather than by
/// `is_glass`: a glass theme whose text only a solid card can hold gets a solid
/// one, and it is drawn the way every menu beside it is.
pub(crate) fn frosted_card<E: Styled>(card: E, t: Theme) -> E {
    let fill = t.overlay_glass();
    let card = card.bg(fill);
    if frosts(fill) {
        card.backdrop_blur(POPOVER_BLUR)
    } else {
        card
    }
}

/// [`frosted_card`], with a shadow when it is solid. None under frost: GPUI
/// paints a drop shadow as a filled rect under the whole card, so through the
/// tint it would darken the frost itself.
pub(crate) fn raised_card<E: Styled>(card: E, t: Theme) -> E {
    let card = frosted_card(card, t);
    if frosts(t.overlay_glass()) {
        card
    } else {
        card.shadow_lg()
    }
}

fn frosts(fill: theme::color::Rgba) -> bool {
    fill.a < 1.0
}

/// The same filter in both trees, with room for the simple tree's fold buttons.
pub(crate) fn sidebar_filter(
    input: &gpui::Entity<InputState>,
    label: &'static str,
    t: Theme,
) -> Div {
    div()
        .w_full()
        .h(px(layout::chrome(layout::TAB_HEIGHT)))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .px(px(layout::SPACE_SM))
        .border_b_1()
        .border_color(t.border)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .px(px(layout::SPACE_SM))
                .h(px(layout::chrome(28.)))
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.element_hover)
                .border_1()
                .border_color(t.border)
                .hover(|style| style.border_color(t.border_strong))
                .child(row_icon(t, icon::SEARCH))
                .child(
                    div().flex_1().min_w_0().overflow_hidden().child(
                        Input::new(input)
                            .aria_label(label)
                            .w_full()
                            .min_w_0()
                            .appearance(false)
                            .cleanable(true)
                            .p_0()
                            .text_size(px(layout::chrome(layout::TEXT_SM))),
                    ),
                ),
        )
}

/// The big field a floating card leads with: the palette's search, and the
/// welcome surface's connection URL. An icon, a bare input in the large text
/// size, and a hairline under it; the caller adds whatever sits at its end.
pub(crate) fn search_field(
    leading: impl IntoElement,
    input: &gpui::Entity<InputState>,
    t: Theme,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_MD))
        .min_h(px(layout::chrome(layout::PALETTE_INPUT_HEIGHT)))
        .px(px(layout::SPACE_LG))
        .border_b_1()
        .border_color(t.border)
        .child(leading)
        .child(
            div().flex_1().min_w_0().child(
                Input::new(input)
                    .appearance(false)
                    .p_0()
                    // After the input's own size, which would set the
                    // library's text size.
                    .text_size(px(layout::chrome(layout::TEXT_LG))),
            ),
        )
}

/// What a button's fill says. Colour is state here as everywhere else: a dbdelve
/// button is the neutral control tone unless it is the one action its surface
/// exists to take, or the one that destroys something.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tone {
    Primary,
    Quiet,
    Danger,
}

/// Standard for a dialog or the connection form, where a button sits beside a
/// field and is the thing the surface exists to click. Compact for the strips
/// that are themselves only a control tall. Inline for the affordance revealed
/// on a chip or a row it does not own.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Control {
    Standard,
    Compact,
    Inline,
}

impl Tone {
    /// The colour of the label and the icon, pinned rather than inherited — see
    /// [`button`].
    pub(crate) fn ink(self, t: Theme) -> theme::color::Srgb {
        match self {
            Tone::Primary => t.text,
            Tone::Quiet => t.text_muted,
            Tone::Danger => t.on_accent,
        }
    }
}

impl Control {
    pub(crate) fn height(self) -> f32 {
        layout::chrome(match self {
            Control::Standard => layout::CONTROL_HEIGHT,
            Control::Compact => layout::CONTROL_HEIGHT_COMPACT,
            Control::Inline => layout::CONTROL_HEIGHT_INLINE,
        })
    }

    /// The same air on the sides as above and below the label: what is left of
    /// the height once the text has its line, split in two.
    pub(crate) fn padding(self) -> f32 {
        (self.height() - self.text_size()) / 2.0
    }

    pub(crate) fn text_size(self) -> f32 {
        layout::chrome(match self {
            Control::Standard => layout::TEXT_MD,
            Control::Compact | Control::Inline => layout::TEXT_SM,
        })
    }
}

/// A dbdelve button.
///
/// gpui-component supplies the mechanism — the tooltip and the keybinding in
/// it, the focus ring, the disabled gate — and none of the appearance survives
/// contact with it. Its size scale bottoms out at a 20px box with 4px of
/// padding, its label comes out at the library's 16px body rather than dbdelve's
/// 13, and 0.5.1 tints button content `red_400` on hover from a hardcoded
/// colour no theme token reaches.
///
/// So the box is measured here off the layout scale, and the content goes in as
/// a child carrying its own colour. That last part is what settles the hover
/// tint: a child that sets a colour does not inherit the container's.
pub(crate) fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    tone: Tone,
    size: Control,
    t: Theme,
) -> Button {
    button_inked(id, label, tone, size, tone.ink(t))
}

/// A [`button`] whose label wears `ink` rather than its tone's: the library's
/// disabled style dims the fill, and a ghost has none, so a label pinned to
/// its tone looks the same disabled as enabled.
pub(crate) fn button_inked(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    tone: Tone,
    size: Control,
    ink: Srgb,
) -> Button {
    control(id, tone, size)
        .px(px(size.padding()))
        .when(size == Control::Standard, |standard| {
            standard.min_w(px(layout::CONTROL_MIN_WIDTH))
        })
        .child(inked_label(label, size, ink))
}

/// The ink a Quiet button's label wears, for [`button_inked`]: its tone's
/// while the button can act and the faint one while it is disabled, decided by
/// the same value the button's `.disabled` is given, since the library's
/// disabled style dims only a fill and a ghost has none.
pub(crate) fn quiet_ink(t: Theme, live: bool) -> Srgb {
    if live {
        Tone::Quiet.ink(t)
    } else {
        t.text_faint
    }
}

/// A button that is only its icon, so it is square and reads as an
/// affordance beside the thing it acts on rather than as a control of its own.
pub(crate) fn icon_button(
    id: impl Into<gpui::ElementId>,
    path: &'static str,
    tone: Tone,
    size: Control,
    t: Theme,
) -> Button {
    control(id, tone, size).w(px(size.height())).p_0().child(
        icon(path)
            .size(px(layout::chrome(layout::ICON_SIZE)))
            .text_color(tone.ink(t)),
    )
}

/// A button led by its icon: an action that reads as one, beside controls
/// that are views or settings.
pub(crate) fn icon_label_button(
    id: impl Into<gpui::ElementId>,
    path: &'static str,
    label: impl Into<gpui::SharedString>,
    tone: Tone,
    size: Control,
    t: Theme,
) -> Button {
    control(id, tone, size).px(px(size.padding())).child(
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_XS))
            .child(
                icon(path)
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(tone.ink(t)),
            )
            .child(button_label(label, tone, size, t)),
    )
}

/// A button's words. Separate so the two delete buttons, which grow a
/// confirmation beside their icon once armed, can add them without becoming a
/// different control.
pub(crate) fn button_label(
    label: impl Into<gpui::SharedString>,
    tone: Tone,
    size: Control,
    t: Theme,
) -> impl IntoElement {
    inked_label(label, size, tone.ink(t))
}

fn inked_label(label: impl Into<gpui::SharedString>, size: Control, ink: Srgb) -> gpui::Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        // Or the descenders decide where the text sits in the box.
        .line_height(gpui::relative(1.))
        // A `g` hangs below that line, and the ellipsis needs the clip: the
        // clip is let out past the line, and the margin takes the room back.
        .py(px(layout::SPACE_XS))
        .my(px(-layout::SPACE_XS))
        .text_size(px(size.text_size()))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .child(label.into())
}

/// The box, without its content. Radius comes from the theme, which is already
/// pointed at `RADIUS_CONTROL`.
pub(crate) fn control(id: impl Into<gpui::ElementId>, tone: Tone, size: Control) -> Button {
    Button::new(id)
        .map(|button| match tone {
            Tone::Primary => button.primary(),
            Tone::Quiet => button.ghost(),
            Tone::Danger => button.danger(),
        })
        .h(px(size.height()))
}

/// Rows set into the surface they sit on rather than raised off it, a
/// hairline between each two: a settings group, a section of the connection
/// form.
pub(crate) fn well(t: Theme, rows: impl IntoIterator<Item = AnyElement>) -> Div {
    well_part(t, rows, true, true)
}

/// In a virtual list a well can span several items. Only its outer edges
/// have a border and rounded corners, even when the rest is off screen.
pub(crate) fn well_part(
    t: Theme,
    rows: impl IntoIterator<Item = AnyElement>,
    first: bool,
    last: bool,
) -> Div {
    let radius = px(layout::RADIUS_WELL);
    let mut card = div()
        .flex()
        .flex_col()
        .border_l_1()
        .border_r_1()
        .when(first, |card| {
            card.border_t_1().rounded_tl(radius).rounded_tr(radius)
        })
        .when(last, |card| {
            card.border_b_1().rounded_bl(radius).rounded_br(radius)
        })
        .border_color(t.border)
        .bg(t.element_hover);
    for (index, row) in rows.into_iter().enumerate() {
        if !first || index > 0 {
            card = card.child(div().mx(px(layout::SPACE_LG)).h(px(1.)).bg(t.border));
        }
        card = card.child(row);
    }
    card
}

/// One choice in a well: its title, what it does under that, and its control
/// beside them or, when the two do not fit across, under them.
pub(crate) fn option_row(
    title: impl IntoElement,
    description: Option<SharedString>,
    control: impl IntoElement,
    t: Theme,
) -> Div {
    let height = if description.is_some() {
        layout::SETTINGS_ROW_HEIGHT
    } else {
        layout::SETTINGS_ROW_COMPACT_HEIGHT
    };
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(layout::SPACE_LG))
        .gap_y(px(layout::SPACE_SM))
        .min_h(px(layout::chrome(height)))
        .px(px(layout::SPACE_LG))
        .py(px(layout::SPACE_MD))
        .child(
            option_text(title, description, t)
                .flex_1()
                .min_w(px(layout::SETTINGS_TEXT_MIN_WIDTH)),
        )
        .child(div().min_w_0().flex().items_center().child(control))
}

/// An [`option_row`] whose control always sits under its title and
/// description. For a control whose width follows what it shows -- a font
/// row's picker carries the family's name -- so that sibling rows do not
/// each decide differently whether it fits beside them.
pub(crate) fn stacked_option_row(
    title: impl IntoElement,
    description: Option<SharedString>,
    control: impl IntoElement,
    t: Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_SM))
        .px(px(layout::SPACE_LG))
        .py(px(layout::SPACE_MD))
        .child(option_text(title, description, t))
        .child(div().min_w_0().flex().items_center().child(control))
}

fn option_text(title: impl IntoElement, description: Option<SharedString>, t: Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .children(description.map(|description| {
            div()
                .mt(px(layout::SETTINGS_DESCRIPTION_GAP))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(description)
        }))
}

/// An on/off choice. Drawn here rather than taken from gpui-component, whose
/// switch springs its thumb across: nothing in DBDelve moves on a click (see
/// docs/agents/ui.md, "Animation"). A button underneath, so Tab reaches it and Space
/// or Enter flips it.
pub(crate) fn switch(id: impl Into<gpui::ElementId>, on: bool, t: Theme) -> Button {
    let width = layout::chrome(layout::SWITCH_WIDTH);
    let height = layout::chrome(layout::SWITCH_HEIGHT);
    let thumb = layout::chrome(layout::SWITCH_THUMB_SIZE);
    let inset = (height - thumb) / 2.;
    control(id, Tone::Quiet, Control::Inline)
        .flex_shrink_0()
        .w(px(width))
        .h(px(height))
        .p_0()
        .rounded_full()
        .child(
            div()
                .relative()
                .size_full()
                .rounded_full()
                .bg(if on {
                    t.accent.opaque()
                } else {
                    t.border_strong
                })
                .child(
                    div()
                        .absolute()
                        .top(px(inset))
                        .left(px(if on { width - thumb - inset } else { inset }))
                        .size(px(thumb))
                        .rounded_full()
                        .bg(if on { t.on_accent } else { t.text_muted }),
                ),
        )
}

/// A choice made from a list somewhere else -- the palette, a menu -- dressed
/// as the row limit's menu button, so every picker reads alike. The one
/// control in a row that gives way when the row is too narrow, its label cut
/// short: a long family name at a large chrome scale.
pub(crate) fn picker(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    t: Theme,
) -> Button {
    button(id, label, Tone::Quiet, Control::Compact, t)
        .min_w_0()
        .flex_initial()
        .child(
            icon(icon::CHEVRON_DOWN)
                .flex_none()
                .size(px(layout::chrome(layout::ICON_SIZE)))
                .text_color(t.text_faint),
        )
}

/// What a control that cannot be used keeps of itself, as gpui-component's
/// own disabled buttons do.
const DISABLED_OPACITY: f32 = 0.5;

/// A track of segments, one picked: either-or-or that reads as one control.
/// Hold [`segmented_choice`]s.
pub(crate) fn segmented(t: Theme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .p(px(layout::SEGMENT_INSET))
        .rounded(px(layout::RADIUS_CONTROL + layout::SEGMENT_INSET))
        .bg(t.element_hover)
}

/// One segment of a [`segmented`] track. A button underneath, so Tab reaches
/// it and Space or Enter picks it; the caller adds the click. One that is not
/// `enabled` is disabled here rather than by the caller: the label carries its
/// own ink, which the button's disabled style would never reach.
pub(crate) fn segmented_choice(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    selected: bool,
    enabled: bool,
    t: Theme,
) -> Button {
    control(id, Tone::Quiet, Control::Compact)
        .p_0()
        .rounded(px(layout::RADIUS_CONTROL))
        .disabled(!enabled)
        .child(
            div()
                .h_full()
                .flex()
                .items_center()
                .px(px(layout::SPACE_MD))
                .rounded(px(layout::RADIUS_CONTROL))
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .whitespace_nowrap()
                .map(|segment| {
                    if selected {
                        segment
                            .bg(t.element_active)
                            .text_color(t.text)
                            .font_weight(FontWeight::MEDIUM)
                    } else {
                        segment.text_color(t.text_muted)
                    }
                })
                .when(!enabled, |segment| {
                    segment.text_color(t.text_faint).opacity(DISABLED_OPACITY)
                })
                .child(label),
        )
}

/// Like [`segmented_choice`], with a leading icon inside the segment.
pub(crate) fn segmented_icon_choice(
    id: impl Into<gpui::ElementId>,
    icon_path: &'static str,
    label: &'static str,
    selected: bool,
    enabled: bool,
    t: Theme,
) -> Button {
    let ink = if !enabled {
        t.text_faint
    } else if selected {
        t.text
    } else {
        t.text_muted
    };
    control(id, Tone::Quiet, Control::Compact)
        .p_0()
        .rounded(px(layout::RADIUS_CONTROL))
        .disabled(!enabled)
        .child(
            div()
                .h_full()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .px(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_CONTROL))
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .whitespace_nowrap()
                .map(|segment| {
                    if selected {
                        segment
                            .bg(t.element_active)
                            .text_color(ink)
                            .font_weight(FontWeight::MEDIUM)
                    } else {
                        segment.text_color(ink)
                    }
                })
                .when(!enabled, |segment| segment.opacity(DISABLED_OPACITY))
                .child(
                    icon(icon_path)
                        .size(px(layout::chrome(layout::TEXT_SM)))
                        .text_color(ink),
                )
                .child(label),
        )
}

/// A connection colour as a dot to pick, or None as a struck-out ring; the
/// one picked is ringed in the text colour. A button underneath, so Tab
/// reaches it and Space or Enter picks it; the caller adds the click.
pub(crate) fn swatch(
    id: impl Into<gpui::ElementId>,
    color: Option<ConnectionColor>,
    selected: bool,
    t: Theme,
) -> Button {
    let dot = layout::chrome(layout::SWATCH_SIZE);
    let ring = dot + 2. * (layout::SWATCH_RING_GAP + 1.);
    control(id, Tone::Quiet, Control::Inline)
        .size(px(ring))
        .p_0()
        .rounded_full()
        .tooltip(color.map_or(
            crate::i18n::t("connection_form.none"),
            ConnectionColor::label,
        ))
        .child(
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(if selected {
                    t.text.opaque()
                } else {
                    t.text.alpha(0.)
                })
                .child(match color {
                    Some(color) => div()
                        .size(px(dot))
                        .rounded_full()
                        .bg(color.swatch())
                        .into_any_element(),
                    None => icon(icon::NO_COLOR)
                        .size(px(dot))
                        .text_color(t.border_strong)
                        .into_any_element(),
                }),
        )
}

/// The one action a surface exists to take, in the accent: the connection
/// form's Connect, and the saved queries' Move to Folder…. Everywhere else the
/// primary button is the neutral control tone (see [`Tone`]).
///
/// One that is not `enabled` is disabled here rather than by the caller: the
/// fill below covers the library's disabled style, so the whole button dims.
pub(crate) fn accent_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    size: Control,
    t: Theme,
    cx: &gpui::App,
) -> Button {
    Button::new(id)
        .custom(
            ButtonCustomVariant::new(cx)
                .color(t.accent.into())
                .foreground(t.on_accent.into())
                .hover(t.accent.alpha(layout::ACCENT_HOVER).into())
                .active(t.accent.alpha(layout::ACCENT_PRESSED).into()),
        )
        // A custom variant rests at a 20% wash of its colour
        // (`mix_oklab(transparent, 0.2)`), which leaves the on-accent label
        // unreadable. The caller's style is applied after the variant's, so this
        // fills it; hover and press still layer over it.
        .bg(t.accent)
        .disabled(!enabled)
        .when(!enabled, |button| button.opacity(DISABLED_OPACITY))
        .h(px(size.height()))
        .px(px(size.padding()))
        .when(size == Control::Standard, |standard| {
            standard.min_w(px(layout::CONTROL_MIN_WIDTH))
        })
        .child(
            div()
                .whitespace_nowrap()
                .line_height(gpui::relative(1.))
                .text_size(px(size.text_size()))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.on_accent)
                .child(label.into()),
        )
}

/// The status bar's choice chip as a button, for a form the keyboard has to
/// reach: a tab stop that Enter and Space press. The chosen one is filled, the
/// rest are muted ink that the hover washes, as on the chip.
pub(crate) fn choice_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    t: Theme,
    cx: &App,
) -> Button {
    Button::new(id)
        .custom(
            ButtonCustomVariant::new(cx)
                .hover(t.element_hover.into())
                .active(t.element_active.into()),
        )
        // Paints the variant's `active` and skips its hover while chosen.
        .selected(selected)
        .toggled(selected)
        .h(px(layout::chrome(24.)))
        .px(px(layout::SPACE_SM))
        .child(
            div()
                .whitespace_nowrap()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(if selected { t.text } else { t.text_muted })
                .child(label.into()),
        )
}

/// [`keycaps`], for a chord drawn on the accent.
pub(crate) fn keycaps_on_accent(chord: &str, t: Theme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::KEYCAP_GAP))
        .children(keycap_parts(chord).into_iter().map(|key| {
            key_chip(key, t)
                .border_color(t.on_accent.alpha(0.))
                .bg(t.on_accent.alpha(layout::KEYCAP_ON_ACCENT))
                .text_color(t.on_accent)
        }))
}

/// The quietest thing on screen: small, uppercase, and dim enough that the
/// names under it are what the eye lands on first.
pub(crate) fn section_label(t: Theme, label: &str) -> impl IntoElement {
    div()
        .text_size(px(layout::chrome(layout::TEXT_XS)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.text_faint)
        .child(label.to_uppercase())
}

/// A keycap as plain text, for the readouts that run as a sentence rather
/// than carrying a chip of their own. `Kbd`'s own formatter, so a cap written
/// into a string reads the way the drawn ones do -- `⌘0` on macOS, `Ctrl+0`
/// where there is no Command key.
///
/// Space-separated strokes are a two-stroke chord, which `Kbd` has no notion
/// of: each stroke is formatted on its own and they are joined the way the
/// binding is written.
pub(crate) fn keycap_text(chord: &str) -> String {
    chord
        .split_whitespace()
        .filter_map(|stroke| Keystroke::parse(stroke).ok().map(|key| Kbd::format(&key)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The cap to draw beside an action, read from the keymap rather than written
/// beside the label: a hint spelled out at the call site goes on claiming the
/// shipped chord after the action has been rebound to another one.
pub(crate) fn chord_hint(id: &str, overrides: &HashMap<String, String>) -> String {
    keybindings::available_registry()
        .find(|spec| spec.id == id)
        .and_then(|spec| keybindings::chords_for(spec, overrides).first().copied())
        .map(keycap_text)
        .unwrap_or_default()
}

/// The chord bound to an action today, as GPUI writes it -- an override if the
/// user set one, else the shipped default -- or `None` for an unbound action.
pub(crate) fn chord_for(id: &str, overrides: &HashMap<String, String>) -> Option<String> {
    keybindings::available_registry()
        .find(|spec| spec.id == id)
        .and_then(|spec| keybindings::chords_for(spec, overrides).first().copied())
        .map(str::to_string)
}

/// A chord as the keys a hand presses, one label per keycap: the modifiers in
/// the platform's order, then the key. A two-stroke chord is both strokes'
/// keys in turn.
pub(crate) fn keycap_parts(chord: &str) -> Vec<gpui::SharedString> {
    chord
        .split_whitespace()
        .filter_map(|stroke| Keystroke::parse(stroke).ok())
        .flat_map(|stroke| {
            let held = stroke.modifiers;
            let modifiers = [
                (held.control, "⌃", "Ctrl"),
                (held.alt, "⌥", "Alt"),
                (held.shift, "⇧", "Shift"),
                (held.platform, "⌘", "Super"),
                (held.function, "fn", "Fn"),
            ];
            let mut parts: Vec<gpui::SharedString> = modifiers
                .into_iter()
                .filter(|(down, _, _)| *down)
                .map(|(_, mac, other)| {
                    if cfg!(target_os = "macos") {
                        mac
                    } else {
                        other
                    }
                    .into()
                })
                .collect();
            let bare = Keystroke {
                modifiers: gpui::Modifiers::default(),
                ..stroke
            };
            parts.push(Kbd::format(&bare).into());
            parts
        })
        .collect()
}

/// One key of a shortcut, as a small cap.
pub(crate) fn key_chip(label: impl Into<gpui::SharedString>, t: Theme) -> Div {
    let height = layout::chrome(layout::KEYCAP_HEIGHT);
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .h(px(height))
        .min_w(px(height))
        .px(px(layout::SPACE_XS))
        .rounded(px(layout::RADIUS_KEYCAP))
        .border_1()
        .border_color(t.border)
        .bg(t.element_hover)
        .text_size(px(layout::chrome(layout::TEXT_XS)))
        .line_height(gpui::relative(1.))
        .text_color(t.text_muted)
        .child(label.into())
}

/// A chord as a keycap per key, the way the platform draws one in a menu.
pub(crate) fn keycaps(chord: &str, t: Theme) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::KEYCAP_GAP))
        .children(keycap_parts(chord).into_iter().map(|key| key_chip(key, t)))
}

/// A row count as a chip label: `1K` rather than `1,000`, because four of these
/// sit side by side and the grouped form is twice as wide for no more meaning.
pub(crate) fn compact_count(rows: usize) -> String {
    match rows >= 1_000 && rows.is_multiple_of(1_000) {
        true => format!("{}K", rows / 1_000),
        false => rows.to_string(),
    }
}

/// Text for a row one line tall, however many lines it came in. A line break
/// breaks the line whether or not the row is `whitespace_nowrap`, and the text
/// is then laid out over several lines and centred, so the row shows whichever
/// of them falls in the middle instead of its start.
pub(crate) fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    line
}

/// Collapse whitespace like `one_line`, stopping as soon as the label is
/// full. A result chip can name a multi-megabyte SQL statement.
pub(crate) fn clipped_line(text: &str, limit: usize) -> String {
    let mut line = String::with_capacity(text.len().min(limit));
    let mut remaining = limit;
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = !line.is_empty();
            continue;
        }
        if space && remaining > 0 {
            line.push(' ');
            remaining -= 1;
        }
        if remaining == 0 {
            line.push('…');
            break;
        }
        line.push(ch);
        remaining -= 1;
        space = false;
    }
    line
}

/// How many of an enum's values a tooltip lists, and how much of each: it is
/// drawn whole, with no scrolling, and MySQL allows 65,535 of them.
const TOOLTIP_CHOICES: usize = 20;
const TOOLTIP_CHOICE_CHARS: usize = 60;

/// An enum column's values for a tooltip, one to a line because a value can
/// hold a comma, and the empty one as `''`, which would be a blank line.
pub(crate) fn choices_text(choices: &[String]) -> SharedString {
    let line = |choice: &String| {
        if choice.is_empty() {
            return "''".to_string();
        }
        let shown = match choice.char_indices().nth(TOOLTIP_CHOICE_CHARS) {
            Some((end, _)) => format!("{}…", &choice[..end]),
            None => choice.clone(),
        };
        shown.replace(['\n', '\r'], " ")
    };
    let mut lines: Vec<String> = choices.iter().take(TOOLTIP_CHOICES).map(line).collect();
    let more = choices.len().saturating_sub(TOOLTIP_CHOICES);
    if more > 0 {
        lines.push(crate::i18n::tf(
            "ui.and_more",
            &[("value1", &(group_thousands(more as u64)))],
        ));
    }
    lines.join("\n").into()
}

/// One child per line: a single child carrying newlines is one run of text to
/// the layout.
pub(crate) fn lines(text: &str) -> impl Iterator<Item = Div> + '_ {
    text.lines().map(|line| div().child(line.to_string()))
}

/// `1234567` → `1,234,567`. Row counts are read at a glance, and groups are
/// what keeps six digits legible.
pub(crate) fn group_thousands(value: u64) -> String {
    group_digits(&value.to_string())
}

/// A run of ASCII digits in threes.
pub(crate) fn group_digits(digits: &str) -> String {
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

pub(crate) fn rows_label(rows: usize) -> String {
    row_readout(rows, rows)
}

/// The row count for the status bar.
///
/// A restored snapshot keeps at most [`store::GRID_ROW_CAP`] rows of what the
/// result had, so the grid can hold fewer rows than the count it reports --
/// and "20,000 rows" over 5,000 of them is a number nobody can act on. Every
/// other result reads as the plain count it always did.
pub(crate) fn row_readout(showing: usize, total: usize) -> String {
    let unit = if total == 1 {
        crate::i18n::t("palette.row")
    } else {
        crate::i18n::t("palette.rows_2")
    };
    if showing < total {
        return crate::i18n::tf(
            "ui.of",
            &[
                ("value1", &(group_thousands(showing as u64))),
                ("value2", &(group_thousands(total as u64))),
                ("unit", &unit),
            ],
        );
    }
    format!("{} {unit}", group_thousands(total as u64))
}

/// How long ago, at the one unit worth reading in a status bar. A cache's age
/// is read to decide whether to trust it, and no such decision turns on the
/// difference between 121 and 122 minutes.
pub(crate) fn relative_age(seconds: u64) -> String {
    match seconds {
        ..60 => crate::i18n::t("ui.moments").to_string(),
        60..3_600 => crate::i18n::tf("ui.minutes_short", &[("count", &(seconds / 60))]),
        3_600..86_400 => crate::i18n::tf("ui.hours_short", &[("count", &(seconds / 3_600))]),
        _ => crate::i18n::tf("ui.days_short", &[("count", &(seconds / 86_400))]),
    }
}

/// Bytes at the precision a person reads them, not the count the server sent.
pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_enums_tooltip_keeps_a_line_to_each_value_and_stops() {
        let text = |choices: &[&str]| {
            let choices: Vec<_> = choices.iter().map(ToString::to_string).collect();
            choices_text(&choices)
        };
        assert_eq!(text(&["a, b", "", "two\nlines"]), "a, b\n''\ntwo lines");

        let long = "x".repeat(TOOLTIP_CHOICE_CHARS + 1);
        assert_eq!(text(&[&long]), format!("{}…", &long[1..]));

        let listed = text(&["v"; TOOLTIP_CHOICES]);
        assert_eq!(listed.lines().count(), TOOLTIP_CHOICES);
        let cut = text(&["v"; TOOLTIP_CHOICES + 2]);
        assert_eq!(cut, format!("{listed}\n… and 2 more"));
    }

    #[test]
    fn code_is_highlighted_within_itself_whatever_it_holds() {
        let syntax = HighlightTheme::default_dark();
        for (text, grammar, code) in [
            (
                "((status)::text = 'paid'::text)",
                Syntax::Sql,
                Code::Expression,
            ),
            ("(o.account_id = a.id)", Syntax::Sql, Code::Expression),
            ("a.created_at DESC", Syntax::Sql, Code::Expression),
            ("", Syntax::Sql, Code::Expression),
            ("é ' ( ;; \u{1F600}", Syntax::Sql, Code::Expression),
            (
                "CREATE INDEX a ON t (b) WHERE c",
                Syntax::Sql,
                Code::Statement,
            ),
            ("é ' ( ;; \u{1F600}", Syntax::Mongo, Code::Statement),
            (r#"{"a":1} unique"#, Syntax::Mongo, Code::Statement),
        ] {
            for (range, _) in code_highlights(text, grammar, code, &syntax) {
                assert!(range.end <= text.len(), "{text:?} {range:?}");
                assert!(text.is_char_boundary(range.start));
                assert!(text.is_char_boundary(range.end));
            }
        }

        let color = |name: &str| {
            syntax
                .style
                .syntax
                .style(name)
                .and_then(|style| style.color)
        };
        let styled = |text: &str, grammar, code, token: &str| {
            code_highlights(text, grammar, code, &syntax)
                .into_iter()
                .find(|(range, _)| &text[range.clone()] == token)
                .and_then(|(_, style)| style.color)
        };
        assert!(color("keyword").is_some());
        assert_eq!(
            styled(
                "(balance > 100) AND (name = 'x')",
                Syntax::Sql,
                Code::Expression,
                "AND"
            ),
            color("keyword")
        );
        // A partial filter is a document, not the block a bare `{` would open.
        assert_eq!(
            styled(
                r#"{"active":true}"#,
                Syntax::Mongo,
                Code::Expression,
                "true"
            ),
            color("boolean")
        );
    }

    #[test]
    fn visible_characters_mark_every_control_bidi_and_zero_width_character() {
        for c in [
            '\u{0}', '\u{1b}', '\r', '\u{7f}', '\u{85}', '\u{9f}', '\u{61c}', '\u{200b}',
            '\u{200e}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{2028}', '\u{2029}', '\u{ad}',
            '\u{feff}',
        ] {
            assert_eq!(
                visible(&format!("a{c}b")).display,
                format!("a[U+{:04X}]b", c as u32),
                "{c:?}"
            );
        }
        assert_eq!(visible("a\tb\nc").display, "a\tb\nc");
    }

    /// Unicode 16.0's Default_Ignorable_Code_Point and general category Cf, as
    /// `DerivedCoreProperties.txt` and `DerivedGeneralCategory.txt` list them,
    /// kept apart from the merged table they are checked against.
    const DEFAULT_IGNORABLE: &[(char, char)] = &[
        ('\u{ad}', '\u{ad}'),
        ('\u{34f}', '\u{34f}'),
        ('\u{61c}', '\u{61c}'),
        ('\u{115f}', '\u{1160}'),
        ('\u{17b4}', '\u{17b5}'),
        ('\u{180b}', '\u{180f}'),
        ('\u{200b}', '\u{200f}'),
        ('\u{202a}', '\u{202e}'),
        ('\u{2060}', '\u{206f}'),
        ('\u{3164}', '\u{3164}'),
        ('\u{fe00}', '\u{fe0f}'),
        ('\u{feff}', '\u{feff}'),
        ('\u{ffa0}', '\u{ffa0}'),
        ('\u{fff0}', '\u{fff8}'),
        ('\u{1bca0}', '\u{1bca3}'),
        ('\u{1d173}', '\u{1d17a}'),
        ('\u{e0000}', '\u{e0fff}'),
    ];
    const FORMAT: &[(char, char)] = &[
        ('\u{ad}', '\u{ad}'),
        ('\u{600}', '\u{605}'),
        ('\u{61c}', '\u{61c}'),
        ('\u{6dd}', '\u{6dd}'),
        ('\u{70f}', '\u{70f}'),
        ('\u{890}', '\u{891}'),
        ('\u{8e2}', '\u{8e2}'),
        ('\u{180e}', '\u{180e}'),
        ('\u{200b}', '\u{200f}'),
        ('\u{202a}', '\u{202e}'),
        ('\u{2060}', '\u{2064}'),
        ('\u{2066}', '\u{206f}'),
        ('\u{feff}', '\u{feff}'),
        ('\u{fff9}', '\u{fffb}'),
        ('\u{110bd}', '\u{110bd}'),
        ('\u{110cd}', '\u{110cd}'),
        ('\u{13430}', '\u{1343f}'),
        ('\u{1bca0}', '\u{1bca3}'),
        ('\u{1d173}', '\u{1d17a}'),
        ('\u{e0001}', '\u{e0001}'),
        ('\u{e0020}', '\u{e007f}'),
    ];

    #[test]
    fn visible_characters_mark_every_default_ignorable_and_format_character() {
        for (low, high) in DEFAULT_IGNORABLE.iter().chain(FORMAT) {
            for c in *low..=*high {
                assert_eq!(
                    visible(&format!("a{c}b")).display,
                    format!("a[U+{:04X}]b", c as u32),
                    "U+{:04X}",
                    c as u32
                );
            }
        }
    }

    #[test]
    fn visible_characters_mark_blank_letters_odd_spaces_and_private_use() {
        for c in [
            // Tag characters, the "ASCII smuggling" channel.
            '\u{e0041}',
            '\u{e007f}',
            // Variation selectors, an emoji's VS16 among them.
            '\u{fe0f}',
            '\u{e0100}',
            '\u{e01ef}',
            '\u{180e}',
            '\u{34f}',
            '\u{206a}',
            '\u{206f}',
            // Hangul fillers: letters a server reads inside an identifier.
            '\u{115f}',
            '\u{1160}',
            '\u{3164}',
            '\u{ffa0}',
            '\u{2800}',
            // Spaces a server does not read as one.
            '\u{a0}',
            '\u{1680}',
            '\u{2000}',
            '\u{200a}',
            '\u{202f}',
            '\u{205f}',
            '\u{3000}',
            // Private use, which draws as whatever a font puts there.
            '\u{e000}',
            '\u{f8ff}',
            '\u{f0000}',
            '\u{10fffd}',
        ] {
            assert_eq!(
                visible(&format!("a{c}b")).display,
                format!("a[U+{:04X}]b", c as u32),
                "U+{:04X}",
                c as u32
            );
        }
    }

    #[test]
    fn the_hidden_ranges_are_sorted_and_disjoint() {
        for pair in HIDDEN_RANGES.windows(2) {
            assert!(pair[0].0 <= pair[0].1, "{pair:?}");
            assert!(pair[0].1 < pair[1].0, "{pair:?}");
        }
    }

    #[test]
    fn visible_characters_keep_crlf_and_a_trailing_carriage_return() {
        let theme = HighlightTheme::default_dark();
        let lines = |text| {
            visible_lines(text, Syntax::Sql, &theme, HighlightStyle::default())
                .into_iter()
                .map(|(line, _)| line)
                .collect::<Vec<_>>()
        };
        assert_eq!(lines("a\r\nb"), ["a[U+000D]", "b"]);
        assert_eq!(lines("a\r"), ["a[U+000D]"]);
        assert_eq!(lines("a\n"), ["a", ""]);
        assert_eq!(lines(""), [""]);
        assert_eq!(
            code_lines_visible("a\r\nb", Syntax::Sql, &theme, HighlightStyle::default()).len(),
            2
        );
    }

    #[test]
    fn visible_characters_keep_highlights_on_the_text_they_coloured() {
        let theme = HighlightTheme::default_dark();
        let marker = HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        // A marker is drawn inside a literal; the keywords either side of it keep
        // their colours on exactly their own characters.
        let text = "SELECT 'a\u{202e}b' FROM t";
        let seen = visible(text);
        assert_eq!(seen.display, "SELECT 'a[U+202E]b' FROM t");
        let original = code_highlights(text, Syntax::Sql, Code::Statement, &theme);
        let spans = |highlights: &Highlights, shown: &str| {
            highlights
                .iter()
                .map(|(range, _)| shown[range.clone()].to_string())
                .collect::<Vec<_>>()
        };
        let before = spans(&original, text);
        assert!(before.contains(&"FROM".to_string()), "{before:?}");
        let after = spans(&seen.remap(&original), &seen.display);
        assert!(after.contains(&"SELECT".to_string()), "{after:?}");
        assert!(after.contains(&"FROM".to_string()), "{after:?}");
        assert!(after.contains(&"'a[U+202E]b'".to_string()), "{after:?}");

        let lines = visible_lines(text, Syntax::Sql, &theme, marker);
        assert_eq!(lines.len(), 1);
        let (line, runs) = &lines[0];
        assert_eq!(line, "SELECT 'a[U+202E]b' FROM t");
        assert!(
            runs.iter()
                .any(|(range, style)| &line[range.clone()] == "[U+202E]" && *style == marker)
        );
        assert!(runs.iter().any(|(range, _)| &line[range.clone()] == "FROM"));

        // A range ending inside the replaced character ends at the marker's end,
        // and one starting inside it starts after the marker.
        let style = HighlightStyle::default();
        let seen = visible("SELECT\u{202e} 1");
        assert_eq!(seen.remap(&[(0..7, style)])[0].0, 0..14);
        assert_eq!(seen.remap(&[(7..11, style)])[0].0, 14..16);
        assert_eq!(seen.remap(&[(9..11, style)])[0].0, 14..16);
    }

    #[test]
    fn a_run_across_lines_colours_each_line_it_reaches() {
        let theme = HighlightTheme::default_dark();
        let text = "SELECT 'a\r\nb\nc' FROM t\r\nWHERE 1";
        let lines = visible_lines(text, Syntax::Sql, &theme, HighlightStyle::default());
        let coloured = |line: usize, part: &str| {
            let (shown, runs) = &lines[line];
            runs.iter()
                .any(|(range, _)| shown[range.clone()].contains(part))
        };
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(coloured(0, "'a"), "{lines:?}");
        assert!(coloured(1, "b"), "{lines:?}");
        assert!(coloured(2, "c'"), "{lines:?}");
        assert!(coloured(2, "FROM"), "{lines:?}");
        assert!(coloured(3, "WHERE"), "{lines:?}");
    }

    #[test]
    fn a_marker_inside_a_coloured_run_splits_it_and_nothing_overlaps() {
        let theme = HighlightTheme::default_dark();
        let marker = HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        let text = "SELECT 'a\u{200b}b', 'c\u{202e}' FROM t";
        for (line, runs) in visible_lines(text, Syntax::Sql, &theme, marker) {
            for pair in runs.windows(2) {
                assert!(
                    pair[0].0.end <= pair[1].0.start,
                    "{line}: {:?} overlaps or precedes {:?}",
                    pair[0].0,
                    pair[1].0
                );
            }
            for (range, style) in &runs {
                let drawn = &line[range.clone()];
                if drawn.starts_with("[U+") {
                    assert_eq!(*style, marker, "{drawn}");
                } else {
                    assert!(
                        !drawn.contains("[U+"),
                        "a marker kept the run's colour: {drawn}"
                    );
                }
            }
            assert!(
                runs.iter()
                    .any(|(range, _)| &line[range.clone()] == "[U+200B]")
            );
            assert!(runs.iter().any(|(range, _)| &line[range.clone()] == "'a"));
        }
    }

    #[test]
    fn every_source_offset_lands_where_a_walk_of_the_markers_puts_it() {
        let text = "a\u{200b}b\u{202e}\u{202e}c\u{feff}\u{e0041}d\u{2800}";
        let seen = visible(text);
        // The walk the lookup replaced, kept here as the reference.
        let walked = |offset: usize| {
            let mut growth = 0;
            for (source, shown) in &seen.map {
                if offset <= source.start {
                    break;
                }
                if offset < source.end {
                    return shown.end;
                }
                growth += shown.len() - source.len();
            }
            offset + growth
        };
        for offset in 0..=text.len() {
            assert_eq!(seen.at(offset), walked(offset), "offset {offset}");
        }
    }

    #[test]
    fn visible_characters_leave_plain_text_as_it_is() {
        let theme = HighlightTheme::default_dark();
        for text in [
            "UPDATE t SET a = 'é' WHERE id = 1",
            "SELECT '\u{1F600}' FROM t",
            // A combining accent is drawn on the letter before it.
            "UPDATE t SET a = 'e\u{301}' WHERE id = 1",
            "SELECT '日本語', 'Ελληνικά', 'עברית', 'العربية', '한국어' FROM t",
        ] {
            let seen = visible(text);
            assert_eq!(seen.display, text);
            let original = code_highlights(text, Syntax::Sql, Code::Statement, &theme);
            assert!(!original.is_empty());
            assert_eq!(seen.remap(&original), original);
        }
    }

    #[test]
    fn the_size_fact_counts_drawn_lines_and_bytes() {
        assert_eq!(size_fact("a"), "1 line, 1 byte");
        assert_eq!(size_fact("é"), "1 line, 2 bytes");
        assert_eq!(size_fact("a\nb\n"), "3 lines, 4 bytes");
        assert_eq!(size_fact(&"a".repeat(1204)), "1 line, 1,204 bytes");
    }

    #[test]
    fn a_run_across_a_line_break_colours_both_lines() {
        let style = HighlightStyle::default();
        let text = "SELECT 'a\nb' FROM t\r\n\nx";
        let split =
            super::split_highlights(text, &[(0..6, style), (7..12, style), (22..23, style)]);
        let lines: Vec<_> = split
            .iter()
            .map(|(line, runs)| {
                let ranges: Vec<_> = runs
                    .iter()
                    .map(|(range, _)| (range.start, range.end))
                    .collect();
                (*line, ranges)
            })
            .collect();
        assert_eq!(
            lines,
            [
                ("SELECT 'a", vec![(0, 6), (7, 9)]),
                ("b' FROM t", vec![(0, 2)]),
                ("", vec![]),
                ("x", vec![(0, 1)]),
            ]
        );
    }

    #[test]
    fn a_chord_reads_as_a_cap_per_key_with_the_modifiers_in_platform_order() {
        let expected: &[&str] = if cfg!(target_os = "macos") {
            &["⇧", "⌘", "P"]
        } else {
            &["Ctrl", "Shift", "P"]
        };
        assert_eq!(keycap_parts("secondary-shift-p"), expected);
        assert_eq!(keycap_parts("g g").len(), 2);
    }

    use super::*;
    use crate::explorer;

    #[test]
    fn a_hint_follows_a_rebound_action_rather_than_its_shipped_chord() {
        let mut overrides = HashMap::new();
        let shipped = chord_hint("refresh_relation", &overrides);
        overrides.insert(
            "refresh_relation".to_string(),
            "secondary-shift-r".to_string(),
        );
        let rebound = chord_hint("refresh_relation", &overrides);
        assert!(!shipped.is_empty());
        assert_ne!(shipped, rebound);
        // An action nothing has bound draws no cap at all.
        assert_eq!(chord_hint("next_page", &overrides), "");
    }

    #[test]
    fn a_row_limit_reads_as_a_chip_not_as_a_number() {
        assert_eq!(compact_count(100), "100");
        assert_eq!(compact_count(1_000), "1K");
        assert_eq!(compact_count(100_000), "100K");
        // Every offered limit has to be labelled by this, so none can come out
        // as something like `1500`.
        for rows in explorer::ROW_LIMITS {
            assert!(compact_count(rows).len() <= 4, "{rows} is a wide label");
        }
    }

    #[test]
    fn short_labels_match_a_clipped_whole_line() {
        for text in [
            "",
            "   ",
            "α  β  ",
            "a   b",
            "SELECT\r\n  '🍎',\t2",
            "x\u{2003}y",
        ] {
            let line = one_line(text);
            for limit in 0..=line.chars().count() + 1 {
                let mut expected = line.chars().take(limit).collect::<String>();
                if expected.len() < line.len() {
                    expected.push('…');
                }
                assert_eq!(clipped_line(text, limit), expected);
            }
        }
    }

    #[test]
    fn a_multi_line_error_reads_from_its_start() {
        // The shape `postgres::describe` builds: message, DETAIL, HINT.
        let error = "role \"dbdelve\" is not permitted to log in\n\
                     Role has no LOGIN attribute.\n\
                     Grant it with ALTER ROLE.";
        assert_eq!(
            one_line(error),
            "role \"dbdelve\" is not permitted to log in Role has no LOGIN attribute. \
             Grant it with ALTER ROLE."
        );
        assert_eq!(one_line("one\r\n\r\n  two  "), "one two");
    }

    #[test]
    fn a_snapshots_age_reads_in_one_unit() {
        assert_eq!(relative_age(0), "moments");
        assert_eq!(relative_age(59), "moments");
        assert_eq!(relative_age(60), "1m");
        assert_eq!(relative_age(3_599), "59m");
        assert_eq!(relative_age(7_200), "2h");
        assert_eq!(relative_age(86_399), "23h");
        // A cache left over a long weekend, which is exactly when its age is
        // the thing worth reading.
        assert_eq!(relative_age(3 * 86_400 + 4_000), "3d");
    }

    #[test]
    fn a_capped_snapshots_readout_says_how_much_of_the_result_it_holds() {
        // The status bar over a restored, capped grid. Without the "of" it
        // reads as 20,000 rows on screen, and the export below it as complete.
        assert_eq!(row_readout(5_000, 20_000), "5,000 of 20,000 rows");
        // Nothing was trimmed: the count it always was.
        assert_eq!(row_readout(842, 842), "842 rows");
        assert_eq!(row_readout(1, 1), "1 row");
        assert_eq!(rows_label(1), "1 row");
        assert_eq!(rows_label(123_457), "123,457 rows");
        assert_eq!(row_readout(0, 0), "0 rows");
        // A snapshot written before `total_rows` was kept reports zero over
        // rows it can still show, and must not read as "5,000 of 0".
        assert_eq!(row_readout(5_000, 0), "0 rows");
    }

    #[test]
    fn row_counts_are_grouped_for_reading() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(5000), "5,000");
        assert_eq!(group_thousands(1234567), "1,234,567");
    }

    #[test]
    fn byte_counts_read_at_human_precision() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(578_923), "578.9 KB");
        assert_eq!(human_bytes(1_500_000), "1.5 MB");
    }

    #[test]
    fn a_quiet_label_that_cannot_act_reads_apart_from_one_that_can_on_every_theme() {
        for theme in theme::Theme::built_in() {
            let t = theme.for_popup();
            assert_eq!(quiet_ink(t, true), Tone::Quiet.ink(t));
            assert_eq!(quiet_ink(t, false), t.text_faint);
            assert_ne!(quiet_ink(t, false), quiet_ink(t, true));
        }
    }
}
