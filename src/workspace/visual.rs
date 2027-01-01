//! A dashboard describes views of the result already in memory. JSON and
//! Luau pass the same type and column checks before any renderer sees them.

use crate::{
    db::Column,
    theme::{Theme, color::contrast_ratio},
};
use mlua::chunk::Compiler;
pub(super) mod controls;
pub(super) mod drawing;
pub(super) mod script;
use crate::db;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use std::sync::Arc;

pub(super) use crate::agent::tools::{
    MAX_DASHBOARD_DATASETS as MAX_DATASETS, MAX_DASHBOARD_SOURCE as MAX_SOURCE,
};
// Each card adds a separate projection on every filter change. Exercise the
// ceiling with benchmark_full_board, including cards beyond the viewport.
const MAX_CARDS: usize = 36;
// Keep labels usable in the tab strip, card headings and saved-board list.
const MAX_TITLE: usize = 100;

pub(super) const LUA_EXAMPLE: &str = r#"return dashboard {
    title = "Overview",
    filter = 0,
    cards = {
        kpi { title = "Rows", aggregate = "count" },
        bar { title = "Rows by category", x = 0, aggregate = "count" },
        data_table { title = "Details", wide = true },
    },
}"#;

#[derive(Clone, Copy, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Tone {
    #[default]
    Accent,
    Positive,
    Warning,
    Danger,
}

