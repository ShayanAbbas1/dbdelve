//! Answer from the projection the user has, without running a query or a
//! script. Never serialize a Board, a Source or a row into the agent reply.

use super::*;
use crate::agent::tools::MAX_DASHBOARD_INSPECTION;
use serde_json::{Value, json};

// Reserve space for the active-tab flag added by the caller.
const DETAIL_LIMIT: usize = MAX_DASHBOARD_INSPECTION - 32;

// A single column name, type or selected value can span much of a snapshot.
// Keep clipping explicit so an agent can use an index for an abbreviated name.
fn bounded(text: &str, item: &mut Value) -> String {
    let mut chars = text.chars();
    let mut prefix: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        prefix.push('…');
        item["truncated"] = true.into();
    }
    prefix
}

impl Studio {
    fn shared_canvas(&self) -> Option<&Canvas> {
        self.canvas.as_ref().filter(|_| self.live_editing())
    }

    pub(in crate::workspace) fn live_summary(&self) -> Value {
        let Some(canvas) = self.shared_canvas() else {
            return Value::Null;
        };
        let revision = self.live_revision().map(|n| n.to_string());
        let status = if canvas.program.running() || self.pending.is_some() || self.edits.pending() {
            "updating"
        } else if !canvas.program.ready() {
            "failed"
        } else if revision.is_none() {
            "busy"
        } else if canvas
            .views
            .iter()
            .any(|v| matches!(v.content, Content::Error(_)))
        {
            "partial"
        } else {
            "ready"
        };
        json!({
            "dashboard_id": self.dashboard_id(),
            "revision": revision,
            "status": status,
            "title": canvas.spec.title,
            "language": if canvas.program.active { "luau" } else { "json" },
            "tone": canvas.spec.tone,
            "card_count": canvas.spec.cards.len(),
            "dataset_count": canvas.sets.len(),
        })
    }

    pub(in crate::workspace) fn live_feedback(&self) -> Value {
        let Some(canvas) = self.shared_canvas() else {
            return Value::Null;
        };
        let mut report = self.live_summary();
        // A projected card may be off screen or belong to an inactive tab.
        // The map in particular loads its geometry only when mounted.
        if !canvas.program.ready() || self.pending.is_some() || self.edits.pending() {
            report["render_status"] = report["status"].clone();
            // The general save/refresh feedback can contain a private query
            // error. Only report a settled failure from this projection.
            if report["status"] == "failed"
                && let Some(error) = &canvas.program.failure
            {
                report["error"] = bounded(error, &mut report).into();
            }
            return report;
        }
        report["render_status"] = "projected".into();
        if let Some(changes) = self.edits.shared_changes() {
            report["changes"] = json!(changes);
        }
        report["cards"] = canvas.projected_cards();
        report
    }

    #[cfg(test)]
    pub(in crate::workspace) fn projected_cards(&self) -> Value {
        self.canvas.as_ref().unwrap().projected_cards()
    }

    pub(in crate::workspace) fn live_inspect(&self) -> Value {
        let Some(canvas) = self.shared_canvas() else {
            return Value::Null;
        };
        canvas.inspection(self.live_feedback())
    }
}

impl Projection {
    fn schema(&self, index: usize, computed: bool) -> Value {
        let columns: Vec<_> = self
            .data
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let mut item = json!({"index": i});
                item["name"] = bounded(&col.name, &mut item).into();
                if let Some(ty) = &col.data_type {
                    item["type"] = bounded(ty, &mut item).into();
                }
                item
            })
            .collect();
        json!({
            "dataset": index, "computed": computed,
            "row_count": self.data.rows.len(), "visible_rows": self.rows.len(),
            "partial": self.data.capped_from.is_some() || self.data.stopped.is_some(),
            "column_count": columns.len(), "columns": columns,
        })
    }
}

impl Canvas {
    fn projected_cards(&self) -> Value {
        Value::Array(
            self.spec
                .cards
                .iter()
                .zip(&self.views)
                .enumerate()
                .map(|(i, (card, view))| self.card_report(i, card, view))
                .collect(),
        )
    }

    fn inspection(&self, mut report: Value) -> Value {
        report["layout"] = Value::String(self.board.source.clone());
        report["filters"] = self.filter_report();
        report["controls"] = json!(self.program.controls);
        let projected = report["cards"].is_array();
        let computed = self.program.computed.iter().filter(|_| projected);
        report["datasets"] = Value::Array(
            self.sets
                .iter()
                .chain(computed)
                .enumerate()
                .map(|(i, set)| {
                    let mut schema = set.schema(i, i >= self.sets.len());
                    if i == 0
                        && let Some(offset) = self.board.page_offset
                    {
                        schema["partial"] = true.into();
                        schema["page_offset"] = offset.into();
                    }
                    schema
                })
                .collect(),
        );
        if let Some(cards) = report.get_mut("cards").and_then(Value::as_array_mut) {
            for (card, view) in cards.iter_mut().zip(&self.views) {
                if let Content::Ranking(ranking) = &view.content {
                    let entries = ranking.displayed().map(|(label, value, display)| {
                        json!({"label": label, "value": value, "display": display})
                    });
                    card["entries"] = Value::Array(entries.collect());
                }
            }
        }
        // Preserve a usable layout even for pathological schemas. Never cut
        // through a JSON value or send a partial source that could be reapplied.
        if report.to_string().len() > DETAIL_LIMIT {
            if let Some(sets) = report["datasets"].as_array_mut() {
                for set in sets {
                    set["columns"].take();
                }
            }
            report["truncated"] = "Column details omitted for size.".into();
            if report.to_string().len() > DETAIL_LIMIT {
                report["filters"].take();
                if let Some(cards) = report.get_mut("cards").and_then(Value::as_array_mut) {
                    for card in cards.iter_mut().filter(|c| c["entries"].is_array()) {
                        card["entries"].take();
                    }
                }
                report["truncated"] = "Column, filter and ranking details omitted for size.".into();
            }
        }
        report
    }

