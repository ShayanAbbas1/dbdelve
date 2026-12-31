//! The list of values a column takes, offered under an input that edits one.
//!
//! The input stays the value: the list only helps fill it in. Enter picks the
//! highlighted entry, and with nothing highlighted the typed text is what is
//! written, so a value the list does not know still goes to the server, which
//! decides. One list behind the grid's cell, the row panel and the New row
//! form, so the three cannot disagree about what is offered or what Enter
//! takes.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, InteractiveElement, IntoElement, ListSizingBehavior,
    MouseButton, ParentElement, Pixels, ScrollStrategy, SharedString, Styled,
    UniformListScrollHandle, Window, canvas, div, point, prelude::FluentBuilder, px, uniform_list,
};

use crate::{
    fuzzy::{Fuzzy, Query},
    theme::{Theme, layout},
    ui::raised_card,
};

/// The narrowest the list is drawn, so a short value under a narrow input
/// still has a list wide enough to read and click.
pub const MIN_WIDTH: f32 = 160.;

/// The most entries shown before the list scrolls.
const VISIBLE: f32 = 8.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Value(SharedString),
    Null,
    Default,
}

impl Choice {
    pub fn label(&self) -> SharedString {
        match self {
            Choice::Value(value) => value.clone(),
            Choice::Null => "NULL".into(),
            Choice::Default => "DEFAULT".into(),
        }
    }
}

#[derive(Clone)]
pub struct Choices {
    entries: Vec<Choice>,
    /// The first two entries are a boolean column's true and false.
    boolean: bool,
    /// `true` and `false` typed name those two, whatever the engine spells
    /// them as.
    named: bool,
    /// What the input held when the list was opened on it. While it still
    /// holds that, nothing has been typed, and the whole list is shown rather
    /// than the entries matching the current value, which would be that value
    /// alone.
    seed: SharedString,
    /// The text the shown entries were narrowed by, so a change to it is seen
    /// and the highlight moves to the best match.
    narrowed_by: SharedString,
    /// Shown entries, by index into `entries`, best match first.
    shown: Vec<usize>,
    /// An index into `entries`, and only ever one of `shown`.
    highlight: Option<usize>,
    /// Put away by a pick or Escape, until the text changes.
    closed: bool,
    scroll: UniformListScrollHandle,
}

impl Choices {
    /// `None` for a column with no values to offer. `NULL` and `DEFAULT` come
    /// last and only where the column takes them; the highlight starts on the
    /// value the input holds.
    ///
    /// An empty value is left out: it would be a blank row, and an input that
    /// takes it reads as one nothing was typed into. Set Empty writes it. So is
    /// one with a line break, which a single-line input drops: picking it would
    /// write another value.
    pub fn new(
        values: &[SharedString],
        null: bool,
        default: bool,
        seed: SharedString,
    ) -> Option<Self> {
        let mut entries: Vec<Choice> = values
            .iter()
            .filter(|value| !value.is_empty() && !value.contains(['\n', '\r']))
            .cloned()
            .map(Choice::Value)
            .collect();
        if entries.is_empty() {
            return None;
        }
        entries.extend(keywords(null, default));
        let mut choices = Self {
            entries,
            boolean: false,
            named: false,
            seed: SharedString::default(),
            narrowed_by: SharedString::default(),
            shown: Vec::new(),
            highlight: None,
            closed: false,
            scroll: UniformListScrollHandle::new(),
        };
        choices.open(seed);
        Some(choices)
    }

