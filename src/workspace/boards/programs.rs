//! A running job belongs to a specific canvas, even while another tab is
//! active. Dropping a tab drops its task. During slider drags, coalesce the
//! changes into one new run with the latest selection.
use super::*;
use visual::{Evaluated, script::Input};

#[derive(Default)]
pub(super) struct Program {
    pub(super) invalid_number: bool,
    pub(super) active: bool,
    pub(super) dirty: bool,
    job: Option<(u64, gpui::Task<()>)>,
    pub(super) failure: Option<String>,
    pub(super) computed: Vec<Projection>,
    pub(super) errors: Vec<Option<String>>,
}

impl Program {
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
        board.validate_size()?;
        visual::check_script(&board.source)?;
        let spec = visual::Board {
            title: if board.name.is_empty() {
                "Building dashboard…".into()
            } else {
                board.name.clone()
            },
            filter: None,
            range: None,
            filters: vec![],
            animate: false,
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

    fn accept(&mut self, result: Evaluated) -> Result<(), String> {
        let Evaluated {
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
                return Err("Keep the same filter and range columns when filtering.".into());
            }
            self.spec = spec;
        }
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
        self.program.errors = errors;
        self.program.failure = None;
        self.project_cards();
    }

    pub(super) fn inputs(&self) -> Vec<Input> {
        self.sets
            .iter()
            .map(|s| Input {
                data: s.data.clone(),
                rows: s.rows.clone(),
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
        let source = canvas.board.source.clone();
        let worker = spawn_blocking(cx.background_executor(), move || {
            visual::evaluate(&source, &inputs)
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
                        canvas.program.failure = Some(error.clone());
                        canvas.generation = Rc::new(());
                        if canvas.spec.cards.is_empty() {
                            canvas.spec.title = "Dashboard error".into();
                        }
                        for view in &mut canvas.views {
                            view.content =
                                Content::Error("Could not calculate this selection.".into());
                            view.caption.clear();
                        }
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
            rows: vec![0, 1, 2],
        }
    }

    #[test]
    fn drawing_validation_checks_roles_colors_and_visible_source_filters_per_card() {
        let mut raw = input();
        raw.rows = vec![2, 0];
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
            }}"#;
        let mut raw = input();
        let mut canvas = Canvas::prepare(Board {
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
        raw.rows.clone_from(&canvas.sets[0].rows);
        canvas
            .accept(visual::evaluate(source, &[raw]).unwrap())
            .unwrap();
        assert_eq!(canvas.spec.title, "Rows 1");
        assert_eq!(canvas.board.name, "Rows 3");
        assert!(matches!(canvas.views[1].content, Content::Kpi(_, Some(1.))));
        assert_eq!(canvas.projection(1).rows, [0]);
        assert!(matches!(canvas.views[3].content, Content::Error(_)));
    }
}
