//! The calendar and time field offered under an input that edits a date, a time
//! of day or both.
//!
//! The input stays the value, as it does over a list of choices
//! (`choices.rs`): the card follows the text, and a pick replaces only the part
//! it picks, so an offset survives it. Text the card cannot read (`infinity`,
//! a BC date, MySQL's `838:59:59`) is left alone until something is picked over
//! it. One card behind the grid's cell, the row panel and the New row form.

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, Weekday};
use gpui::{
    AnyElement, App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, SharedString, Styled, Subscription, Window,
    div, prelude::FluentBuilder, px,
};
use gpui_base::actions::{
    SelectFirst, SelectLast, SelectNextColumn, SelectPageDown, SelectPageUp, SelectPrevColumn,
};
use gpui_component::{
    Sizable,
    calendar::{Calendar, CalendarEvent, CalendarState, Date},
    time_field::{HourCycle, TimeField, TimeFieldEvent, TimeFieldState, TimePrecision},
};

use crate::{
    actions::{CopySelection, EditCell, ImportRowsFromClipboard, SetNull, ShowEditor},
    db::Temporal,
    theme::{Theme, layout},
    ui::{Control, Tone, button, raised_card},
};

/// What the input's owner does for the card, which holds no input of its own.
pub enum DateCardEvent {
    /// Put this text in the input.
    Picked(SharedString),
    /// Enter in the time field: what it is in the input.
    Entered,
    /// Give the input the keyboard, which the time field had.
    Left,
}

pub struct DateCard {
    kind: Temporal,
    /// What the input holds, as last read or picked.
    text: SharedString,
    calendar: Entity<CalendarState>,
    time: Entity<TimeFieldState>,
    /// A time was set with no day to put it beside: it goes in with the day,
    /// picked or typed.
    waiting: bool,
    /// A dialog took the keyboard off the time field, which has it again as
    /// soon as the card is back: see [`Self::interrupt`].
    interrupted: bool,
    /// Put away by Escape or Enter, until the text changes or the input is
    /// entered again.
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DateCardEvent> for DateCard {}

impl DateCard {
    /// The card for an input that holds `text`.
    pub fn new(
        kind: Temporal,
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let calendar = cx.new(|cx| CalendarState::new(window, cx));
        let time = cx.new(|cx| {
            TimeFieldState::new(window, cx)
                .precision(TimePrecision::Second)
                .hour_cycle(HourCycle::H23)
        });
        let subscriptions = vec![
            cx.subscribe(&calendar, |card, _, event: &CalendarEvent, cx| {
                let CalendarEvent::Selected(date) = event;
                if let Some(date) = date.start() {
                    let time = card.time.read(cx).time();
                    card.pick(with_date(card.kind, &card.text, date, time), cx);
                }
            }),
            cx.subscribe(&time, |card, _, event: &TimeFieldEvent, cx| {
                let TimeFieldEvent::Change(time) = event;
                match with_time(card.kind, &card.text, *time) {
                    Some(text) => card.pick(text, cx),
                    // Rather than the card guessing at today.
                    None => card.waiting = *time != NaiveTime::MIN,
                }
            }),
            cx.observe(&calendar, |_, _, cx| cx.notify()),
            cx.observe(&time, |_, _, cx| cx.notify()),
        ];
        let mut card = Self {
            kind,
            text: SharedString::default(),
            calendar,
            time,
            waiting: false,
            interrupted: false,
            closed: false,
            _subscriptions: subscriptions,
        };
        card.follow(&text, window, cx);
        card
    }

    fn pick(&mut self, text: String, cx: &mut Context<Self>) {
        self.text = text.into();
        self.waiting = false;
        cx.emit(DateCardEvent::Picked(self.text.clone()));
        cx.notify();
    }

    /// Show what the input holds now. Text that cannot be read leaves the card
    /// where it was: half a date typed is on its way to being one.
    pub fn follow(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if *self.text == *text {
            return;
        }
        self.text = SharedString::from(text.to_string());
        self.closed = false;
        self.show_text(window, cx);
    }

    fn show_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (date, time) = match Parts::read(self.kind, &self.text) {
            Some(parts) => (parts.date, parts.time),
            None if self.text.is_empty() => (None, None),
            None => return,
        };
        self.waiting &= time.is_none();
        let time = time.or_else(|| self.waiting.then(|| self.time.read(cx).time()));
        self.show(date, time, window, cx);
    }