    /// The list of a boolean column: `values` are its true and its false, in
    /// that order ([`Engine::boolean_values`](crate::db::Engine::boolean_values)).
    pub fn boolean(
        values: [&'static str; 2],
        null: bool,
        default: bool,
        seed: SharedString,
    ) -> Option<Self> {
        // A cell holding other text, as a SQLite column of `true` and `false`
        // stored as text does, keeps what is typed: an entry in its place
        // would put a second spelling in the column.
        let spelled_otherwise = !seed.is_empty() && seed.parse::<i64>().is_err();
        let choices = Self::new(&values.map(Into::into), null, default, seed)?;
        Some(Self {
            boolean: true,
            named: choices.highlight.is_some() || !spelled_otherwise,
            ..choices
        })
    }

    /// Offer `NULL` and `DEFAULT` as the column is now known to take them: a
    /// boolean's list can open on the result's type, before the structure
    /// says. What is highlighted stays so by value, and a list put away stays
    /// away.
    pub fn offer(&mut self, null: bool, default: bool) {
        let values = self
            .entries
            .iter()
            .take_while(|entry| matches!(entry, Choice::Value(_)))
            .count();
        if keywords(null, default).eq(self.entries[values..].iter().cloned()) {
            return;
        }
        let (picked, closed) = (self.picked().cloned(), self.closed);
        self.entries.truncate(values);
        self.entries.extend(keywords(null, default));
        self.show(&self.narrowed_by.clone());
        let kept = self
            .shown
            .iter()
            .copied()
            .find(|&i| picked.as_ref() == Some(&self.entries[i]));
        self.highlight = kept.or(self.highlight);
        self.closed = closed;
        self.reveal();
    }

    /// Show the whole list again, for an input that now holds `text`.
    pub fn open(&mut self, text: SharedString) {
        self.shown = (0..self.entries.len()).collect();
        self.highlight = self.exact(&text);
        self.narrowed_by = text.clone();
        self.seed = text;
        self.closed = false;
        self.reveal();
    }

    /// Put the list away until the input holds something else than `text`,
    /// what it holds now.
    pub fn close(&mut self, text: SharedString) {
        self.open(text);
        self.closed = true;
    }

    /// Narrow to `text`, what the input holds now. A change of text moves the
    /// highlight to the value it spells, or else to the best match that has a
    /// word starting with it. A looser match is listed and not highlighted:
    /// Enter writes what is highlighted, and `ay` is not `happy` asked for.
    /// Nothing is highlighted when the text is empty either: that matches
    /// everything, and Enter on a cleared input would write the first value.
    pub fn narrow(&mut self, text: &str) {
        if *self.narrowed_by != *text {
            self.show(text);
        }
    }

    fn show(&mut self, text: &str) {
        if *self.seed == *text {
            return self.open(self.seed.clone());
        }
        let query = Query::literal(text);
        let labels: Vec<_> = self.entries.iter().map(Choice::label).collect();
        let (values, keywords): (Vec<_>, Vec<_>) = labels
            .iter()
            .enumerate()
            .partition(|(i, _)| matches!(self.entries[*i], Choice::Value(_)));
        self.shown = Fuzzy::new()
            .rank(&query, values, |(_, label)| label.as_ref(), |_| &[])
            .into_iter()
            .map(|((i, _), _)| i)
            .collect();
        // `NULL` and `DEFAULT` are found by their start alone: matched as the
        // values are, `ul` would highlight `NULL` with no value to its name,
        // and Enter write that in the text's place. Last, or `n` would
        // highlight the shorter `NULL` over a value `neutral`; one typed in
        // full is asked for. Spaces alone count as nothing typed, as the
        // values take them, and any other space is part of the text.
        let typed = if query.is_empty() { "" } else { text };
        for (i, label) in keywords {
            if label.eq_ignore_ascii_case(typed) {
                self.shown.insert(0, i);
            } else if label
                .get(..typed.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(typed))
            {
                self.shown.push(i);
            }
        }
        self.highlight = self.exact(text).or_else(|| self.named_boolean(text));
        if let Some(exact) = self.highlight {
            self.shown.retain(|&i| i != exact);
            self.shown.insert(0, exact);
        } else if !query.is_empty() {
            // `n` alone is a false of its own on Postgres, so on a boolean it
            // is not `NULL` asked for.
            let is_no = self.boolean && typed.eq_ignore_ascii_case("n");
            self.highlight = self.shown.iter().copied().find(|&i| {
                starts_a_word(&labels[i], typed) && !(is_no && self.entries[i] == Choice::Null)
            });
        }
        self.narrowed_by = SharedString::from(text.to_string());
        self.closed = false;
        self.reveal();
    }

    fn exact(&self, text: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| matches!(entry, Choice::Value(value) if **value == *text))
    }

