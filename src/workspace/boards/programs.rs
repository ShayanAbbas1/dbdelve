//! A running job belongs to a specific canvas, even while another tab is
//! active. Dropping a tab drops its task. During slider drags, coalesce the
//! changes into one new run with the latest selection.
use super::*;
use visual::{Evaluated, script::Input};

#[derive(Default)]
pub(super) struct Program {
    pub(super) controls: Vec<visual::controls::Spec>,
    pub(super) widgets: Vec<controls::Widget>,
    pub(super) dragging: bool,
    pub(super) resetting: bool,
    #[cfg(test)]
    pub(super) runs: usize,
    pub(super) invalid_number: bool,
    pub(super) active: bool,
    pub(super) dirty: bool,
    job: Option<(u64, gpui::Task<()>)>,
    pub(super) failure: Option<String>,
    pub(super) computed: Vec<Projection>,
    pub(super) errors: Vec<Option<String>>,
}

impl Program {
    pub(super) fn values(&self) -> visual::controls::Values {
        self.controls
            .iter()
            .map(|c| (c.id.clone(), c.value.clone()))
            .collect()
    }

    fn same_controls(&self, next: &[visual::controls::Spec]) -> bool {
        self.controls.len() == next.len()
            && self.controls.iter().zip(next).all(|(a, b)| {
                a.id == b.id && std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind)
            })
    }

    pub(super) fn ready(&self) -> bool {
        !self.running() && self.failure.is_none()
    }

    pub(super) fn running(&self) -> bool {
        self.dirty || self.job.is_some()
    }
}

impl Canvas {
    pub(super) fn prepare(board: Board) -> Result<Self, String> {
        if board.source.trim_start().starts_with('{') {
            return Self::new(board);
        }
        board.validate_local()?;
        visual::check_script(&board.source)?;
        let spec = visual::Board {
            title: if board.name.is_empty() {
                crate::i18n::t("boards.programs.building_dashboard").into()
            } else {
                board.name.clone()
            },
            filter: None,
            range: None,
            filters: vec![],
            animate: true,
            tone: Default::default(),
            cards: vec![],
        };
        let mut canvas = Self::from_spec(board, spec);
        canvas.program.active = true;
        canvas.recompute();
        Ok(canvas)
    }

    pub(super) fn projection(&self, index: usize) -> &Projection {
        self.sets
            .get(index)
            .unwrap_or_else(|| &self.program.computed[index - self.sets.len()])
    }

    pub(super) fn projection_mut(&mut self, index: usize) -> Option<&mut Projection> {
        if index < self.sets.len() {
            self.sets.get_mut(index)
        } else {
            self.program.computed.get_mut(index - self.sets.len())
        }
    }

    pub(super) fn accept(&mut self, result: Evaluated) -> Result<(), String> {
        let Evaluated {
            controls,
            invalid_number,
            spec,
            computed,
            errors,
        } = result;
        if self.spec.cards.is_empty() {
            *self = Self::from_spec(self.board.clone(), spec);
            self.program.active = true;
            self.recompute();
            self.program.dirty = false;
        } else {
            // Filter controls are tied to the original rows and their history.
            // A script must not silently rebind them when the selection changes.
            if (spec.filter, spec.range, &spec.filters)
                != (self.spec.filter, self.spec.range, &self.spec.filters)
            {
                return Err(crate::i18n::t(
                    "boards.programs.keep_the_same_filter_and_range_columns",
                )
                .into());
            }
            if !self.program.same_controls(&controls) {
                return Err(
                    crate::i18n::t("boards.programs.keep_the_same_control_ids_kinds_and").into(),
                );
            }
            self.spec = spec;
        }
        self.program.controls = controls;
        self.program.resetting = false;
        self.settle_control_history();
        self.program.invalid_number = invalid_number;
        self.project_evaluated(computed, errors);
        Ok(())
    }

    pub(super) fn project_evaluated(
        &mut self,
        computed: Vec<Arc<db::QueryResult>>,
        errors: Vec<Option<String>>,
    ) {
        if self.board.name.is_empty() {
            self.board.name = self.spec.title.trim().to_owned();
        }
        self.program.computed = computed
            .iter()
            .map(|data| {
                let mut projection = Projection::new(data);
                projection.rows = (0..data.rows.len()).collect();
                projection
            })
            .collect();
        for set in &mut self.sets {
            if let Some(rows) = set.pending_rows.take() {
                set.rows = rows;
                set.page = 0;
            }
        }
        self.program.errors = errors;
        self.program.failure = None;
        self.project_cards();
    }

    pub(super) fn inputs(&self) -> Vec<Input> {
        self.sets
            .iter()
            .map(|s| Input {
                data: s.data.clone(),
                rows: s.pending_rows.as_ref().unwrap_or(&s.rows).clone(),
            })
            .collect()
    }
}