impl Tone {
    pub(super) fn apply(self, mut t: Theme) -> Theme {
        t.accent = match self {
            Self::Accent => t.accent,
            Self::Positive => t.success,
            Self::Warning => t.syntax_number,
            Self::Danger => t.danger,
        };
        // Imported theme tokens are not necessarily suitable for filled
        // controls. Move toward the theme's text only as far as necessary.
        t.accent = (0..=20)
            .map(|step| t.text.over(t.accent, step as f32 / 20.))
            .find(|&ink| contrast_ratio(ink, t.bg) >= 4.5 && contrast_ratio(ink, t.panel) >= 4.5)
            .unwrap_or(t.text);
        t.on_accent = t.bg;
        t
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Filter {
    pub dataset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Board {
    #[serde(default)]
    pub tone: Tone,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<usize>,
    #[serde(default = "animate_by_default", skip_serializing_if = "is_enabled")]
    pub animate: bool,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Card {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    pub title: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "is_primary")]
    pub dataset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denominator: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<usize>,
    #[serde(default, skip_serializing_if = "Format::is_default")]
    pub format: Format,
    #[serde(default)]
    pub aggregate: Aggregate,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relative: bool,
    #[serde(default)]
    pub wide: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stacked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip)]
    pub shapes: Option<Arc<[drawing::Shape]>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Text,
    Section,
    Draw,
    Kpi,
    Bar,
    Line,
    Scatter,
    Map,
    Area,
    Ranking,
    Heatmap,
    Table,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Aggregate {
    Sum,
    Avg,
    Count,
    Min,
    Max,
    Ratio,
    #[default]
    None,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Format {
    #[default]
    Number,
    Usd,
    Eur,
    Gbp,
    Percent,
    Compact,
}

impl Format {
    fn is_default(&self) -> bool {
        *self == Self::Number
    }

    pub(super) fn display(self, value: f64) -> String {
        use super::result_chart::grouped;
        if !value.is_finite() {
            return "—".into();
        }
        let number = |v: f64| {
            if v != 0. && !(0.01..1e12).contains(&v.abs()) {
                format!("{v:.3e}")
            } else {
                grouped(v, 2)
            }
        };
        match self {
            Self::Number => number(value),
            Self::Percent => {
                let scaled = value * 100.;
                if scaled.is_finite() {
                    format!("{}%", number(scaled))
                } else {
                    "—".into()
                }
            }
            Self::Compact => {
                for (scale, suffix) in [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e3, "K")] {
                    if value.abs() >= scale {
                        return format!("{}{suffix}", number(value / scale));
                    }
                }
                number(value)
            }
            Self::Usd | Self::Eur | Self::Gbp => {
                let symbol = match self {
                    Self::Usd => "$",
                    Self::Eur => "€",
                    _ => "£",
                };
                let sign = if value < 0. { "-" } else { "" };
                let mut amount = number(value.abs());
                if !amount.contains('e') {
                    match amount.split_once('.') {
                        None => amount.push_str(".00"),
                        Some((_, cents)) if cents.len() == 1 => amount.push('0'),
                        _ => {}
                    }
                }
                format!("{sign}{symbol}{amount}")
            }
        }
    }
}

fn animate_by_default() -> bool {
    true
}

fn is_enabled(enabled: &bool) -> bool {
    *enabled
}

fn is_primary(dataset: &usize) -> bool {
    *dataset == 0
}

fn title_ok(title: &str) -> bool {
    !title.is_empty()
        && title.trim() == title
        && title.chars().count() <= MAX_TITLE
        && !title.contains(char::is_control)
}

impl Card {
    fn validate(&self, columns: usize) -> Result<(), &'static str> {
        if !title_ok(&self.title) {
            return Err(crate::i18n::t("visual.use_a_single_line_title_of_1"));
        }
        // One responsive grid row. Bound the minimum height so a card
        // cannot force a huge offscreen surface or swallow the scroll area.
        if self
            .span
            .is_some_and(|s| !(1..=12).contains(&s) || self.wide || self.kind == Kind::Section)
            || self.height.is_some_and(|h| !(96..=800).contains(&h))
        {
            return Err(crate::i18n::t("visual.use_span_1_12_instead_of_wide"));
        }
        // Limit simultaneous labels and animations to one board's worth.
        if self
            .limit
            .is_some_and(|n| self.kind != Kind::Ranking || !(1..=36).contains(&n))
        {
            return Err(crate::i18n::t("visual.only_rankings_take_a_limit_of_1"));
        }
        if self.stacked && (self.kind != Kind::Bar || self.group.is_none()) {
            return Err(crate::i18n::t("visual.stacked_bars_need_a_group_column"));
        }
        if self.group.is_some() && self.kind == Kind::Bar && self.aggregate == Aggregate::None {
            return Err(crate::i18n::t("visual.grouped_bars_need_an_aggregate"));
        }
        // Bound line breaking and shaping of script-produced prose.
        if self.body.as_ref().is_some_and(|s| {
            self.kind != Kind::Text
                || s.trim().is_empty()
                || s.chars().count() > 2_000
                || s.chars().any(|c| c.is_control() && c != '\n')
        }) || (self.kind == Kind::Text && self.body.is_none())
        {
            return Err(crate::i18n::t("visual.supply_a_body_of_1_2_000"));
        }
        if [self.x, self.y, self.group, self.denominator]
            .into_iter()
            .flatten()
            .any(|i| i >= columns)
        {
            return Err(crate::i18n::t(
                "visual.column_index_outside_this_result_the_first",
            ));
        }
        let measure = matches!(self.kind, Kind::Kpi | Kind::Ranking | Kind::Heatmap);
        if self.aggregate == Aggregate::Ratio {
            if !measure {
                return Err(crate::i18n::t("visual.use_a_ratio_on_a_kpi_ranking"));
            }
            if self.y.is_none() || self.denominator.is_none() {
                return Err(crate::i18n::t(
                    "visual.a_ratio_needs_y_and_denominator_columns",
                ));
            }
        } else if self.denominator.is_some() {
            return Err(crate::i18n::t(
                "visual.only_a_ratio_uses_a_denominator_column",
            ));
        }
        if self.group.is_some()
            && (!matches!(
                self.kind,
                Kind::Heatmap | Kind::Line | Kind::Bar | Kind::Scatter
            ) || self.x == self.group)
        {
            return Err(crate::i18n::t("visual.a_group_must_differ_from_x_and"));
        }
        if self.kind != Kind::Heatmap && self.relative {
            return Err(crate::i18n::t(
                "visual.only_a_heatmap_supports_relative_shading",
            ));
        }
        if !measure && self.format != Format::Number {
            return Err(crate::i18n::t("visual.use_a_number_format_on_a_kpi"));
        }
        match self.kind {
            Kind::Heatmap
                if self.x.is_none()
                    || self.group.is_none()
                    || self.x == self.group
                    || self.aggregate == Aggregate::None =>
            {
                return Err(crate::i18n::t(
                    "visual.a_heatmap_needs_different_x_and_group",
                ));
            }
            Kind::Map | Kind::Scatter => {
                return if self.aggregate != Aggregate::None
                    || self.x.is_none()
                    || self.x == self.y
                    || (self.kind == Kind::Scatter && self.y.is_none())
                {
                    Err(crate::i18n::t(
                        "visual.use_distinct_x_and_y_without_aggregation",
                    ))
                } else {
                    Ok(())
                };
            }
            Kind::Table | Kind::Section | Kind::Text | Kind::Draw => {
                return if self.x.is_none() && self.y.is_none() && self.aggregate == Aggregate::None
                {
                    Ok(())
                } else {
                    Err(crate::i18n::t("visual.omit_x_y_and_aggregation_for_tables"))
                };
            }
            Kind::Kpi if self.x.is_some() || self.aggregate == Aggregate::None => {
                return Err(crate::i18n::t("visual.a_kpi_needs_an_aggregate_and_no"));
            }
            Kind::Bar | Kind::Line | Kind::Area | Kind::Ranking if self.x.is_none() => {
                return Err(crate::i18n::t("visual.choose_an_x_column"));
            }
            _ => {}
        }
        match (self.aggregate, self.y) {
            (Aggregate::Count, Some(_)) => {
                Err(crate::i18n::t("visual.count_uses_rows_omit_the_y_column"))
            }
            (Aggregate::Count, None) | (_, Some(_)) => Ok(()),
            (_, None) => Err(crate::i18n::t("visual.choose_a_numeric_y_column_or_use")),
        }
    }
}

#[cfg(test)]
pub(super) fn parse(source: &str, columns: usize) -> Result<Board, String> {
    parse_multi(source, &[columns])
}

#[cfg(test)]
pub(super) fn parse_multi(source: &str, widths: &[usize]) -> Result<Board, String> {
    parse_bound(source, widths, &[])
}

pub(super) fn parse_columns(source: &str, datasets: &[&[Column]]) -> Result<Board, String> {
    let widths: Vec<_> = datasets.iter().map(|cols| cols.len()).collect();
    parse_bound(source, &widths, datasets)
}