    /// The entry of a boolean's list that `text` starts the name of. Asked only
    /// of text typed: a cell opened on another spelling than the listed ones
    /// highlights nothing, or Enter on it unchanged would write one.
    fn named_boolean(&self, text: &str) -> Option<usize> {
        let text = text.to_ascii_lowercase();
        (self.named && !text.is_empty())
            .then(|| {
                ["true", "false"]
                    .iter()
                    .position(|name| name.starts_with(&text))
            })
            .flatten()
    }

    /// The entries to draw, in order, each with whether it is highlighted.
    fn shown(&self) -> impl Iterator<Item = (&Choice, bool)> {
        self.shown
            .iter()
            .map(|&i| (&self.entries[i], self.highlight == Some(i)))
    }

    pub fn is_shown(&self) -> bool {
        !self.closed && !self.shown.is_empty()
    }

    /// Move the highlight `by` entries along what is shown, stopping at
    /// either end. With nothing highlighted, down starts at the top and up at
    /// the bottom.
    pub fn step(&mut self, by: isize) {
        let Some(last) = self.shown.len().checked_sub(1) else {
            return;
        };
        let to = match self.highlighted_at() {
            Some(at) => at.saturating_add_signed(by).min(last),
            None if by < 0 => last,
            None => 0,
        };
        self.highlight = Some(self.shown[to]);
        self.reveal();
    }

    /// Highlight the `nth` entry shown, for a click on it.
    pub fn highlight(&mut self, nth: usize) {
        if let Some(&i) = self.shown.get(nth) {
            self.highlight = Some(i);
        }
    }

    /// What Enter writes: the highlighted entry, or `None` for the typed text.
    pub fn picked(&self) -> Option<&Choice> {
        self.highlight.map(|i| &self.entries[i])
    }

    fn highlighted_at(&self) -> Option<usize> {
        let highlight = self.highlight?;
        self.shown.iter().position(|&i| i == highlight)
    }

    /// Scroll to the highlight, or to the top where there is none.
    fn reveal(&self) {
        match self.highlighted_at() {
            Some(at) => self.scroll.scroll_to_item(at, ScrollStrategy::Nearest),
            None => self.scroll.scroll_to_item(0, ScrollStrategy::Top),
        }
    }
}

/// The entries after the values, where the column takes them.
fn keywords(null: bool, default: bool) -> impl Iterator<Item = Choice> {
    let null = null.then_some(Choice::Null);
    null.into_iter().chain(default.then_some(Choice::Default))
}

/// Whether a word of `label` starts with `typed`, whatever the case. A word
/// starts at the label's own start and after anything that is no letter or
/// digit, so `prog` starts one in `in_progress`. A space starts none past the
/// label's own start, or ` b` would ask for `a, b`.
fn starts_a_word(label: &str, typed: &str) -> bool {
    let (label, typed) = (label.to_lowercase(), typed.to_lowercase());
    let mut inside = false;
    label.char_indices().any(|(at, c)| {
        let starts = !std::mem::replace(&mut inside, c.is_alphanumeric());
        starts && (at == 0 || !c.is_whitespace()) && label[at..].starts_with(&typed)
    })
}

/// `label` as its row draws it, in parts, each with whether it is a mark: a
/// dot for every space at either end, since an enum can hold `ready` and
/// `ready `, or ` ` alone, whose rows would otherwise look the same or blank.
/// Drawn only; what is matched and written is the label.
fn marked_spaces(label: &str) -> impl Iterator<Item = (SharedString, bool)> + use<> {
    let rest = label.trim_start_matches(' ');
    let text = rest.trim_end_matches(' ');
    let dots = |count: usize| SharedString::from("\u{b7}".repeat(count));
    [
        (dots(label.len() - rest.len()), true),
        (SharedString::from(text.to_string()), false),
        (dots(rest.len() - text.len()), true),
    ]
    .into_iter()
    .filter(|(part, _)| !part.is_empty())
}