impl Studio {
    pub(super) fn schedule_script(&mut self, cx: &mut Context<Workspace>) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let Some(canvas) = self.canvas.as_mut() else {
            return;
        };
        if !canvas.program.dirty || canvas.program.job.is_some() {
            return;
        }
        canvas.program.dirty = false;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let inputs = canvas.inputs();
        #[cfg(test)]
        {
            canvas.program.runs += 1;
        }
        let values = if canvas.program.resetting {
            Default::default()
        } else {
            canvas.program.values()
        };
        let source = canvas.board.source.clone();
        let worker = spawn_blocking(cx.background_executor(), move || {
            visual::evaluate_with_values(&source, &inputs, values)
        });
        let task = cx.spawn(async move |workspace, cx| {
            let output = worker.await;
            _ = workspace.update(cx, |w, cx| {
                let Some(studio) = w
                    .profiles
                    .iter_mut()
                    .flat_map(|p| &mut p.session.objects)
                    .find_map(|tab| match &mut tab.body {
                        ObjectBody::Board(studio)
                            if studio
                                .canvas
                                .as_ref()
                                .and_then(|c| c.program.job.as_ref())
                                .is_some_and(|(job, _)| *job == id) =>
                        {
                            Some(studio)
                        }
                        _ => None,
                    })
                else {
                    return;
                };
                let canvas = studio.canvas.as_mut().unwrap();
                canvas.program.job = None;
                if !canvas.program.dirty {
                    if let Err(error) = output.and_then(|result| canvas.accept(result)) {
                        canvas.program.resetting = false;
                        canvas.program.failure = Some(error.clone());
                        canvas.generation = Rc::new(());
                        if canvas.spec.cards.is_empty() {
                            canvas.spec.title =
                                crate::i18n::t("boards.programs.dashboard_error").into();
                        }
                        for view in &mut canvas.views {
                            view.content = Content::Error(
                                crate::i18n::t(
                                    "boards.programs.could_not_calculate_this_selection",
                                )
                                .into(),
                            );
                            view.caption.clear();
                        }
                        studio.schedule = None;
                        studio.feedback = Some(Err(error));
                    }
                    studio.page_id = Rc::new(());
                }
                studio.mount_range(cx);
                cx.notify();
            });
        });
        canvas.program.job = Some((id, task));
    }

    #[cfg(test)]
    pub(in crate::workspace) fn set_script_dirty(&mut self, dirty: bool) {
        self.canvas.as_mut().unwrap().program.dirty = dirty;
    }

    #[cfg(test)]
    pub(in crate::workspace) fn script_ready(&self) -> bool {
        !self.edits.pending() && self.canvas.as_ref().is_some_and(|c| c.program.ready())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Input {
        Input {
            data: Arc::new(db::result(
                &["name", "n"],
                &[
                    &[Some("A"), Some("1")],
                    &[Some("B"), Some("2")],
                    &[Some("C"), Some("9")],
                ],
            )),
            rows: Arc::from([0, 1, 2]),
        }
    }

    #[test]
    fn controls_reject_invalid_specs_before_returning_a_value() {
        for declaration in [
            r#"toggle_control{id="",label="X",default=true}"#,
            r#"toggle_control{id="a",label="X\nY",default=true}"#,
            r#"toggle_control{id="a",label="X",default=0}"#,
            r#"toggle_control{id="a",label="X",default=true} toggle_control{id="a",label="Y",default=false}"#,
            r#"select_control{id="a",label="X",options={},default="a"}"#,
            r#"select_control{id="a",label="X",options={"a","b"},default="c"}"#,
            r#"select_control{id="a",label="X",options={"a",42},default="a"}"#,
            r#"local a={} for i=1,51 do a[i]="v"..i end select_control{id="a",label="X",options=a,default="v1"}"#,
            r#"slider_control{id="a",label="X",min=1,max=1,step=1,default=1}"#,
            r#"slider_control{id="a",label="X",min=1,max=2,step=0,default=1}"#,
            r#"slider_control{id="a",label="X",min=1,max=2,step=1,default=3}"#,
            r#"slider_control{id="a",label="X",min=1,max=1/0,step=1,default=1}"#,
            r#"slider_control{id="a",label="X",min=1,max=2,step=1,default=0/0}"#,
            r#"for i=1,9 do toggle_control{id="v"..i,label="X",default=true} end"#,
        ] {
            let source = format!(
                r#"{declaration}
                return dashboard{{title="Test",cards={{data_table{{title="Rows"}}}}}}"#
            );
            assert!(visual::evaluate(&source, &[input()]).is_err(), "{source}");
        }
    }

    #[test]
    fn choices_follow_visible_rows_and_history_restores_the_value_used_in_each_run() {
        use visual::controls::Setting;
        let source = r#"local options = {}
            for _,row in rows(0) do options[#options+1]=row.name end
            local name=select_control{id="name",label="Name",options=options,default=options[1]}
            local good=toggle_control{id="good",label="Good",default=true}
            return dashboard{title=name,filter="name",cards={data_table{title="Rows"}}}"#;
        let mut canvas = Canvas::prepare(Board {
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            name: String::new(),
            source: source.into(),
            data: input().data,
            extra: vec![],
            refresh: None,
        })
        .unwrap();
        let apply = |canvas: &mut Canvas, source: &str| {
            let output =
                visual::evaluate_with_values(source, &canvas.inputs(), canvas.program.values())
                    .unwrap();
            canvas.program.dirty = false;
            canvas.accept(output)
        };
        apply(&mut canvas, source).unwrap();
        canvas.program.controls[0].value = Setting::Select("C".into());
        canvas.remember_filters();
        canvas.select(Some(Selection {
            dataset: 0,
            column: 0,
            row: 1,
        }));
        apply(&mut canvas, source).unwrap();
        assert_eq!(canvas.spec.title, "B");
        assert_eq!(
            canvas.program.controls[0].value,
            Setting::Select("B".into())
        );
        assert!(canvas.navigate(false));
        apply(&mut canvas, source).unwrap();
        assert_eq!(canvas.spec.title, "C");
        assert!(canvas.navigate(true));
        apply(&mut canvas, source).unwrap();
        assert_eq!(canvas.spec.title, "B");
        for changed in [
            source.replace("id=\"good\"", "id=\"later\""),
            source.replace(
                "toggle_control{id=\"good\",label=\"Good\",default=true}",
                "slider_control{id=\"good\",label=\"Good\",min=0,max=1,step=1,default=1}",
            ),
            source
                .replace("id=\"good\"", "id=\"tmp\"")
                .replace("id=\"name\"", "id=\"good\"")
                .replace("id=\"tmp\"", "id=\"name\""),
        ] {
            assert!(
                apply(&mut canvas, &changed)
                    .unwrap_err()
                    .contains("same control")
            );
        }
    }

    #[test]
    fn drawing_styles_and_curves_are_checked_before_paint() {
        let good = r#"return dashboard{title="Shapes",cards={
            draw{title="Shapes",shapes={
                {kind="sector",x=20,y=50,r=19,inner=10,start=-90,finish=180,stroke=3,stroke_tone="danger",opacity=0.7,tone="positive",tooltip="First",filter="name",value="A"},
                {kind="arc",x=50,y=50,r=20,start=180,finish=-90,stroke=5},
                {kind="polygon",points={{10,20},{50,40},{75,0}},fill=false},
                {kind="path",points={{10,20},{30,30},{50,40},{75,0}},fill=true},
                {kind="ellipse",x=20,y=20,rx=10,ry=15},
                {kind="diamond",x=10,y=5,w=20,h=20},
                {kind="rect",x=8,y=10,w=8,h=10,fill=false},
            }},
            kpi{title="N",aggregate="count"}
        }}"#;
        let evaluate = |s: &str| visual::evaluate(s, &[input()]).unwrap();
        let result = evaluate(good);
        assert_eq!(result.errors, [None, None]);
        let marks = result.spec.cards[0].shapes.as_ref().unwrap();
        assert!(marks[0].fill && marks[0].closed() && marks[0].stroke == 3.);
        assert_eq!(marks[0].vertices(500., 200.).len(), 110);
        assert!(!marks[1].closed() && marks[2].closed() && !marks[2].fill);
        assert!(marks[3].closed() && marks[3].fill);
        assert_eq!(marks[4].vertices(500., 200.)[0], [150., 40.]);
        assert_eq!(marks[5].vertices(500., 200.)[0], [100., 10.]);
        assert_eq!(marks[6].stroke, 2.);
        let full = evaluate(&good.replace("finish=180", "finish=270"));
        let ring = &full.spec.cards[0].shapes.as_ref().unwrap()[0];
        let vertices = ring.vertices(500., 200.);
        let edges: Vec<_> = ring.outlines(&vertices).map(|v| v.len()).collect();
        assert_eq!(edges, [72, 72]);
        for (from, to) in [
            ("inner=10", "inner=19"),
            ("start=-90", "start=180"),
            ("finish=180", "finish=330"),
            ("stroke=5", "stroke=-1"),
            ("stroke=3", "stroke=100"),
            ("stroke=5", "fill=true"),
            ("opacity=0.7", "opacity=1.1"),
            ("rx=10", "rx=0"),
            ("{30,30},{50,40},", ""),
            ("{50,40},", ""),
        ] {
            let result = evaluate(&good.replace(from, to));
            assert!(result.errors[0].is_some(), "{to}");
            assert!(result.errors[1].is_none());
        }
    }

    #[test]
    fn drawing_validation_checks_roles_colors_and_visible_source_filters_per_card() {
        let mut raw = input();
        raw.rows = Arc::from([2, 0]);
        let good = r#"return dashboard{title="Visuals",cards={
            draw{title="Draw",shapes={
                {kind="rect",x=0,y=10,w=20,h=25,tone="positive",filter="name",value="A"},
                {kind="circle",x=70,y=80,r=2},
                {kind="text",x=85,y=20,label="OK"},
                {kind="line",x=0,y=5,x2=65,y2=5},
                {kind="path",points={{0,0},{10,5},{20,15}}},
                axis{x=0,y=0,x2=0,y2=90,start=10,finish=0}
            }},
            kpi{title="N",aggregate="count"}
        }}"#;
        let evaluate = |s: &str| visual::evaluate(s, std::slice::from_ref(&raw)).unwrap();
        let result = evaluate(good);
        assert_eq!(result.errors, [None, None]);
        let shapes = result.spec.cards[0].shapes.as_ref().unwrap();
        assert_eq!(shapes.len(), 6);
        assert_eq!(shapes[0].filter, Some((0, 0)));
        for (from, to) in [
            ("positive", "#000000"),
            ("value=\"A\"", "value=\"B\""),
            ("r=2", "r=-2"),
            ("w=20", "w=101"),
            ("y=80", "y=101"),
            ("label=\"OK\"", "label=\"OK\",other=2"),
            ("{10,5}", "{10,-1}"),
            ("start=10", "start=0"),
            ("filter=\"name\"", "filter=2"),
            ("finish=0", "finish=1/0"),
        ] {
            let result = evaluate(&good.replace(from, to));
            assert!(result.errors[0].is_some(), "{to}");
            assert!(result.errors[1].is_none());
            assert_eq!(result.spec.cards[1].kind, Kind::Kpi);
        }
    }

    #[test]
    fn computed_rankings_can_shrink_and_filters_preserve_the_original_save_name() {
        let source = r#"local s = series({"name","n"},rows(0))
            return dashboard {title="Rows " .. #s.rows,animate=true,filter="name", cards={
                ranking {title="Leader",data=s,x="name",y="n",aggregate="sum",limit=1},
                kpi {title="Total",data=s,y="n",aggregate="sum"},
                data_table {title="Results",data=s},
                kpi {title="Broken",data=s,y="missing",aggregate="avg"},
                data_table {title="Raw rows"},
            }}"#;
        let mut raw = input();
        let mut canvas = Canvas::prepare(Board {
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            name: String::new(),
            source: source.into(),
            data: raw.data.clone(),
            extra: vec![],
            refresh: None,
        })
        .unwrap();
        assert!(canvas.views.is_empty() && canvas.program.dirty);
        canvas
            .accept(visual::evaluate(source, std::slice::from_ref(&raw)).unwrap())
            .unwrap();
        assert_eq!(canvas.program.computed.len(), 1);
        assert!(matches!(
            canvas.views[1].content,
            Content::Kpi(_, Some(12.))
        ));
        // Rows a script computed are counted in the words any others are.
        assert_eq!(
            canvas.row_label(&canvas.spec.cards[1], &canvas.views[1]),
            Some("3 rows".into())
        );
        let choice = canvas
            .source_key(Selection {
                dataset: 1,
                column: 0,
                row: 0,
            })
            .unwrap();
        canvas.select(Some(choice));
        assert!(canvas.program.dirty);
        canvas.program.dirty = false;
        // The worker gets the selection while the raw table and KPI stay together.
        assert_eq!(
            canvas.projection(canvas.spec.cards[4].dataset).rows.len(),
            3
        );
        assert!(matches!(
            canvas.views[1].content,
            Content::Kpi(_, Some(12.))
        ));
        raw.rows = canvas.inputs()[0].rows.clone();
        assert_eq!(raw.rows.len(), 1);
        canvas
            .accept(visual::evaluate(source, &[raw]).unwrap())
            .unwrap();
        assert_eq!(
            canvas.projection(canvas.spec.cards[4].dataset).rows.len(),
            1
        );
        assert_eq!(canvas.spec.title, "Rows 1");
        assert_eq!(canvas.board.name, "Rows 3");
        assert!(matches!(canvas.views[1].content, Content::Kpi(_, Some(1.))));
        assert_eq!(canvas.projection(1).rows.as_ref(), [0]);
        assert!(matches!(canvas.views[3].content, Content::Error(_)));
    }
}