    /// What the input's `text` is taken as: with the time that waited for the
    /// day in it, which the card shows and the text does not say. Added as the
    /// text is taken and not as the day is typed, since a time can be typed
    /// after it.
    pub fn taken(&self, text: SharedString, cx: &App) -> SharedString {
        let timeless = || Parts::read(self.kind, &text).is_some_and(|parts| parts.time.is_none());
        if !self.waiting || self.closed || !timeless() {
            return text;
        }
        with_time(self.kind, &text, self.time.read(cx).time()).map_or(text, Into::into)
    }

    /// The value was replaced: a time that waited was not for that one.
    /// Nor is it left in the time field, where a day picked next would take it.
    pub fn forget_time(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.waiting) {
            // First, since text that cannot be read shows nothing.
            self.time
                .update(cx, |state, cx| state.set_time(NaiveTime::MIN, window, cx));
            self.show_text(window, cx);
        }
    }

    /// Put what `text` is taken as in the input, where that is not `text`.
    pub fn settle(&mut self, text: SharedString, cx: &mut Context<Self>) {
        let taken = self.taken(text.clone(), cx);
        if taken != text {
            self.pick(taken.into(), cx);
        }
    }

    fn show(
        &mut self,
        date: Option<NaiveDate>,
        time: Option<NaiveTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.calendar.update(cx, |state, cx| {
            state.set_date(Date::Single(date), window, cx)
        });
        self.time.update(cx, |state, cx| {
            state.set_time(time.unwrap_or(NaiveTime::MIN), window, cx)
        });
    }

    fn pick_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Local::now().fixed_offset();
        self.show(Some(now.date_naive()), Some(now.time()), window, cx);
        self.pick(now_text(self.kind, &self.text, now), cx);
    }

    /// Enter in the time field. An empty time column takes the time shown, the
    /// midnight the field starts on included, which no change of it ever says.
    /// A time still waiting keeps the card open, or it would be lost with it.
    fn enter(&mut self, cx: &mut Context<Self>) {
        let empty = matches!(self.kind, Temporal::Time { .. }) && self.text.is_empty();
        if empty || self.waiting {
            let time = self.time.read(cx).time();
            let Some(text) = with_time(self.kind, &self.text, time) else {
                return;
            };
            self.pick(text, cx);
        }
        cx.emit(DateCardEvent::Entered);
    }

    /// The input was entered: show the card.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closed = false;
        if std::mem::take(&mut self.interrupted) {
            self.time_focus(cx).focus(window, cx);
        } else {
            // A time forgotten since is not the text's to show.
            self.show_text(window, cx);
        }
    }

    /// A dialog has the keyboard the time field had. The card is not drawn
    /// under it, so the keyboard comes back to the input, and from there here:
    /// the next digit is the time's and not the text's.
    pub fn interrupt(&mut self) {
        self.interrupted = true;
    }

    /// Put the card away. The keyboard goes back to the input if the time
    /// field has it, or the window would be left with none. A time waiting
    /// beside a day the text has by now was not wanted.
    pub fn close(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.closed = true;
        self.waiting &= Parts::read(self.kind, &self.text).is_none();
        if self.has_focus(window, cx) {
            cx.emit(DateCardEvent::Left);
        }
        cx.notify();
    }

    pub fn is_shown(&self) -> bool {
        !self.closed
    }

    /// Whether the time field has the keyboard. The input does not then, and is
    /// still the one being edited.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.time_focus(cx).is_focused(window)
    }

    pub fn time_focus(&self, cx: &App) -> FocusHandle {
        self.time.focus_handle(cx)
    }
}

/// Whether a field's `card` has the keyboard, where it has a card.
pub fn holds_keyboard(card: &Option<Entity<DateCard>>, window: &Window, cx: &App) -> bool {
    card.as_ref()
        .is_some_and(|card| card.read(cx).has_focus(window, cx))
}

/// `text`, what the input over `card` holds, as it is taken: see
/// [`DateCard::taken`].
pub fn taken(card: &Option<Entity<DateCard>>, text: SharedString, cx: &App) -> SharedString {
    match card {
        Some(card) => card.read(cx).taken(text, cx),
        None => text,
    }
}