/// The list as a card floating at the bottom edge of the input it serves, or
/// above it where the window ends too soon: over the input it would hide the
/// text being typed. A child of the input's own box, which must be `relative`.
/// `on_pick` gets the position of the clicked entry among those shown, on mouse
/// down, before the input's blur would close what it was opened from.
pub fn list(
    choices: &Choices,
    text_size: f32,
    t: &Theme,
    on_pick: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_pick = Rc::new(on_pick);
    let row_height = text_size * 1.9;
    let t = *t;
    let entries: Rc<[(SharedString, bool, bool)]> = choices
        .shown()
        .map(|(choice, highlighted)| {
            let keyword = !matches!(choice, Choice::Value(_));
            (choice.label(), keyword, highlighted)
        })
        .collect();
    let count = entries.len();
    // ponytail: by characters, not by drawn width, so a label of wide letters
    // can be cut where a longer one of narrow letters fits. Measuring every
    // label is the cost the list exists to avoid; measure the few longest
    // if it shows.
    let widest = (0..count).max_by_key(|&nth| entries[nth].0.chars().count());
    // Only the entries in view are built: an enum can hold thousands, and a
    // frame is drawn for every key.
    let rows = uniform_list("choice-rows", count, move |range, _, _| {
        range
            .map(|nth| {
                let on_pick = on_pick.clone();
                let (label, keyword, highlighted) = entries[nth].clone();
                div()
                    .id(nth)
                    .debug_selector(|| format!("choice-{label}"))
                    .h(px(row_height))
                    // Each row is laid out on its own, so it is told to fill
                    // the list or it would be as wide as its label.
                    .w_full()
                    .flex()
                    .items_center()
                    .px(px(layout::SPACE_SM))
                    .rounded(px(layout::RADIUS_CONTROL))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_color(if keyword { t.text_muted } else { t.text })
                    .when(keyword, |row| row.italic())
                    .when(highlighted, |row| row.bg(t.selection))
                    .when(!highlighted, |row| row.hover(|row| row.bg(t.element_hover)))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        on_pick(&nth, window, cx);
                    })
                    .children(marked_spaces(&label).map(|(text, mark)| {
                        div()
                            .flex_none()
                            .when(mark, |part| part.text_color(t.text_muted))
                            .child(text)
                    }))
            })
            .collect::<Vec<_>>()
    })
    .with_sizing_behavior(ListSizingBehavior::Infer)
    .with_width_from_item(widest)
    .track_scroll(&choices.scroll)
    .h(px(row_height * VISIBLE.min(count as f32)));
    let card = raised_card(
        div()
            .id("choices")
            // The card's own: a press on its padding would otherwise reach what
            // is under it, or take the keyboard off the input.
            .occlude()
            .on_any_mouse_down(|_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
            })
            .p(px(layout::SPACE_XS))
            .flex()
            .flex_col()
            .rounded(px(layout::RADIUS_CONTROL))
            .text_size(px(text_size))
            .child(rows),
        t,
    );
    under_input(
        move |input, widest| {
            card.min_w(input.max(px(MIN_WIDTH)))
                .max_w(widest)
                .into_any_element()
        },
        |_, _| {},
    )
}