// Bind names once. Projections and history keep positions in the same snapshot.
pub(super) fn resolve_columns(
    object: &mut Json,
    fields: &[&str],
    columns: &[Column],
) -> Result<(), String> {
    for &key in fields {
        let Some(name) = object[key].as_str() else {
            continue;
        };
        let mut matches = columns.iter().enumerate().filter(|(_, c)| c.name == name);
        let label = || name.chars().take(80).collect::<String>();
        let Some((index, _)) = matches.next() else {
            return Err(crate::i18n::tf(
                "visual.unknown_column_for_check_the_exact_result",
                &[("label", &(format_args!("{:?}", label()))), ("key", &key)],
            ));
        };
        if matches.next().is_some() {
            return Err(crate::i18n::tf(
                "visual.ambiguous_column_for_use_a_zero_based",
                &[("label", &(format_args!("{:?}", label()))), ("key", &key)],
            ));
        }
        object[key] = Json::from(index);
    }
    Ok(())
}

// serde_json::Value normally keeps the last copy of a field. Resolve column
// names only after checking the board, card and filter objects for duplicates.
struct Fields<const ROOT: bool>(Json);

impl<'de, const ROOT: bool> Deserialize<'de> for Fields<ROOT> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object<const BOARD: bool>;
        impl<'de, const BOARD: bool> serde::de::Visitor<'de> for Object<BOARD> {
            type Value = Fields<BOARD>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a layout object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut fields: A,
            ) -> Result<Self::Value, A::Error> {
                let mut object = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    if object.contains_key(&key) {
                        return Err(serde::de::Error::custom(crate::i18n::tf(
                            "visual.duplicate_field",
                            &[("key", &(format_args!("{:?}", key)))],
                        )));
                    }
                    let value = if BOARD && matches!(key.as_str(), "cards" | "filters") {
                        let entries = fields.next_value::<Vec<Fields<false>>>()?;
                        Json::Array(entries.into_iter().map(|v| v.0).collect())
                    } else {
                        fields.next_value()?
                    };
                    object.insert(key, value);
                }
                Ok(Fields(Json::Object(object)))
            }
        }
        deserializer.deserialize_map(Object::<ROOT>)
    }
}

pub(super) fn chart_fields(source: &str) -> Result<Json, serde_json::Error> {
    serde_json::from_str::<Fields<false>>(source).map(|f| f.0)
}

fn parse_bound(source: &str, widths: &[usize], datasets: &[&[Column]]) -> Result<Board, String> {
    if !(1..=MAX_DATASETS).contains(&widths.len()) {
        return Err(crate::i18n::tf(
            "visual.a_dashboard_needs_1_datasets",
            &[("MAX_DATASETS", &MAX_DATASETS)],
        ));
    }
    if source.len() > MAX_SOURCE {
        return Err(crate::i18n::t("visual.use_a_dashboard_source_of_at_most").into());
    }
    let source = source.trim();
    if source.is_empty() || source.contains('\0') {
        return Err(crate::i18n::t("visual.enter_a_json_object_or_luau_code").into());
    }
    let object: Json = if source.starts_with('{') {
        serde_json::from_str::<Fields<true>>(source)
            .map_err(invalid_layout)?
            .0
    } else {
        // Only tests of the static grammar use this path. Tool tests and
        // full projections share the worker evaluation path below.
        #[cfg(test)]
        {
            let inputs = widths
                .iter()
                .map(|_| script::Input {
                    data: Arc::new(db::QueryResult::default()),
                    rows: Default::default(),
                })
                .collect::<Vec<_>>();
            let output = script::run(source, &inputs)?;
            if let Some((_, error)) = output.errors.first() {
                return Err(error.clone());
            }
            output.layout
        }
        #[cfg(not(test))]
        return Err(crate::i18n::t("visual.open_this_luau_layout_in_a_dashboard").into());
    };
    let board = bind(object, widths, datasets, widths.len())?;
    if board.cards.iter().any(|c| c.kind == Kind::Draw) {
        return Err(crate::i18n::t("visual.custom_drawings_require_a_luau_script").into());
    }
    Ok(board)
}

fn invalid_layout(e: serde_json::Error) -> String {
    crate::i18n::tf(
        "visual.invalid_dashboard",
        &[(
            "value1",
            &(e.to_string().chars().take(240).collect::<String>()),
        )],
    )
}

// A bad local card is replaced in place. Subsequent cards keep their
// original indexes. Tool tests only report errors from delivered samples.
pub(super) struct Evaluated {
    pub controls: Vec<controls::Spec>,
    pub invalid_number: bool,
    pub spec: Board,
    pub computed: Vec<Arc<db::QueryResult>>,
    pub errors: Vec<Option<String>>,
}

pub(super) fn evaluate(source: &str, inputs: &[script::Input]) -> Result<Evaluated, String> {
    evaluate_with_values(source, inputs, controls::Values::new())
}