/// `card` under the input it serves, as [`crate::choices::list`] is.
pub fn under_input(card: &Entity<DateCard>, t: &Theme, cx: &App) -> impl IntoElement + use<> {
    let this = card.read(cx);
    let (kind, calendar, time) = (this.kind, this.calendar.clone(), this.time.clone());
    let (card, t) = (card.clone(), *t);
    let undrawn = card.clone();
    let draw = move |_, widest| -> AnyElement {
        let [escape, edit_cell, key, next, previous, now] = std::array::from_fn(|_| card.clone());
        let leave = |card: &Entity<DateCard>, cx: &mut App| {
            cx.stop_propagation();
            card.update(cx, |_, cx| cx.emit(DateCardEvent::Left));
        };
        let enter = |card: &Entity<DateCard>, cx: &mut App| {
            cx.stop_propagation();
            card.update(cx, |card, cx| card.enter(cx));
        };
        raised_card(
            div()
                .id("date-card")
                .debug_selector(|| "date-card".into())
                .occlude()
                // Ahead of the calendar, whose own focus handle would take the
                // keyboard off the input. The time field takes it all the same:
                // it asks for it by name.
                .capture_any_mouse_down(|_, window, _| window.prevent_default())
                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                // The keys of the time field on their way out of it. `escape`
                // is Dismiss, which is unscoped and would close the form or
                // drop the row the card is part of.
                .on_action(move |_: &ShowEditor, window, cx| {
                    cx.stop_propagation();
                    escape.update(cx, |card, cx| card.close(window, cx));
                })
                // Enter is a binding of the table's in a cell and a bare key
                // anywhere else.
                .on_action(move |_: &EditCell, _, cx| enter(&edit_cell, cx))
                .on_key_down(move |event, _, cx| {
                    if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                        enter(&key, cx);
                    }
                })
                // Tab past either end of the time field.
                .on_action(move |_: &SelectNextColumn, _, cx| leave(&next, cx))
                .on_action(move |_: &SelectPrevColumn, _, cx| leave(&previous, cx))
                // The table's keys, which an input has uses of its own for and
                // the time field has not: they would move the ring off the
                // edit, or write over it.
                .on_action(|_: &SelectFirst, _, _| {})
                .on_action(|_: &SelectLast, _, _| {})
                .on_action(|_: &SelectPageUp, _, _| {})
                .on_action(|_: &SelectPageDown, _, _| {})
                .on_action(|_: &SetNull, _, _| {})
                .on_action(|_: &CopySelection, _, _| {})
                .on_action(|_: &ImportRowsFromClipboard, _, _| {})
                .max_w(widest)
                .p(px(layout::SPACE_SM))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(layout::SPACE_SM))
                .rounded(px(layout::RADIUS_CONTROL))
                .when(!matches!(kind, Temporal::Time { .. }), |card| {
                    card.child(
                        div().debug_selector(|| "date-card-calendar".into()).child(
                            Calendar::new(&calendar)
                                .first_day_of_week(Weekday::Mon)
                                .small()
                                // The card is its frame.
                                .border_0()
                                .p_0(),
                        ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .when(kind != Temporal::Date, |row| {
                            row.child(
                                div()
                                    .debug_selector(|| "date-card-time".into())
                                    .child(TimeField::new(&time).small()),
                            )
                        })
                        .child(
                            div().debug_selector(|| "date-card-now".into()).child(
                                button(
                                    "date-card-now",
                                    if kind == Temporal::Date {
                                        crate::i18n::t("date_card.today")
                                    } else {
                                        crate::i18n::t("date_card.now")
                                    },
                                    Tone::Quiet,
                                    Control::Compact,
                                    t,
                                )
                                .tab_stop(false)
                                .on_click(move |_, window, cx| {
                                    now.update(cx, |card, cx| card.pick_now(window, cx));
                                }),
                            ),
                        ),
                ),
            t,
        )
        .into_any_element()
    };
    // Not drawn, the time field is in no dispatch path, and a window with the
    // keyboard there has no working key.
    crate::choices::under_input(draw, move |window, cx| {
        if undrawn.read(cx).has_focus(window, cx) {
            window.defer(cx, move |_, cx| {
                undrawn.update(cx, |_, cx| cx.emit(DateCardEvent::Left));
            });
        }
    })
}

/// A value the card can read, in the parts a pick replaces one of.
struct Parts<'a> {
    date: Option<NaiveDate>,
    time: Option<NaiveTime>,
    /// Between the date and the time: `T` or a space.
    separator: &'a str,
    /// After the time, the space some servers put before it included.
    offset: &'a str,
}