/// A card floating at the bottom edge of the input it serves, or above it, as
/// [`top`] decides. `card` is built for the input's width and the most the
/// window has room for. A child of the input's own box, which must be
/// `relative`. `clipped` is told instead where the input is scrolled out of
/// sight and no card is drawn.
pub fn under_input(
    card: impl FnOnce(Pixels, Pixels) -> AnyElement + 'static,
    clipped: impl FnOnce(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    canvas(
        move |input, window, cx| {
            // Scrolled out of its panel: the card is clipped by nothing, and
            // would float over whatever is there.
            if !window.content_mask().bounds.intersects(&input) {
                clipped(window, cx);
                return;
            }
            let margin = px(layout::SPACE_SM);
            let viewport = window.viewport_size();
            let mut card = card(input.size.width, viewport.width - margin * 2.);
            let size = card.layout_as_root(AvailableSpace::min_size(), window, cx);
            let y = top(input, size.height, viewport.height - margin, margin);
            let x = input
                .left()
                .min(viewport.width - margin - size.width)
                .max(margin);
            window.defer_draw(card, point(x, y), 0, None);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Where a list of `height` starts: under `input`, or ending at its top where
/// the room between `first` and `last` is only there.
fn top(input: Bounds<Pixels>, height: Pixels, last: Pixels, first: Pixels) -> Pixels {
    let above = input.top() - height;
    if input.bottom() + height > last && above >= first {
        above
    } else {
        input.bottom()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_goes_above_its_input_only_where_it_fits_there_and_not_below() {
        let at = |y: f32| Bounds::new(point(px(0.), px(y)), gpui::size(px(100.), px(20.)));
        let starts = |y| top(at(y), px(100.), px(292.), px(8.));
        assert_eq!(starts(50.), px(70.));
        assert_eq!(starts(200.), px(100.));
        // Room at neither end: under it, over the window's edge.
        assert_eq!(top(at(100.), px(200.), px(292.), px(8.)), px(120.));
    }

    fn moods(seed: &str) -> Choices {
        let values = ["sad", "ok", "happy"].map(SharedString::from);
        Choices::new(&values, true, false, seed.into()).unwrap()
    }

    fn labels(choices: &Choices) -> Vec<SharedString> {
        choices.shown().map(|(choice, _)| choice.label()).collect()
    }

    #[test]
    fn the_whole_list_shows_until_typed_into_and_then_narrows_to_the_best_match() {
        let mut choices = moods("ok");
        choices.narrow("ok");
        assert_eq!(labels(&choices), ["sad", "ok", "happy", "NULL"]);
        assert_eq!(choices.picked(), Some(&Choice::Value("ok".into())));

        choices.narrow("ha");
        assert_eq!(labels(&choices), ["happy"]);
        assert_eq!(choices.picked(), Some(&Choice::Value("happy".into())));

        choices.narrow("nu");
        assert_eq!(choices.picked(), Some(&Choice::Null));
    }

    #[test]
    fn a_keyword_ranks_under_the_values_unless_typed_in_full() {
        let values = ["neutral", "nullable", "delivered"].map(SharedString::from);
        let mut choices = Choices::new(&values, true, true, "".into()).unwrap();
        for (typed, picked) in [
            ("n", Choice::Value("neutral".into())),
            ("nul", Choice::Value("nullable".into())),
            ("null", Choice::Null),
            ("de", Choice::Value("delivered".into())),
            ("def", Choice::Default),
        ] {
            choices.narrow(typed);
            assert_eq!(choices.picked(), Some(&picked), "{typed}");
        }
    }

    #[test]
    fn a_keyword_is_found_by_its_start_and_not_by_letters_scattered_in_it() {
        let values = ["sad", "ok", "happy"].map(SharedString::from);
        let mut choices = Choices::new(&values, true, true, "".into()).unwrap();
        for typed in ["ul", "ll", "eat", "dealt", "nulls"] {
            choices.narrow(typed);
            assert!(!choices.is_shown(), "{typed}");
            assert_eq!(choices.picked(), None, "{typed}");
        }
        choices.narrow("D");
        assert_eq!(labels(&choices), ["sad", "DEFAULT"]);
        assert_eq!(choices.picked(), Some(&Choice::Default));
    }

    #[test]
    fn only_a_match_from_the_start_of_a_word_is_highlighted() {
        let values = [
            "happy",
            "in_progress",
            "re-opened",
            "Done",
            "nonprogressive",
        ];
        let values = values.map(SharedString::from);
        let mut choices = Choices::new(&values, false, false, "".into()).unwrap();
        // Listed, for the arrows or a click, and Enter writes the text.
        choices.narrow("ay");
        assert_eq!(labels(&choices), ["happy"]);
        assert_eq!(choices.picked(), None);
        for (typed, picked) in [
            ("HAP", "happy"),
            ("prog", "in_progress"),
            ("in_pro", "in_progress"),
            ("open", "re-opened"),
            ("do", "Done"),
        ] {
            choices.narrow(typed);
            assert_eq!(
                choices.picked(),
                Some(&Choice::Value(picked.into())),
                "{typed}"
            );
        }
        // Whichever ranks first, the one a word of which it starts.
        choices.narrow("pr");
        assert_eq!(labels(&choices).len(), 2);
        assert_eq!(choices.picked(), Some(&Choice::Value("in_progress".into())));
    }

    #[test]
    fn typed_text_nothing_matches_is_what_enter_writes() {
        let mut choices = moods("ok");
        choices.narrow("zzz");
        assert!(!choices.is_shown());
        assert_eq!(choices.picked(), None);
    }

    #[test]
    fn a_cleared_input_highlights_nothing() {
        for cleared in ["", "  "] {
            let mut choices = moods("ok");
            choices.narrow(cleared);
            assert_eq!(labels(&choices), ["sad", "ok", "happy", "NULL"]);
            assert_eq!(choices.picked(), None);
        }
    }

    #[test]
    fn text_that_spells_a_value_highlights_it_whatever_else_matches() {
        let values = ["not ok", "OK", "ok", "!ok", "a\\ b", "null"].map(SharedString::from);
        let mut choices = Choices::new(&values, true, false, "OK".into()).unwrap();
        for value in &values[1..] {
            choices.narrow("x");
            choices.narrow(value);
            assert_eq!(choices.picked(), Some(&Choice::Value(value.clone())));
        }
        // Back at what the input opened with, by way of something else.
        choices.narrow("O");
        choices.narrow("OK");
        assert_eq!(choices.picked(), Some(&Choice::Value("OK".into())));
        assert_eq!(labels(&choices).len(), 7);
    }

    #[test]
    fn typed_text_is_not_read_as_search_syntax() {
        for typed in ["!x", "'ok", "^ok", "ok$"] {
            let mut choices = moods("");
            choices.narrow(typed);
            assert_eq!(choices.picked(), None, "{typed}");
        }
    }

    /// Enter would write the entry in the text's place, and the text is
    /// another value.
    #[test]
    fn a_space_typed_around_a_match_keeps_it_from_being_highlighted() {
        let values = ["ok", "happy", "not ok"].map(SharedString::from);
        let mut choices = Choices::new(&values, true, true, "".into()).unwrap();
        for typed in ["ha ", " ha", " nul", "nul ", " null", "null ", " def"] {
            choices.narrow(typed);
            assert!(!choices.is_shown(), "{typed:?}");
            assert_eq!(choices.picked(), None, "{typed:?}");
        }
        choices.narrow("not o");
        assert_eq!(choices.picked(), Some(&Choice::Value("not ok".into())));

        let mut choices = Choices::new(&["a, b".into()], false, false, "".into()).unwrap();
        choices.narrow(" b");
        assert_eq!(choices.picked(), None);
        choices.narrow("b");
        assert_eq!(choices.picked(), Some(&Choice::Value("a, b".into())));
    }

    #[test]
    fn values_that_differ_by_the_spaces_around_them_are_drawn_apart() {
        for (label, drawn) in [
            ("ready", vec![("ready", false)]),
            ("ready ", vec![("ready", false), ("·", true)]),
            ("  not ok", vec![("··", true), ("not ok", false)]),
            (" ", vec![("·", true)]),
            ("  ", vec![("··", true)]),
        ] {
            let parts: Vec<_> = marked_spaces(label).collect();
            let parts: Vec<_> = parts.iter().map(|(text, mark)| (&**text, *mark)).collect();
            assert_eq!(parts, drawn, "{label:?}");
        }
    }

    #[test]
    fn a_closed_list_opens_again_when_the_text_changes() {
        let mut choices = moods("");
        choices.close("ok".into());
        choices.narrow("ok");
        assert!(!choices.is_shown());
        choices.narrow("o");
        assert!(choices.is_shown());
    }

    #[test]
    fn the_highlight_steps_within_the_list_and_starts_at_an_end_from_nowhere() {
        let mut choices = moods("");
        assert_eq!(choices.picked(), None);
        choices.step(1);
        assert_eq!(choices.picked(), Some(&Choice::Value("sad".into())));
        choices.step(-1);
        assert_eq!(choices.picked(), Some(&Choice::Value("sad".into())));
        choices.step(10);
        assert_eq!(choices.picked(), Some(&Choice::Null));

        let mut choices = moods("");
        choices.step(-1);
        assert_eq!(choices.picked(), Some(&Choice::Null));
    }

    #[test]
    fn a_value_of_several_lines_is_not_offered() {
        let values = ["a\nb", "c\rd", "ab"].map(SharedString::from);
        let choices = Choices::new(&values, false, false, "".into()).unwrap();
        assert_eq!(labels(&choices), ["ab"]);
    }

    #[test]
    fn a_booleans_name_highlights_its_entry_however_it_is_spelled() {
        for [yes, no] in [["t", "f"], ["true", "false"], ["1", "0"]] {
            let mut choices = Choices::boolean([yes, no], true, true, no.into()).unwrap();
            let value = |value: &'static str| Some(Choice::Value(value.into()));
            assert_eq!(choices.picked().cloned(), value(no));
            for (typed, picked) in [
                ("t", value(yes)),
                ("TRUE", value(yes)),
                ("fal", value(no)),
                ("false", value(no)),
                (yes, value(yes)),
                ("n", None),
                ("N", None),
                ("nu", Some(Choice::Null)),
                ("d", Some(Choice::Default)),
                ("5", None),
                ("10", None),
                ("truest", None),
                ("", None),
            ] {
                choices.narrow(typed);
                assert_eq!(choices.picked().cloned(), picked, "{typed} of {yes}");
            }
        }
    }

    /// Enter on it unchanged would write the entry over the stored text.
    #[test]
    fn a_boolean_cell_opened_on_another_spelling_highlights_nothing() {
        let mut choices = Choices::boolean(["1", "0"], true, false, "true".into()).unwrap();
        choices.narrow("true");
        assert_eq!(choices.picked(), None);
        assert!(choices.is_shown());
        // Nor is another value typed over it turned into an entry.
        for typed in ["false", "n"] {
            choices.narrow(typed);
            assert_eq!(choices.picked(), None, "{typed}");
        }

        // A number is no spelling of its own: a `tinyint(1)` can hold 2.
        let mut choices = Choices::boolean(["1", "0"], true, false, "2".into()).unwrap();
        assert_eq!(choices.picked(), None);
        choices.narrow("true");
        assert_eq!(choices.picked(), Some(&Choice::Value("1".into())));
    }

    #[test]
    fn a_column_with_no_values_offers_no_list() {
        assert!(Choices::new(&[], true, true, "".into()).is_none());
        assert!(Choices::new(&["".into()], true, true, "".into()).is_none());
    }

    /// The structure can land under an open list.
    #[test]
    fn a_list_offers_the_keywords_the_column_turns_out_to_take() {
        let open = |typed: &str| {
            let mut choices = Choices::boolean(["t", "f"], true, false, "t".into()).unwrap();
            choices.narrow(typed);
            choices
        };

        let mut choices = open("nu");
        assert_eq!(choices.picked(), Some(&Choice::Null));
        choices.offer(false, true);
        assert_eq!(choices.picked(), None);
        assert!(!choices.is_shown());

        let mut choices = open("def");
        assert_eq!(choices.picked(), None);
        choices.offer(false, true);
        assert_eq!(choices.picked(), Some(&Choice::Default));

        // The entry the arrows are on, whatever the text spells.
        let mut choices = open("t");
        choices.step(1);
        assert_eq!(choices.picked(), Some(&Choice::Value("f".into())));
        choices.offer(false, true);
        assert_eq!(choices.picked(), Some(&Choice::Value("f".into())));

        let mut choices = open("t");
        choices.close("t".into());
        choices.offer(false, true);
        assert!(!choices.is_shown());
    }
}