    fn filter_report(&self) -> Value {
        let mut filters = Vec::new();
        for key in &self.selections {
            let set = &self.sets[key.dataset];
            let mut item = json!({"dataset":key.dataset,"column":key.column});
            let value = set.data.rows[key.row].get(key.column);
            item["value"] = value.map(|v| bounded(v, &mut item)).into();
            filters.push(item);
        }
        for (dataset, set) in self.sets.iter().enumerate() {
            if let Some(range) = set.range.as_ref().filter(|r| r.active()) {
                let (start, end) = range.endpoints();
                filters.push(json!({
                    "dataset":dataset, "column":range.column,
                    "first":range.first, "last":range.last, "start":start, "end":end,
                }));
            }
        }
        Value::Array(filters)
    }

    fn card_report(&self, index: usize, card: &Card, view: &View) -> Value {
        if let Content::Error(error) = &view.content {
            // Failed Luau cards occupy placeholder table slots. Reporting
            // the placeholder's data binding would misidentify the problem.
            let mut item = json!({"index": index, "title":card.title, "status":"error"});
            item["error"] = bounded(error, &mut item).into();
            return item;
        }
        let set = self.projection(card.dataset);
        let rows = set.rows.len();
        let mut item = json!({
            "index": index, "kind": card.kind, "title": card.title, "status":"projected",
            "dataset": card.dataset, "visible_rows": rows,
            "tone":card.tone.unwrap_or(self.spec.tone),
        });
        if let Some(label) = self.row_label(card, view) {
            item["row_coverage"] = label.into();
        }
        if let Some(message) = self.warning(card, view) {
            item["warning"] = message.into();
        }
        if !view.caption.is_empty() {
            item["caption"] = bounded(&view.caption, &mut item).into();
        }
        match &view.content {
            Content::Kpi(display, value) => {
                item["value"] = json!(value);
                item["display"] = display.as_str().into();
            }
            Content::Plot(plot, _) => item["points"] = plot.points.len().into(),
            Content::Scatter(points) => item["points"] = points.marks.len().into(),
            Content::Series(lines) => {
                let (points, series) = lines.counts();
                item["points"] = points.into();
                item["series"] = series.into();
            }
            Content::Ranking(ranking) => item["entry_count"] = ranking.displayed().len().into(),
            Content::Heatmap(matrix) => {
                let (rows, columns, populated) = matrix.counts();
                item["matrix"] = json!({"rows":rows,"columns":columns,"populated":populated});
            }
            Content::Drawing(measurements, _) => {
                item["shapes"] = card.shapes.as_ref().map_or(0, |s| s.len()).into();
                item["drawing"] = measurements.report();
            }
            Content::Table => {
                item["row_offset"] = (set.page * PAGE).into();
                item["column_offset"] = (set.column_page * TABLE_COLUMNS).into();
            }
            Content::Map(_) | Content::Prose | Content::Error(_) => {}
        }
        item
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_revenue_example_uses_the_selected_orders_and_leaves_a_gap() {
        let source = include_str!("../../../docs/examples/monthly-revenue.luau");
        let data = db::result(
            &["ordered_at", "region", "amount"],
            &[
                &[Some("2025-01-04"), Some("Europe"), Some("$1,234.56")],
                &[Some("2025-01-20"), Some("Europe"), Some("5.44")],
                &[Some("2025-02-05"), Some("Asia"), Some("500")],
                &[Some("2025-03-06"), Some("Europe"), Some("800")],
            ],
        );
        let mut canvas = Canvas::prepare(board(data, source)).unwrap();
        let run = |canvas: &mut Canvas| {
            let result = visual::evaluate(source, &canvas.inputs()).unwrap();
            assert!(result.errors.iter().all(Option::is_none));
            canvas.spec = result.spec;
            canvas.project_evaluated(result.computed, result.errors);
        };
        run(&mut canvas);
        assert!(matches!(
            canvas.views[0].content,
            Content::Kpi(_, Some(2540.))
        ));
        let mut filtered = Canvas::from_spec(canvas.board.clone(), canvas.spec.clone());
        filtered.program.active = true;
        filtered.select(Some(Selection {
            dataset: 0,
            column: 1,
            row: 0,
        }));
        run(&mut filtered);
        assert!(matches!(
            filtered.views[0].content,
            Content::Kpi(_, Some(2040.))
        ));
        let Content::Series(lines) = &filtered.views[3].content else {
            panic!()
        };
        assert_eq!(lines.counts(), (2, 1));
    }

    #[test]
    fn computed_and_draw_cards_warn_about_partial_or_invalid_inputs() {
        let source = r#"local s=group_by(rows(0),"region","sales","sum")
        return dashboard {title="Sales",cards={
            kpi {title="Total",data=s,y="value",aggregate="sum"},
            draw {title="Bar", shapes={{kind="rect",x=0,y=0,w=10,h=10}}}
        }}"#;
        let mut data = db::result(
            &["region", "sales"],
            &[
                &[Some("East"), Some("$1,234.56")],
                &[Some("East"), Some("1,234")],
            ],
        );
        data.capped_from = Some(200);
        let mut canvas = Canvas::prepare(board(data, source)).unwrap();
        let result = visual::evaluate(source, &canvas.inputs()).unwrap();
        canvas.spec = result.spec;
        canvas.program.active = true;
        canvas.program.invalid_number = result.invalid_number;
        canvas.project_evaluated(result.computed, result.errors);
        for (i, card) in canvas.spec.cards.iter().enumerate() {
            let report = canvas.card_report(i, card, &canvas.views[i]);
            assert_eq!(report["warning"], "Partial data · Invalid numeric input");
            if i == 0 {
                assert_eq!(report["value"], 1234.56);
            }
        }
    }

    fn board(data: db::QueryResult, source: &str) -> Board {
        Board {
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            name: "Private local name".into(),
            data: Arc::new(data),
            refresh: None,
            extra: vec![],
            source: source.into(),
        }
    }

    #[test]
    fn inspection_reports_displayed_values_and_card_failures_without_replaying_the_script() {
        let source = r#"return dashboard {title="Summary", cards={
            kpi {title="Share", y="n", denominator="total", aggregate="ratio", format="percent"},
            heatmap {title="Counts", x="region", group="day", aggregate="count"},
            line {title="Readings", x="day", group="region", y="n"},
            data_table {title="Raw"},
            kpi {title="Missing",y="unknown",aggregate="sum"}
        }}"#;
        let data = db::result(
            &["region", "day", "n", "total", "secret"],
            &[
                &[
                    Some("East"),
                    Some("1"),
                    Some("2"),
                    Some("4"),
                    Some("private-cell"),
                ],
                &[Some("West"), Some("2"), Some("1"), Some("5"), None],
            ],
        );
        let mut canvas = Canvas::prepare(board(data, source)).unwrap();
        let result = visual::evaluate(source, &canvas.inputs()).unwrap();
        canvas.spec = result.spec;
        canvas.program.dirty = false;
        canvas.project_evaluated(result.computed, result.errors);
        let cards: Vec<_> = canvas
            .spec
            .cards
            .iter()
            .zip(&canvas.views)
            .enumerate()
            .map(|(i, (c, v))| canvas.card_report(i, c, v))
            .collect();
        let inspect = canvas.inspection(json!({"cards": cards}));
        assert_eq!(inspect["cards"][0]["value"], 1.0 / 3.0);
        assert_eq!(inspect["cards"][0]["display"], "33.33%");
        assert_eq!(
            inspect["cards"][1]["matrix"],
            json!({"columns":2,"rows":2,"populated":2})
        );
        assert_eq!(inspect["cards"][2]["series"], 2);
        assert_eq!(inspect["cards"][2]["points"], 2);
        assert_eq!(inspect["cards"][4]["status"], "error");
        assert!(
            inspect["cards"][4]["error"]
                .as_str()
                .unwrap()
                .contains("unknown")
        );
        assert!(inspect["cards"][4].get("kind").is_none());
        assert!(!inspect.to_string().contains("private-cell"));
        let studio = Studio::new(None, Some(canvas));
        assert!(studio.live_summary().is_null());
        assert!(studio.live_feedback().is_null());
        assert!(studio.live_inspect().is_null());
    }

    #[test]
    fn oversized_column_metadata_keeps_the_layout_intact_and_marks_omissions() {
        let names = vec!["🌐".repeat(300); board_data::MAX_COLUMNS];
        let labels = names.iter().map(String::as_str).collect::<Vec<_>>();
        let mut data = db::result(&labels, &[]);
        for column in &mut data.columns {
            column.data_type = Some("🌐".repeat(300));
        }
        let source = r#"{"title":"Width","cards":[{"kind":"table","title":"Rows"}]}"#;
        let canvas = Canvas::new(board(data, source)).unwrap();
        let schema = canvas.sets[0].schema(0, false);
        assert_eq!(schema["columns"][0]["truncated"], true);
        let inspection = canvas.inspection(json!({}));
        assert_eq!(inspection["layout"], source);
        assert_eq!(
            inspection["datasets"][0]["column_count"],
            board_data::MAX_COLUMNS
        );
        assert!(inspection["truncated"].is_string());
        assert!(inspection.to_string().len() <= DETAIL_LIMIT);
    }
}