/// A date's length as every driver writes one: `2024-01-31`.
const DATE: usize = 10;

impl<'a> Parts<'a> {
    fn read(kind: Temporal, text: &'a str) -> Option<Self> {
        let (date, separator, rest) = match kind {
            Temporal::Time { .. } => (None, "", text),
            Temporal::Date | Temporal::DateTime { .. } => {
                let (date, rest) = text.split_at_checked(DATE)?;
                let date = read_date(date)?;
                let (separator, rest) = rest.split_at_checked(1).unwrap_or(("", rest));
                if !matches!(separator, "" | " " | "T" | "t") {
                    return None;
                }
                (Some(date), separator, rest)
            }
        };
        let end = rest
            .find(|c: char| !matches!(c, '0'..='9' | ':' | '.'))
            .unwrap_or(rest.len());
        let (clock, offset) = rest.split_at(end);
        let time = match clock {
            "" if date.is_some() && offset.is_empty() => None,
            _ => Some(read_time(clock)?),
        };
        is_offset(offset).then_some(Self {
            date,
            time,
            separator,
            offset,
        })
    }
}

fn read_date(text: &str) -> Option<NaiveDate> {
    // chrono alone would take a sign, spaces and single digits.
    let shaped = text.bytes().enumerate().all(|(i, byte)| match i {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    });
    shaped
        .then(|| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
        .flatten()
}

fn read_time(text: &str) -> Option<NaiveTime> {
    ["%H:%M:%S%.f", "%H:%M"]
        .iter()
        .find_map(|format| NaiveTime::parse_from_str(text, format).ok())
}

fn is_offset(text: &str) -> bool {
    let text = text.trim_start();
    matches!(text, "" | "Z" | "z")
        || text
            .strip_prefix(['+', '-'])
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            && text[1..].bytes().all(|b| b.is_ascii_digit() || b == b':')
}

/// `text` moved to `date`. Where it holds no date yet, `time` goes with it if
/// the column has one, and to a date alone if one was set.
fn with_date(kind: Temporal, text: &str, date: NaiveDate, time: NaiveTime) -> String {
    let date = date.format("%Y-%m-%d");
    match Parts::read(kind, text) {
        Some(parts) if parts.time.is_some() || time == NaiveTime::MIN => {
            format!("{date}{}", &text[DATE..])
        }
        _ if matches!(kind, Temporal::DateTime { .. }) => {
            format!("{date} {}", time.format("%H:%M:%S"))
        }
        _ => date.to_string(),
    }
}

/// `text` moved to `time`, the fraction of the old one gone with it. `None`
/// where the column needs a date and `text` has none.
fn with_time(kind: Temporal, text: &str, time: NaiveTime) -> Option<String> {
    let time = time.format("%H:%M:%S");
    match (kind, Parts::read(kind, text)) {
        (Temporal::Time { .. }, parts) => {
            Some(format!("{time}{}", parts.map_or("", |parts| parts.offset)))
        }
        (_, None) => None,
        (_, Some(parts)) => {
            let separator = match parts.separator {
                "" => " ",
                separator => separator,
            };
            Some(format!(
                "{}{separator}{time}{}",
                &text[..DATE],
                parts.offset
            ))
        }
    }
}

/// `now` as the column takes it, in place of `text`. The offset goes with it
/// where the type takes one or `text` had one; a column without gets the
/// user's own clock: nothing says which zone it is kept in, but for
/// ClickHouse's `DateTime('UTC')`, whose zone is not read here.
fn now_text(kind: Temporal, text: &str, now: DateTime<FixedOffset>) -> String {
    let old = Parts::read(kind, text);
    let (separator, offset) = old.map_or(("", ""), |parts| (parts.separator, parts.offset));
    let separator = if separator.is_empty() { " " } else { separator };
    let offset = |zoned| match zoned || !offset.is_empty() {
        true => now.format("%:z").to_string(),
        false => String::new(),
    };
    let (date, time) = (now.format("%Y-%m-%d"), now.format("%H:%M:%S"));
    match kind {
        Temporal::Date => date.to_string(),
        Temporal::Time { zoned } => format!("{time}{}", offset(zoned)),
        Temporal::DateTime { zoned } => format!("{date}{separator}{time}{}", offset(zoned)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: Temporal = Temporal::Time { zoned: false };
    const BOTH: Temporal = Temporal::DateTime { zoned: false };

    #[test]
    fn now_carries_its_offset_only_where_the_column_or_the_value_has_one() {
        let now = DateTime::parse_from_rfc3339("2025-07-09T00:08:09.75+05:30").unwrap();
        let (time_tz, both_tz) = (
            Temporal::Time { zoned: true },
            Temporal::DateTime { zoned: true },
        );
        for (kind, text, expected) in [
            (Temporal::Date, "", "2025-07-09"),
            (TIME, "", "00:08:09"),
            (time_tz, "", "00:08:09+05:30"),
            (BOTH, "", "2025-07-09 00:08:09"),
            (both_tz, "", "2025-07-09 00:08:09+05:30"),
            (both_tz, "infinity", "2025-07-09 00:08:09+05:30"),
            (BOTH, "2024-02-29T12:34:56.5", "2025-07-09T00:08:09"),
            (BOTH, "2024-02-29T12:34:56Z", "2025-07-09T00:08:09+05:30"),
        ] {
            assert_eq!(now_text(kind, text, now), expected, "{kind:?} {text}");
        }
    }

    fn day(text: &str) -> NaiveDate {
        read_date(text).unwrap()
    }

    fn at(text: &str) -> NaiveTime {
        read_time(text).unwrap()
    }

    #[test]
    fn a_picked_day_replaces_the_date_and_nothing_after_it() {
        let moved = |kind, text| with_date(kind, text, day("2025-12-01"), at("08:30:00"));
        for (text, expected) in [
            ("2024-02-29 12:34:56.789", "2025-12-01 12:34:56.789"),
            ("2024-02-29 12:34:56+05:30", "2025-12-01 12:34:56+05:30"),
            (
                "2024-02-29 12:34:56.5 -07:00",
                "2025-12-01 12:34:56.5 -07:00",
            ),
            ("2024-02-29T12:34:56Z", "2025-12-01T12:34:56Z"),
            ("2024-02-29", "2025-12-01 08:30:00"),
            ("", "2025-12-01 08:30:00"),
            ("infinity", "2025-12-01 08:30:00"),
        ] {
            assert_eq!(moved(BOTH, text), expected, "{text}");
        }
        let midnight = with_date(BOTH, "2024-02-29", day("2025-12-01"), NaiveTime::MIN);
        assert_eq!(midnight, "2025-12-01");
        assert_eq!(moved(Temporal::Date, "2024-02-29"), "2025-12-01");
        assert_eq!(moved(Temporal::Date, ""), "2025-12-01");
    }

    #[test]
    fn a_changed_time_keeps_the_date_and_the_offset() {
        let moved = |kind, text| with_time(kind, text, at("08:30:00"));
        for (text, expected) in [
            ("2024-02-29 12:34:56.789+02", Some("2024-02-29 08:30:00+02")),
            ("2024-02-29T12:34:56", Some("2024-02-29T08:30:00")),
            ("2024-02-29", Some("2024-02-29 08:30:00")),
            ("", None),
            ("infinity", None),
        ] {
            assert_eq!(moved(BOTH, text).as_deref(), expected, "{text}");
        }
        for (text, expected) in [
            ("12:34:56.789-03", "08:30:00-03"),
            ("12:34", "08:30:00"),
            ("", "08:30:00"),
        ] {
            assert_eq!(moved(TIME, text).as_deref(), Some(expected), "{text}");
        }
    }

    #[test]
    fn text_that_is_not_a_plain_date_or_time_is_not_read() {
        for text in [
            "2024-02-30",
            "0044-03-15 BC",
            "0044-03-15 12:00:00 BC",
            "12024-01-01",
            "0000-00-00 00:00:00",
            "2024-1-2",
            "2024-02-29+",
            "2024-02-29 12:00:00 +",
            "1709211909",
            "é024-02-29",
        ] {
            assert!(Parts::read(BOTH, text).is_none(), "{text}");
        }
        for text in ["838:59:59", "-12:00:00", "24:00:00", "2024-02-29", ""] {
            assert!(Parts::read(TIME, text).is_none(), "{text}");
        }
    }
}