pub(super) fn evaluate_with_values(
    source: &str,
    inputs: &[script::Input],
    values: controls::Values,
) -> Result<Evaluated, String> {
    let script::Output {
        controls,
        mut layout,
        invalid_number,
        computed,
        errors,
    } = script::run_with_values(source, inputs, values)?;
    let datasets = inputs
        .iter()
        .map(|i| i.data.columns.as_slice())
        .chain(computed.iter().map(|d| d.columns.as_slice()))
        .collect::<Vec<_>>();
    let widths = datasets.iter().map(|d| d.len()).collect::<Vec<_>>();
    let cards = layout
        .get_mut("cards")
        .and_then(Json::as_array_mut)
        .filter(|c| (1..=MAX_CARDS).contains(&c.len()))
        .ok_or(crate::i18n::t("visual.include_1_36_cards"))?;
    let mut failures = vec![None; cards.len()];
    let mut drawings = vec![None; cards.len()];
    for (index, message) in errors {
        if let Some(slot) = failures.get_mut(index) {
            *slot = Some(message);
        }
    }
    for (index, entry) in cards.iter_mut().enumerate() {
        if failures[index].is_none() {
            let result = (|| -> Result<(), String> {
                let dataset = entry["dataset"].as_u64().unwrap_or_default() as usize;
                let columns = datasets
                    .get(dataset)
                    .ok_or(crate::i18n::t("visual.choose_an_available_dataset"))?;
                resolve_columns(entry, &["x", "y", "group", "denominator"], columns)?;
                if entry["kind"] == "draw" {
                    drawings[index] =
                        Some(drawing::parse(entry["shapes"].take(), dataset, inputs)?);
                    entry.as_object_mut().unwrap().remove("shapes");
                }
                let card: Card = serde_json::from_value(entry.clone()).map_err(invalid_layout)?;
                card.validate(columns.len()).map_err(str::to_string)
            })();
            failures[index] = result.err();
        }
        if failures[index].is_some() {
            let title = entry["title"]
                .as_str()
                .filter(|s| title_ok(s))
                .map(str::to_owned)
                .unwrap_or_else(|| crate::i18n::tf("visual.card", &[("index_1", &(index + 1))]));
            *entry = serde_json::json!({"kind":"table","title":title});
        }
    }
    let mut spec = bind(layout, &widths, &datasets, inputs.len())?;
    for (card, drawing) in spec.cards.iter_mut().zip(drawings) {
        if card.kind == Kind::Draw {
            card.shapes = drawing;
        }
    }
    Ok(Evaluated {
        controls,
        invalid_number,
        spec,
        computed,
        errors: failures,
    })
}

fn bind(
    mut object: Json,
    widths: &[usize],
    datasets: &[&[Column]],
    raw: usize,
) -> Result<Board, String> {
    if let Some(primary) = datasets.first() {
        resolve_columns(&mut object, &["filter", "range"], primary)?;
        for (key, fields) in [
            ("cards", &["x", "y", "group", "denominator"][..]),
            ("filters", &["filter", "range"][..]),
        ] {
            if let Some(items) = object.get_mut(key).and_then(Json::as_array_mut) {
                for (i, item) in items.iter_mut().enumerate() {
                    let dataset = item["dataset"].as_u64().unwrap_or(0) as usize;
                    if let Some(columns) = datasets.get(dataset) {
                        resolve_columns(item, fields, columns).map_err(|e| {
                            crate::i18n::tf(
                                "visual.dataset",
                                &[("key", &key), ("i", &i), ("dataset", &dataset), ("e", &e)],
                            )
                        })?;
                    }
                }
            }
        }
    }
    let board: Board = serde_json::from_value(object).map_err(invalid_layout)?;
    if !title_ok(&board.title) {
        return Err(crate::i18n::t("visual.give_the_dashboard_a_single_line_title").into());
    }
    if !(1..=MAX_CARDS).contains(&board.cards.len()) {
        return Err(crate::i18n::tf(
            "visual.include_1_cards",
            &[("MAX_CARDS", &MAX_CARDS)],
        ));
    }
    let columns = widths[0];
    if board.filter.is_some_and(|i| i >= columns) {
        return Err(crate::i18n::t("visual.choose_a_filter_column_in_this_result").into());
    }
    if board.range.is_some_and(|i| i >= columns) {
        return Err(crate::i18n::t("visual.choose_a_range_column_in_this_result").into());
    }
    for (i, filter) in board.filters.iter().enumerate() {
        let Some(&width) = widths[..raw].get(filter.dataset) else {
            return Err(crate::i18n::tf(
                "visual.filter_dataset_outside_this_board",
                &[("i_1", &(i + 1))],
            ));
        };
        if (filter.filter.is_none() && filter.range.is_none())
            || filter.filter.is_some_and(|c| c >= width)
            || filter.range.is_some_and(|c| c >= width)
        {
            return Err(crate::i18n::tf(
                "visual.filter_choose_a_filter_or_range_column",
                &[("i_1", &(i + 1)), ("filter_dataset", &filter.dataset)],
            ));
        }
        if (filter.dataset == 0 && (board.filter.is_some() || board.range.is_some()))
            || board.filters[..i]
                .iter()
                .any(|f| f.dataset == filter.dataset)
        {
            return Err(crate::i18n::t("visual.use_one_filter_and_range_definition_per").into());
        }
    }
    for (index, card) in board.cards.iter().enumerate() {
        let Some(&width) = widths.get(card.dataset) else {
            return Err(crate::i18n::tf(
                "visual.card_choose_a_dataset_from_0_to",
                &[
                    ("index_1", &(index + 1)),
                    ("widths_len_1", &(widths.len() - 1)),
                ],
            ));
        };
        card.validate(width).map_err(|e| {
            crate::i18n::tf(
                "visual.card_dataset",
                &[
                    ("index_1", &(index + 1)),
                    ("card_dataset", &card.dataset),
                    ("e", &e),
                ],
            )
        })?;
    }
    Ok(board)
}

pub(super) fn check_script(source: &str) -> Result<(), String> {
    if source.trim().is_empty() || source.contains('\0') || source.len() > MAX_SOURCE {
        return Err(crate::i18n::t("visual.supply_a_luau_script_of_up_to").into());
    }
    Compiler::new()
        .set_optimization_level(0)
        .compile(source)
        .map(|_| ())
        .map_err(|e| {
            crate::i18n::tf(
                "visual.luau_syntax",
                &[(
                    "value1",
                    &(e.to_string().chars().take(240).collect::<String>()),
                )],
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_inks_have_contrast_on_controls_and_card_backgrounds() {
        for base in Theme::all() {
            for tone in [Tone::Accent, Tone::Positive, Tone::Warning, Tone::Danger] {
                let t = tone.apply(base);
                assert!(
                    contrast_ratio(t.accent, t.on_accent) >= 4.5,
                    "{} {tone:?}",
                    t.name
                );
                assert!(
                    contrast_ratio(t.accent, t.panel) >= 4.5,
                    "{} {tone:?}",
                    t.name
                );
            }
        }
    }

    #[test]
    fn duplicate_fields_cannot_silently_move_a_chart_to_another_column() {
        let json = r#"{"title":"Totals","cards":[{"title":"T","kind":"line","x":0,"y":1,"y":2}]}"#;
        assert!(parse(json, 3).unwrap_err().contains("duplicate field"));
        assert!(chart_fields(r#"{"x":1,"x":2}"#).is_err());
    }

    #[test]
    fn documented_json_and_luau_examples_render_the_same_layout() {
        let guide = include_str!("../../docs/visualizations.md");
        let example = |fence: &str, index| {
            let block = guide.split(fence).nth(index).unwrap();
            parse(block.split_once("```").unwrap().0, 4).unwrap()
        };
        let json = example("```json", 1);
        let luau = example("```lua", 1);
        let rates = example("```json", 2);
        assert_eq!(rates.cards.len(), 3);
        assert!(
            rates
                .cards
                .iter()
                .all(|card| card.aggregate == Aggregate::Ratio)
        );
        assert_eq!(json, luau);
        assert_eq!(json.range, Some(0));
        assert!(json.animate);
        assert!(
            json.cards
                .iter()
                .any(|card| card.aggregate == Aggregate::Ratio && card.denominator == Some(3))
        );
    }

    #[test]
    fn responsive_prose_and_stacks_reject_invalid_sizes_and_roles() {
        let source = r#"{"title":"Details","cards":[
            {"kind":"section","title":"Group"},
            {"kind":"text","title":"Notes","body":"Useful","span":4,"height":96},
            {"kind":"bar","title":"Series","x":0,"group":1,"y":2,"aggregate":"sum","stacked":true,"span":8},
            {"kind":"ranking","title":"Most","x":0,"y":2,"aggregate":"avg","limit":36}
        ]}"#;
        let board = parse(source, 3).unwrap();
        assert_eq!(
            board,
            parse(&serde_json::to_string(&board).unwrap(), 3).unwrap()
        );
        for (before, after) in [
            (r#""span":4"#, r#""span":0"#),
            (r#""span":4"#, r#""span":13"#),
            (r#""span":4"#, r#""span":4,"wide":true"#),
            ("96", "95"),
            ("96", "801"),
            ("36", "37"),
            ("36", "0"),
            ("bar", "line"),
            ("sum", "none"),
            ("text", "table"),
            ("Useful", "  "),
            ("section", "draw"),
        ] {
            assert!(parse(&source.replace(before, after), 3).is_err(), "{after}");
        }
        assert!(parse(&source.replace("Useful", &"x".repeat(2_001)), 3).is_err());
    }

    #[test]
    fn animation_defaults_on_and_preserves_explicit_opt_out_in_both_languages() {
        let default = parse(LUA_EXAMPLE, 1).unwrap();
        assert!(default.animate);
        let json = serde_json::to_string(&default).unwrap();
        assert!(parse(&json, 1).unwrap().animate);
        let disabled = parse(
            &LUA_EXAMPLE.replace("filter = 0", "filter = 0, animate = false"),
            1,
        )
        .unwrap();
        assert!(!disabled.animate);
        let json = serde_json::to_string(&disabled).unwrap();
        assert!(!parse(&json, 1).unwrap().animate);
        let lua = LUA_EXAMPLE.replace("filter = 0", "filter = 0, animate = true");
        let enabled = parse(&lua, 1).unwrap();
        assert!(enabled.animate);
        let json = serde_json::to_string(&enabled).unwrap();
        assert_eq!(parse(&json, 1).unwrap(), enabled);
        assert!(parse(&lua.replace("animate = true", "animate = 1"), 1).is_err());
        let mut invalid = serde_json::to_value(&enabled).unwrap();
        invalid["animate"] = Json::from("yes");
        assert!(parse(&invalid.to_string(), 1).is_err());
    }

    #[test]
    fn cards_use_only_columns_in_their_own_dataset() {
        let source = r#"return dashboard { title="Sales", filter=0, range=0, cards={
            data_table {title="Regions"},
            ranking {title="Sales", dataset=1, x=1, y=0, aggregate="sum"},
            kpi {title="Rate", dataset=2, y=1, denominator=2, aggregate="ratio"}
        }}"#;
        let widths = [1, 2, 3];
        let board = parse_multi(source, &widths).unwrap();
        assert_eq!(board.cards[0].dataset, 0);
        let json = serde_json::to_string(&board).unwrap();
        assert!(!json.contains(r#""dataset":0"#));
        assert_eq!(parse_multi(&json, &widths).unwrap(), board);
        assert!(parse(&json, 3).is_err());
        for wrong in [
            &[][..],
            &[1, 2],
            &[4; MAX_DATASETS + 1],
            &[1, 1, 3],
            &[1, 2, 2],
        ] {
            assert!(parse_multi(source, wrong).is_err());
        }
        for bad in [
            source.replace("filter=0", "filter=1"),
            source.replace("range=0", "range=1"),
            source.replace("dataset=1", "dataset=3"),
            source.replace("dataset=1", "dataset=0"),
            source.replace("dataset=1", "dataset=-1"),
            source.replace("dataset=1", "dataset=1.5"),
            json.replace(r#""dataset":1"#, r#""dataset":null"#),
        ] {
            assert!(parse_multi(&bad, &widths).is_err(), "{bad}");
        }
    }

    #[test]
    fn ordered_ranges_and_ratio_operands_bind_only_to_result_columns() {
        let source = r#"return dashboard { title="Funnel", filter=0, range=0, cards={
            kpi {title="Conversion", aggregate="ratio", y=1, denominator=2, format="percent"}
        }}"#;
        let board = parse(source, 3).unwrap();
        assert_eq!(board.range, board.filter);
        assert_eq!(board.cards[0].format, Format::Percent);
        let json = serde_json::to_string(&board).unwrap();
        assert_eq!(parse(&json, 3).unwrap(), board);
        for invalid in [
            source.replace("range=0", "range=3"),
            source.replace("range=0", "range=-1"),
            source.replace("range=0", "range=1.5"),
            source.replace("denominator=2", "denominator=3"),
            source.replace("denominator=2,", ""),
            source.replace("y=1,", ""),
            source.replace("y=1", "y=3"),
            source.replace("y=1", "x=0, y=1"),
            source.replace("ratio", "sum"),
            source.replace("kpi {", "ranking {"),
            source.replace("kpi {", "heatmap {x=0, group=0,"),
            json.replace("\"range\":0", "\"range\":true"),
            json.replace("\"denominator\":2", "\"denominator\":null"),
        ] {
            assert!(parse(&invalid, 3).is_err(), "{invalid}");
        }
    }

    #[test]
    fn wide_formatted_ratio_heatmaps_accept_every_card_field_and_no_extras() {
        let lua = r#"return dashboard {title="Sales", filter=0, range=0, animate=true, cards={
            heatmap {title="Revenue per order", dataset=1, x=0, group=4, y=1,
                     denominator=2, aggregate="ratio", format="usd", wide=true, relative=true}
        }}"#;
        let json = r#"{"title":"Sales","filter":0,"range":0,"animate":true,"cards":[
            {"kind":"heatmap","title":"Revenue per order","dataset":1,"x":0,"group":4,
             "y":1,"denominator":2,"aggregate":"ratio","format":"usd","wide":true,"relative":true}
        ]}"#;
        let widths = [1, 5];
        let board = parse_multi(lua, &widths).unwrap();
        assert_eq!(board, parse_multi(json, &widths).unwrap());
        assert!(board.cards[0].wide && board.cards[0].relative);
        let primary = lua.replace("dataset=1,", "");
        assert_eq!(parse(&primary, 5).unwrap().cards[0].dataset, 0);
        for invalid in [
            lua.replace("wide=true", "wide=true, extra=true"),
            primary.replace("wide=true", "wide=true, extra=true"),
            json.replace(r#""wide":true"#, r#""wide":true,"extra":true"#),
        ] {
            assert!(parse_multi(&invalid, &[5, 5]).is_err(), "{invalid}");
        }
    }

    #[test]
    fn relative_shading_is_opt_in_and_only_for_heatmaps() {
        let source = r#"return dashboard {title="Sales", cards={
            heatmap {title="Orders", x=0, group=1, aggregate="count"}
        }}"#;
        let board = parse(source, 2).unwrap();
        assert!(!board.cards[0].relative);
        let json = serde_json::to_string(&board).unwrap();
        assert!(!json.contains("relative"));
        for invalid in [
            source
                .replace("group=1", "relative=true")
                .replace("heatmap", "ranking"),
            source.replace("group=1", "group=1, relative=1"),
            json.replace(r#""group":1"#, r#""relative":true"#)
                .replace("heatmap", "bar"),
            json.replace(r#""group":1"#, r#""group":1,"relative":"true""#),
        ] {
            assert!(parse(&invalid, 2).is_err(), "{invalid}");
        }
    }

    #[test]
    fn grouped_ratios_require_both_operands_in_the_cards_dataset() {
        let source = r#"return dashboard { title="Refunds", cards={
            ranking {title="Regions", dataset=1, x=0, y=2, denominator=3, aggregate="ratio"},
            heatmap {title="Months", x=1, group=0, y=2, denominator=3, aggregate="ratio"}
        }}"#;
        let board = parse_multi(source, &[4, 4]).unwrap();
        let json = serde_json::to_string(&board).unwrap();
        assert_eq!(parse_multi(&json, &[4, 4]).unwrap(), board);
        for widths in [[4, 3], [3, 4]] {
            assert!(parse_multi(&json, &widths).is_err());
        }
        for invalid in [
            source.replace("ranking", "bar"),
            source.replace("ranking", "line"),
            source.replace("ranking", "area"),
            source.replace("ranking", "data_table"),
            source.replace("x=1, group=0,", "x=1,"),
            source.replace("x=0, y=2,", "x=0,"),
            source.replace("group=0, y=2, denominator=3,", "group=0, y=2,"),
            source.replace("ratio", "avg"),
        ] {
            assert!(parse_multi(&invalid, &[4, 4]).is_err(), "{invalid}");
        }
    }

    #[test]
    fn legacy_sources_omit_range_and_denominator_after_a_round_trip() {
        let board = parse(LUA_EXAMPLE, 1).unwrap();
        assert!(board.range.is_none());
        let saved = serde_json::to_string(&board).unwrap();
        assert!(!saved.contains("range") && !saved.contains("denominator"));
        assert_eq!(parse(&saved, 1).unwrap(), board);
    }

    #[test]
    fn formatted_heatmaps_and_rankings_use_the_same_grammar_in_both_languages() {
        let lua = r#"return dashboard { title="Regions", cards={
            heatmap {title="Sales", x=0, group=1, y=2, aggregate="sum", wide=true, format="usd"},
            ranking {title="Top regions", x=1, aggregate="count", format="compact"}
        }}"#;
        let board = parse(lua, 3).unwrap();
        assert_eq!(board.cards[0].kind, Kind::Heatmap);
        assert_eq!(board.cards[0].group, Some(1));
        assert_eq!(board.cards[0].format, Format::Usd);
        assert_eq!(board.cards[1].kind, Kind::Ranking);
        assert_eq!(board.cards[1].format, Format::Compact);
        let json = serde_json::to_string(&board).unwrap();
        assert_eq!(parse(&json, 3).unwrap(), board);
        for invalid in [
            lua.replace("group=1", "group=0"),
            lua.replace("group=1", "group=3"),
            lua.replace("group=1,", ""),
            lua.replace("sum", "none"),
            lua.replace("sum", "count"),
            lua.replace("usd", "currency"),
            lua.replace("ranking", "line"),
            lua.replace("x=1,", ""),
        ] {
            assert!(parse(&invalid, 3).is_err(), "{invalid}");
        }
        let count = r#"{"title":"Valid","cards":[{"kind":"heatmap","title":"Counts","x":0,"group":1,"aggregate":"count"}]}"#;
        assert!(parse(count, 2).is_ok());
        assert!(parse(&count.replace("heatmap", "ranking"), 2).is_err());
    }

    #[test]
    fn numbers_format_without_changing_the_underlying_measure() {
        assert_eq!(Format::Number.display(-1234.5), "-1,234.5");
        assert_eq!(Format::Usd.display(-1234.5), "-$1,234.50");
        assert_eq!(Format::Eur.display(3.), "€3.00");
        assert_eq!(Format::Gbp.display(1.23), "£1.23");
        assert_eq!(Format::Percent.display(0.425), "42.5%");
        assert_eq!(Format::Compact.display(-1250000.), "-1.25M");
        assert_eq!(Format::Compact.display(1234.), "1.23K");
        assert_eq!(Format::Number.display(0.001), "1.000e-3");
        assert_eq!(Format::Percent.display(f64::MAX), "—");
        assert_eq!(Format::Number.display(f64::NAN), "—");
    }

    #[test]
    fn a_nested_luau_dashboard_and_its_saved_json_agree() {
        let board = parse(LUA_EXAMPLE, 1).unwrap();
        assert_eq!(board.filter, Some(0));
        assert_eq!(board.cards[0].kind, Kind::Kpi);
        assert_eq!(board.cards[1].aggregate, Aggregate::Count);
        assert_eq!(board.cards[2].kind, Kind::Table);
        assert!(board.cards[2].wide);
        let saved = serde_json::to_string(&board).unwrap();
        assert_eq!(parse(&saved, 1).unwrap(), board);
        assert!(parse(&saved, 0).is_err());
    }

    #[test]
    fn luau_can_compute_a_layout_without_seeing_values() {
        let source = r#"
            local cards = {}
            for i=1, 3 do
                cards[i] = line { title = "Series", x = 0, y = i, aggregate = "avg" }
            end
            return dashboard {title = "Trends", cards = cards}
        "#;
        let board = parse(source, 4).unwrap();
        assert_eq!(board.cards[2].y, Some(3));
        assert_eq!(board.cards[0].aggregate, Aggregate::Avg);
        assert!(parse(source, 3).is_err());
    }

    #[test]
    fn both_languages_reject_unexpected_fields_and_invalid_roles() {
        for fields in [
            r#""kind":"table","sql":"delete""#,
            r#""kind":"table","x":0"#,
            r#""kind":"kpi","aggregate":"count","y":1"#,
            r#""kind":"kpi","aggregate":"none","y":1"#,
            r#""kind":"bar","x":2,"aggregate":"count""#,
            r#""kind":"line","x":0,"aggregate":"sum""#,
            r#""kind":"area","y":0"#,
            r#""kind":"bar","x":0,"y":-1"#,
            r#""kind":"table","wide":1"#,
            r#""kind":"custom""#,
        ] {
            let json = format!(r#"{{"title":"Report","cards":[{{"title":"Card",{fields}}}]}}"#);
            assert!(parse(&json, 2).is_err(), "{json}");
        }
        for source in [
            r#"return dashboard {title="Bad", cards={kpi {title="K",sql="x",aggregate="count"}}}"#,
            r#"return dashboard {title="Bad", cards={area {title="A", x=1.1,y=0}}}"#,
            r#"return dashboard {title="Bad", cards={hidden=bar {title="C", x=0,y=1}}}"#,
            r#"return dashboard {title="Bad", cards={data_table {title="C", wide="yes"}}}"#,
            r#"local obj={} obj.cards=obj return obj"#,
            r#"{"title":"Zero","cards":[]}"#,
            r#"{"title":"   ","cards":[{"title":"Valid","kind":"table"}]}"#,
            r#"{"title":" Padded","cards":[{"title":"Valid","kind":"table"}]}"#,
            r#"{"title":"Valid","cards":[{"title":"Padded ","kind":"table"}]}"#,
            r#"{"title":"Bad","cards":[{"title":"A\nB","kind":"table"}]}"#,
        ] {
            assert!(parse(source, 2).is_err(), "{source}");
        }
    }

    #[test]
    fn only_constructors_are_available_and_the_environment_is_read_only() {
        assert!(parse(&format!("local x=('a'):rep(2)\n{LUA_EXAMPLE}"), 1).is_err());
        let forbidden = [
            "os",
            "io",
            "debug",
            "require",
            "loadstring",
            "load",
            "getfenv",
            "setfenv",
            "pcall",
            "coroutine",
            "_G",
            "print",
            "buffer",
            "string",
            "table",
            "sql",
        ];
        for name in forbidden {
            let source = format!("if {name} then return nil end\n{LUA_EXAMPLE}");
            assert!(parse(&source, 1).is_ok(), "unexpected global {name}");
        }
        assert!(parse(&format!("leak=1\n{LUA_EXAMPLE}"), 1).is_err());
        assert!(parse(&format!("bar=nil\n{LUA_EXAMPLE}"), 1).is_err());
    }

    #[test]
    fn full_size_layouts_allow_long_titles_and_named_columns() {
        let names = ["period", "region", "sales", "returns"].map(|s| format!("{s:0<72}"));
        let data = crate::db::result(&names.iter().map(String::as_str).collect::<Vec<_>>(), &[]);
        let columns = [data.columns.as_slice(); 8];
        let cards: Vec<_> = (0..36).map(|i| serde_json::json!({
            "kind":"heatmap", "title":format!("Region {i:0<90}"), "dataset":i % 8,
            "x":names[0], "group":names[1], "y":names[2], "denominator":names[3],
            "aggregate":"ratio", "format":"percent", "relative":true, "wide":true, "tone":"positive"
        })).collect();
        let mut layout = serde_json::json!({"title":"Sales", "cards": cards});
        let source = serde_json::to_string_pretty(&layout).unwrap();
        assert!(source.len() > 16 * 1024 && source.len() <= MAX_SOURCE);
        assert_eq!(parse_columns(&source, &columns).unwrap().cards.len(), 36);
        let mut overflow = layout["cards"][0].clone();
        overflow["title"] = "Extra".into();
        layout["cards"].as_array_mut().unwrap().push(overflow);
        assert!(
            parse_columns(&layout.to_string(), &columns)
                .unwrap_err()
                .contains("36 cards")
        );
        let lua = "local cards={} for i=1,36 do cards[i]=data_table{title='Sample',dataset=(i-1)%8} end return dashboard{title='Full',cards=cards}";
        assert_eq!(parse_columns(lua, &columns).unwrap().cards.len(), 36);
        assert!(parse_columns(lua, &columns[..7]).is_err());
    }

    #[test]
    fn source_heap_execution_and_output_are_bounded() {
        assert!(
            parse(&" ".repeat(MAX_SOURCE + 1), 1)
                .unwrap_err()
                .contains("64 KiB")
        );
        assert!(
            parse("while true do end", 1)
                .unwrap_err()
                .contains("execution limit")
        );
        let memory = parse("local s='abc' for i=1,30 do s=s..s end return s", 1).unwrap_err();
        assert!(memory.to_lowercase().contains("memory"), "{memory}");
        let overflow = "local a={} for i=1,37 do a[i]=data_table{title='More'} end return dashboard{title='Many',cards=a}";
        assert!(parse(overflow, 1).is_err());
    }
}
