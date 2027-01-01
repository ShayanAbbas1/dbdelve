//! Freeze the visible selection before opening the save panel. Only inert
//! data goes to the writer. It has neither the script nor the refresh SQL.
use super::*;
use crate::diagram::{png, svg::escape};
use crate::workspace::exports::{could_not_write, prompt_for_export, write_replacing};
use chart::points::{Bars, Cadence, Data, Mark};
use std::fmt::Write as _;
use visual::drawing::Geometry;

mod html;

struct Rows {
    data: Arc<db::QueryResult>,
    visible: Arc<[usize]>,
    page: usize,
    columns: std::ops::Range<usize>,
}

impl From<&Projection> for Rows {
    fn from(set: &Projection) -> Self {
        Self {
            data: set.data.clone(),
            visible: set.rows.clone(),
            page: set.page,
            columns: set.column_range(),
        }
    }
}

impl Rows {
    fn caption(&self, page: std::ops::Range<usize>) -> String {
        format!(
            "{} · {}",
            table::caption(table::Axis::Row, page, self.visible.len()),
            table::caption(
                table::Axis::Column,
                self.columns.clone(),
                self.data.columns.len()
            )
        )
    }

    fn csv(&self) -> Vec<u8> {
        let mut csv = String::new();
        for row in std::iter::once(None).chain(self.visible.iter().copied().map(Some)) {
            for (i, col) in self.data.columns.iter().enumerate() {
                if i > 0 {
                    csv.push(',');
                }
                let cell = match row {
                    Some(r) => self.data.rows[r].get(i).unwrap_or(""),
                    None => &col.name,
                };
                csv.push_str(&crate::export::csv_field(',', cell));
            }
            csv.push_str("\r\n");
        }
        csv.into_bytes()
    }
}

#[derive(Clone, Copy)]
enum Format {
    Png,
    Html,
    Svg,
    Csv(usize),
}

enum File {
    Csv(Rows),
    Png(Report),
    Svg(Report),
    Html(Report),
}

impl Canvas {
    pub(super) fn export_menu(&self, busy: bool, t: Theme, cx: &Context<Workspace>) -> AnyElement {
        let button = icon_label_button(
            "board-export",
            icon::EXPORT,
            crate::i18n::t("diagram_view.export"),
            Tone::Quiet,
            Control::Standard,
            t,
        )
        .debug_selector(|| "board-export".into());
        if busy || !self.program.ready() || self.spec.cards.len() != self.views.len() {
            return button.disabled(true).into_any_element();
        }
        let revision = self.revision;
        let workspace = cx.weak_entity();
        let cards: Vec<_> = self
            .spec
            .cards
            .iter()
            .zip(&self.views)
            .enumerate()
            .filter_map(|(index, (card, view))| {
                if matches!(
                    view.content,
                    Content::Error(_) | Content::Prose | Content::Drawing(..)
                ) {
                    return None;
                }
                let set = self.projection(card.dataset);
                Some((
                    index,
                    format!(
                        "{} · {}  ({} × {})",
                        index + 1,
                        short(&card.title),
                        set.rows.len(),
                        set.data.columns.len()
                    ),
                ))
            })
            .collect();
        button
            .dropdown_menu(move |mut menu, _, _| {
                let item = |label: String, format: Format| {
                    let workspace = workspace.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        _ = workspace.update(cx, |w, cx| w.export_board(revision, format, cx));
                    })
                };
                menu = menu
                    .scrollable(true)
                    .item(item(
                        crate::i18n::t("boards.export.dashboard_as_png").into(),
                        Format::Png,
                    ))
                    .item(item(
                        crate::i18n::t("boards.export.dashboard_as_html").into(),
                        Format::Html,
                    ))
                    .item(item(
                        crate::i18n::t("boards.export.dashboard_as_svg").into(),
                        Format::Svg,
                    ));
                if !cards.is_empty() {
                    menu = menu.separator().label(crate::i18n::t(
                        "boards.export.csv_filtered_rows_all_columns",
                    ));
                    for (i, label) in &cards {
                        menu = menu.item(item(label.clone(), Format::Csv(*i)));
                    }
                }
                menu
            })
            .into_any_element()
    }
}

impl Workspace {
    fn export_board(&mut self, revision: u64, format: Format, cx: &mut Context<Self>) {
        let Some(canvas) = self
            .board()
            .filter(|s| s.page == Page::View && s.pending.is_none() && !s.edits.pending())
            .and_then(|s| s.canvas.as_ref())
            .filter(|c| c.revision == revision && c.program.ready())
        else {
            return;
        };
        let (stem, extension, file) = match format {
            Format::Png => ("dashboard".into(), "png", File::Png(Report::from(canvas))),
            Format::Html => ("dashboard".into(), "html", File::Html(Report::from(canvas))),
            Format::Svg => ("dashboard".into(), "svg", File::Svg(Report::from(canvas))),
            Format::Csv(i) => {
                let Some(card) = canvas.spec.cards.get(i) else {
                    return;
                };
                (
                    format!("card-{}", i + 1),
                    "csv",
                    File::Csv(canvas.projection(card.dataset).into()),
                )
            }
        };
        let Some(profile) = self.profile() else {
            return;
        };
        let (id, generation) = (profile.id.clone(), profile.generation);
        let chosen = prompt_for_export(&format!("{stem}.{extension}"), cx);
        cx.spawn(async move |workspace, cx| {
            let result = match chosen.await {
                Ok(None) => return,
                Err(error) => Err(error),
                Ok(Some(path)) => {
                    spawn_blocking(cx.background_executor(), move || file.write(&path)).await
                }
            };
            _ = workspace.update(cx, |w, cx| {
                let Some(p) = w.issued_to(&id, generation) else {
                    return;
                };
                match result {
                    Ok(message) => {
                        p.session.notice = Some(message.clone());
                        w.clear_notice_later(id, generation, message, cx);
                    }
                    Err(error) => p.session.notice = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl File {
    fn write(self, path: &std::path::Path) -> Result<String, String> {
        let bytes = match self {
            Self::Csv(rows) => rows.csv(),
            Self::Html(report) => report.html()?.into_bytes(),
            Self::Svg(report) => report.svg()?.into_bytes(),
            Self::Png(report) => png::render(&report.svg()?)?.bytes,
        };
        write_replacing(path, |out| {
            std::io::Write::write_all(out, &bytes).map_err(could_not_write(path))
        })
        .map_err(|e| e.notice(path))?;
        Ok(crate::i18n::tf(
            "boards.export.exported_to",
            &[("path", &(path.display()))],
        ))
    }
}

struct Report {
    title: String,
    summary: String,
    cards: Vec<Card>,
    sets: Vec<Rows>,
    labels: Vec<Option<String>>,
    warnings: Vec<Option<String>>,
    errors: Vec<Option<String>>,
    tone: visual::Tone,
}

impl From<&Canvas> for Report {
    fn from(c: &Canvas) -> Self {
        let mut summary = vec![c.board_coverage()];
        for set in &c.sets {
            if let Some(range) = set.range.as_ref().filter(|r| r.active()) {
                let (start, end) = range.endpoints();
                summary.push(format!("{start} – {end}"));
            }
        }
        let mut filters = std::collections::BTreeMap::<_, Vec<_>>::new();
        for key in c.selections.iter().take(12) {
            let set = &c.sets[key.dataset].data;
            let value = set.rows[key.row]
                .get(key.column)
                .map(short)
                .unwrap_or_else(|| "NULL".into());
            filters
                .entry((key.dataset, key.column))
                .or_default()
                .push(value);
        }
        for ((dataset, column), values) in filters {
            let name = c.filter_label(dataset, column);
            summary.push(format!("{name} = {}", values.join(" or ")));
        }
        if c.selections.len() > 12 {
            summary.push(crate::i18n::tf(
                "boards.export.selections",
                &[("c_selections_len_12", &(c.selections.len() - 12))],
            ));
        }
        for control in &c.program.controls {
            use visual::controls::Setting;
            let value = match &control.value {
                Setting::Select(s) => s.clone(),
                Setting::Slider(n) => n.to_string(),
                Setting::Toggle(on) => if *on {
                    crate::i18n::t("boards.export.on")
                } else {
                    crate::i18n::t("settings_panel.off")
                }
                .into(),
            };
            summary.push(format!("{} = {value}", control.label));
        }
        Self {
            title: c.spec.title.clone(),
            summary: summary.join("   ·   "),
            cards: c.spec.cards.clone(),
            tone: c.spec.tone,
            sets: c
                .sets
                .iter()
                .chain(&c.program.computed)
                .map(Rows::from)
                .collect(),
            labels: c
                .spec
                .cards
                .iter()
                .zip(&c.views)
                .map(|(card, v)| c.shown_row_label(card, v))
                .collect(),
            warnings: c
                .spec
                .cards
                .iter()
                .zip(&c.views)
                .map(|(card, v)| c.warning(card, v))
                .collect(),
            errors: c
                .views
                .iter()
                .map(|v| match &v.content {
                    Content::Error(e) => Some(e.clone()),
                    _ => None,
                })
                .collect(),
        }
    }
}

// A light print palette stays legible on paper regardless of the window's
// backdrop. All strings from a database or script pass through XML escaping.
const INK: &str = "#1b2c40";
const MUTED: &str = "#53677d";
const COLORS: [&str; chart::points::SERIES] = [
    "#2459c5", "#008478", "#ba5424", "#8950b3", "#9c4274", "#687726",
];
fn ink(tone: visual::Tone) -> &'static str {
    match tone {
        visual::Tone::Accent => COLORS[0],
        visual::Tone::Positive => COLORS[1],
        visual::Tone::Warning => "#995300",
        visual::Tone::Danger => "#b82f47",
    }
}

fn text(out: &mut String, x: f32, y: f32, width: f32, size: f32, color: &str, value: &str) {
    let limit = (width / (size * 0.6)) as usize;
    let mut label: String = value.chars().take(limit).collect();
    if label.len() < value.len() {
        label.pop();
        label.push('…');
    }
    write!(
        out,
        "<text x='{x}' y='{y}' fill='{color}' font-size='{size}'>{}</text>",
        escape(&label)
    )
    .unwrap();
}

fn check_size(body: &str) -> Result<(), String> {
    if body.len() > 12 * 1024 * 1024 {
        return Err(crate::i18n::t("boards.export.too_many_marks_for_one_file_filter").into());
    }
    Ok(())
}

impl Report {
    fn view(&self, i: usize, card: &Card, set: &Rows) -> View {
        if let Some(error) = &self.errors[i] {
            View {
                content: Content::Error(error.clone()),
                caption: String::new(),
                skipped: 0,
            }
        } else {
            project(&set.data, card, &set.visible)
        }
    }

    fn svg(&self) -> Result<String, String> {
        let layout: Vec<_> = self
            .cards
            .iter()
            .map(|c| {
                (
                    c.kind == Kind::Kpi,
                    c.wide || c.kind == Kind::Section,
                    // A narrow interactive card can scroll. Reserve enough
                    // space for the axes and numeric labels on paper.
                    c.span.map(|span| {
                        span.max(match c.kind {
                            Kind::Kpi => 3,
                            Kind::Heatmap | Kind::Table => 8,
                            _ => 4,
                        })
                    }),
                )
            })
            .collect();
        let mut body = String::new();
        text(&mut body, 36., 52., 1190., 28., INK, &self.title);
        let mut y = 81.;
        // Controls and filters can both be long. One truncated line could
        // make reports with very different selections look identical.
        for chunk in self.summary.chars().collect::<Vec<_>>().chunks(115) {
            text(
                &mut body,
                36.,
                y,
                1190.,
                15.,
                MUTED,
                &chunk.iter().collect::<String>(),
            );
            y += 21.;
        }
        y += 8.;
        let width = 1200.;
        for row in grid_rows(&layout, width) {
            // Measure once, then draw at a shared height like the live grid.
            let mut panels = Vec::with_capacity(row.len());
            let mut height = 0f32;
            for i in row.clone() {
                let card = &self.cards[i];
                let w = (width + GAP)
                    * layout[i]
                        .2
                        .map_or(1. / row.len() as f32, |n| n as f32 / 12.)
                    - GAP;
                let set = &self.sets[card.dataset];
                let view = self.view(i, card, set);
                let required = match &view.content {
                    Content::Kpi(..) => 146.,
                    Content::Prose if card.kind == Kind::Section => 66.,
                    Content::Prose => {
                        let width = ((w - 40.) / 9.).max(1.) as usize;
                        let lines: usize = card
                            .body
                            .as_deref()
                            .unwrap_or_default()
                            .lines()
                            .map(|line| line.chars().count().max(1).div_ceil(width))
                            .sum();
                        80. + lines as f32 * 20.
                    }
                    Content::Ranking(r) => 120. + r.displayed().len() as f32 * 32.,
                    Content::Heatmap(h) => 145. + h.groups.len() as f32 * 31.,
                    _ => 330.,
                };
                let extra = if self.labels[i].is_some() { 18. } else { 0. };
                height = height.max((required + extra).max(card.height.unwrap_or(0) as f32));
                panels.push((i, w, card, set, view));
            }
            let mut x = 36.;
            let h = height;
            for (i, w, card, set, view) in panels {
                write!(body,"<g transform='translate({x} {y})'><rect width='{w}' height='{h}' fill='white' rx='14'/><clipPath id='card{i}'><rect width='{w}' height='{h}'/></clipPath><g clip-path='url(#card{i})'>").unwrap();
                let color = ink(card.tone.unwrap_or(self.tone));
                write!(body, "<circle cx='22' cy='28' r='5' fill='{color}'/>").unwrap();
                text(&mut body, 37., 34., w - 48., 18., INK, &card.title);
                let caption = self.warnings[i].as_ref().map_or_else(
                    || view.caption.clone(),
                    |s| {
                        if view.caption.is_empty() {
                            s.clone()
                        } else {
                            format!("{s} · {}", view.caption)
                        }
                    },
                );
                let mut top = if caption.is_empty() { 52. } else { 74. };
                if let Some(label) = &self.labels[i] {
                    text(&mut body, 20., top, w - 40., 11., MUTED, label);
                    top += 18.;
                }
                text(
                    &mut body,
                    20.,
                    56.,
                    w - 40.,
                    13.,
                    if self.warnings[i].is_some() {
                        ink(visual::Tone::Warning)
                    } else {
                        MUTED
                    },
                    &caption,
                );
                write!(body, "<g transform='translate(20 {top})'>").unwrap();
                let mut panel = Panel {
                    out: &mut body,
                    w: w - 40.,
                    h: h - top - 18.,
                    color,
                };
                panel.draw(card, set, &view.content)?;
                body.push_str("</g></g></g>");
                check_size(&body)?;
                x += w + GAP;
            }
            y += height + GAP;
        }
        Ok(format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='1272' height='{height}' viewBox='0 0 1272 {height}' font-family='sans-serif'><rect width='100%' height='100%' fill='#edf1f7'/>{body}</svg>",
            height = y + 22.
        ))
    }
}

struct Panel<'a> {
    out: &'a mut String,
    w: f32,
    h: f32,
    color: &'static str,
}

impl Panel<'_> {
    fn draw(&mut self, card: &Card, set: &Rows, content: &Content) -> Result<(), String> {
        let (w, h, accent) = (self.w, self.h, self.color);
        let out = &mut *self.out;
        match content {
            Content::Error(error) => text(out, 0., 20., w, 14., ink(visual::Tone::Danger), error),
            Content::Prose => {
                let size = 15.;
                let per = (w / 9.).max(1.) as usize;
                let mut y = 18.;
                for line in card.body.as_deref().unwrap_or_default().lines() {
                    let chars: Vec<_> = line.chars().collect();
                    if chars.is_empty() {
                        y += 20.;
                    }
                    for chunk in chars.chunks(per) {
                        if y > h {
                            return Err(crate::i18n::t(
                                "boards.export.a_note_does_not_fit_increase_the",
                            )
                            .into());
                        }
                        text(out, 0., y, w, size, INK, &chunk.iter().collect::<String>());
                        y += 20.;
                    }
                }
            }
            Content::Kpi(display, _) => {
                let size = (w / (display.chars().count().max(1) as f32 * 0.65)).min(36.);
                text(out, 0., h.min(42.), w, size, accent, display);
            }
            Content::Table => {
                let start = set.page * PAGE;
                let end = (start + PAGE).min(set.visible.len());
                let width = w / set.columns.len().max(1) as f32;
                for (col, i) in set.columns.clone().enumerate() {
                    let x = col as f32 * width;
                    text(
                        out,
                        x,
                        19.,
                        width - 6.,
                        13.,
                        accent,
                        &set.data.columns[i].name,
                    );
                    for (j, &r) in set.visible[start..end].iter().enumerate() {
                        text(
                            out,
                            x,
                            49. + j as f32 * 28.,
                            width - 6.,
                            13.,
                            INK,
                            set.data.rows[r].get(i).unwrap_or("NULL"),
                        );
                    }
                }
                text(out, 0., h - 3., w, 12., MUTED, &set.caption(start..end));
            }
            Content::Ranking(rank) => {
                let max = rank.displayed().map(|(_, v, _)| v.abs()).fold(0., f64::max);
                let signed = rank.displayed().any(|(_, v, _)| v < 0.);
                let step = h / rank.displayed().len().max(1) as f32;
                for (i, (label, n, display)) in rank.displayed().enumerate() {
                    let y = (i as f32 + 0.5) * step - 9.;
                    let span = if signed { w * 0.20 } else { w * 0.40 };
                    let width = if max > 0. {
                        span * (n.abs() / max) as f32
                    } else {
                        0.
                    };
                    let x =
                        w * 0.28 + if signed { span } else { 0. } - if n < 0. { width } else { 0. };
                    text(out, 0., y + 15., w * 0.27, 13., INK, label);
                    text(out, w * 0.7, y + 15., w * 0.3, 13., INK, display);
                    write!(
                        out,
                        "<rect x='{x}' y='{y}' width='{width}' height='18' rx='3' fill='{accent}'/>"
                    )
                    .unwrap();
                }
            }
            Content::Heatmap(m) => {
                let width = w / (m.x.len() + 1) as f32;
                for (i, key) in m.x.iter().enumerate() {
                    text(
                        out,
                        (i + 1) as f32 * width,
                        15.,
                        width,
                        12.,
                        INK,
                        &key.label,
                    );
                }
                for (j, key) in m.groups.iter().enumerate() {
                    let y = 25. + j as f32 * 31.;
                    text(out, 0., y + 18., width, 12., INK, &key.label);
                    for i in 0..m.x.len() {
                        let x = (i + 1) as f32 * width;
                        if let Some((v, label)) = &m.cells[j * m.x.len() + i] {
                            let fill = if *v < 0. {
                                ink(visual::Tone::Danger)
                            } else {
                                accent
                            };
                            write!(out,"<rect x='{x}' y='{y}' width='{}' height='28' rx='3' fill='{fill}' opacity='{}'/>",width-2.,0.08+0.4*m.strength(*v)).unwrap();
                            text(out, x + 3., y + 18., width - 5., 12., INK, label);
                        }
                    }
                }
            }
            Content::Plot(p, _) => {
                let mut points = Data {
                    marks: p
                        .points
                        .iter()
                        .enumerate()
                        .map(|(i, (_, v))| Mark {
                            x: i as f64,
                            y: *v,
                            group: 0,
                        })
                        .collect(),
                    bands: p.points.iter().map(|(label, _)| label.clone()).collect(),
                    groups: Vec::new(),
                    cadence: None,
                };
                if card.kind == Kind::Line {
                    points.use_time_axis();
                }
                self.chart(card, &points);
            }
            Content::Series(series) => self.chart(card, &series.points),
            Content::Scatter(points) => self.chart(card, points),
            Content::Map(map) => self.map(&map.layer(&set.data, &set.visible))?,
            Content::Drawing(..) => self.drawing(card),
        }
        Ok(())
    }

    fn chart(&mut self, card: &Card, data: &Data) {
        let out = &mut *self.out;
        if data.marks.is_empty() {
            text(
                out,
                0.,
                20.,
                self.w,
                14.,
                MUTED,
                crate::i18n::t("boards.export.no_values"),
            );
            return;
        }
        let left = 68.;
        let width = (self.w - left - 20.).max(1.);
        let height = self.h - 56.;
        let x = data.x_domain();
        let bars = (card.kind == Kind::Bar).then(|| Bars::new(data, card.stacked));
        let y = data.y_domain(bars.as_ref());
        let point = |m: &Mark| {
            (
                left + width * x.position(m.x),
                height * (1. - y.position(m.y)),
            )
        };
        let color = |i: usize| {
            if card.group.is_some() {
                COLORS[i]
            } else {
                self.color
            }
        };
        let number = visual::Format::Compact;
        let levels = if y.0 == y.1 {
            vec![y.0]
        } else {
            vec![y.0, (y.0 + y.1) / 2., y.1]
        };
        for v in levels {
            let pos = height * (1. - y.position(v));
            text(out, 0., pos + 5., left - 4., 12., MUTED, &number.display(v));
            write!(out, "<path d='M{left} {pos}h{width}' stroke='#dfe5ee'/>").unwrap();
        }
        // One path per continuous run keeps dense series within the file
        // budget. Never bridge a missing date, category or group boundary.
        if matches!(card.kind, Kind::Area | Kind::Line) {
            for run in data.marks.chunk_by(|a, b| data.connects(a, b)) {
                if run.len() < 2 {
                    continue;
                }
                let ink = color(run[0].group);
                let (first, y0) = point(&run[0]);
                let mut path = format!("M{first} {y0}");
                let mut last = first;
                for mark in &run[1..] {
                    let (x1, y1) = point(mark);
                    write!(path, "L{x1} {y1}").unwrap();
                    last = x1;
                }
                if card.kind == Kind::Area {
                    let base = height * (1. - y.position(0.));
                    write!(out,"<path d='{path}L{last} {base}L{first} {base}Z' fill='{ink}' opacity='.17'/>").unwrap();
                }
                write!(out,"<path d='{path}' stroke='{ink}' stroke-width='2' stroke-linejoin='round' fill='none'/>").unwrap();
            }
        }
        for (i, m) in data.marks.iter().enumerate() {
            let (px1, py1) = point(m);
            let ink = color(m.group);
            if let Some(bars) = &bars {
                let frame = bars.frame(data, i, gpui::size(px(width), px(height)));
                write!(
                    out,
                    "<rect x='{}' y='{}' width='{}' height='{}' fill='{ink}'/>",
                    left + f32::from(frame.left()),
                    f32::from(frame.top()),
                    f32::from(frame.size.width),
                    f32::from(frame.size.height)
                )
                .unwrap();
                continue;
            }
            let prev = i
                .checked_sub(1)
                .map(|j| &data.marks[j])
                .filter(|p| data.connects(p, m));
            if card.kind == Kind::Scatter || data.marks.len() <= 256 || prev.is_none() {
                let r = if card.kind == Kind::Scatter && data.marks.len() > chart::LIMIT {
                    2
                } else {
                    3
                };
                write!(out, "<circle cx='{px1}' cy='{py1}' r='{r}' fill='{ink}'/>").unwrap();
            }
        }
        let ticks = if matches!(data.cadence, Some(Cadence::Month)) {
            x.month_ticks(width)
        } else if data.cadence.is_none() && !data.bands.is_empty() {
            x.band_ticks(&data.bands, width, 12.)
        } else if x.0 == x.1 {
            vec![x.0]
        } else {
            vec![x.0, x.1]
        };
        for v in ticks {
            let label = if let Some(cadence) = data.cadence {
                let d = time::Date::from_julian_day(v as i32).expect("validated date");
                match cadence {
                    Cadence::Day => d.to_string(),
                    Cadence::Month => format!("{:04}-{:02}", d.year(), u8::from(d.month())),
                }
            } else if data.bands.is_empty() {
                number.display(v)
            } else {
                data.bands[v as usize].clone()
            };
            let pos = if bars.is_some() {
                (v as f32 + 0.5) / data.bands.len() as f32
            } else {
                x.position(v)
            };
            let n = label.chars().count().min(12) as f32 * 7.2;
            text(
                out,
                (left + width * pos - n / 2.).min(self.w - n),
                height + 21.,
                n + 2.,
                12.,
                MUTED,
                &label,
            );
        }
        if card.group.is_some() {
            let step = self.w / data.groups.iter().filter(|s| !s.is_empty()).count().max(1) as f32;
            let mut offset = 0.;
            for (i, name) in data
                .groups
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.is_empty())
            {
                text(out, offset, height + 48., step - 4., 13., color(i), name);
                offset += step;
            }
        }
    }

    fn drawing(&mut self, card: &Card) {
        let x = |v: f32| v * self.w / 100.;
        let y = |v: f32| v * self.h / 100.;
        let out = &mut *self.out;
        write!(
            out,
            "<svg width='{}' height='{}' overflow='hidden'>",
            self.w, self.h
        )
        .unwrap();
        for shape in card.shapes.iter().flat_map(|s| s.iter()) {
            let c = shape.tone.map_or(self.color, ink);
            let fill = if shape.fill { c } else { "none" };
            let outline = shape.stroke_tone.map_or(c, ink);
            let width = shape.stroke;
            // GPUI draws closed paths in two passes. Preserve the overlap
            // between a translucent fill and its independently painted edge.
            let alpha = shape.opacity;
            if shape.fill
                && width > 0.
                && !matches!(
                    shape.geometry,
                    Geometry::Rect { .. } | Geometry::Circle { .. }
                )
            {
                write!(out, "<g fill-opacity='{alpha}' stroke-opacity='{alpha}'>").unwrap();
            } else {
                write!(out, "<g opacity='{alpha}'>").unwrap();
            }
            if let Some(tip) = &shape.tooltip {
                write!(out, "<title>{}</title>", escape(tip)).unwrap();
            }
            match &shape.geometry {
                // SVG centers a stroke. Inset it to match GPUI's inner
                // border, which covers the whole mark on very small quads.
                Geometry::Rect { x: a, y: b, w, h } => {
                    let (w, h) = (x(*w), y(*h));
                    let (width, fill) = if width * 2. >= w.min(h) {
                        (0., outline)
                    } else {
                        (width, fill)
                    };
                    write!(out, "<rect x='{}' y='{}' width='{}' height='{}' fill='{fill}' stroke='{outline}' stroke-width='{width}'/>",
                    x(*a)+width/2.,y(*b)+width/2.,w-width,h-width).unwrap();
                }
                Geometry::Circle { x: a, y: b, r } => {
                    let r = x(*r).min(y(*r));
                    let (width, fill) = if width >= r {
                        (0., outline)
                    } else {
                        (width, fill)
                    };
                    write!(out, "<circle cx='{}' cy='{}' r='{}' fill='{fill}' stroke='{outline}' stroke-width='{width}'/>",
                        x(*a), y(*b), r-width/2.).unwrap();
                }
                Geometry::Text { x: a, y: b, label } => {
                    let n = (label.chars().count() as f32 * 7.8).min(self.w);
                    text(
                        out,
                        x(*a).min(self.w - n),
                        (y(*b) + 13.).min(self.h),
                        n + 1.,
                        13.,
                        c,
                        label,
                    );
                }
                Geometry::Line { x: a, y: b, x2, y2 }
                | Geometry::Axis {
                    x: a, y: b, x2, y2, ..
                } => {
                    write!(
                        out,
                        "<path d='M{} {}L{} {}' stroke='{outline}' stroke-width='{width}'/>",
                        x(*a),
                        y(*b),
                        x(*x2),
                        y(*y2)
                    )
                    .unwrap();
                    if let Geometry::Axis { start, finish, .. } = shape.geometry {
                        for i in 0..=4 {
                            let t = i as f32 / 4.;
                            let value = visual::Format::Compact
                                .display(start + (finish - start) * f64::from(t));
                            text(
                                out,
                                (x(a + (x2 - a) * t) + 4.).min(self.w - 35.),
                                (y(b + (y2 - b) * t) + 15.).min(self.h),
                                70.,
                                12.,
                                MUTED,
                                &value,
                            );
                        }
                    }
                }
                _ => {
                    let element = if shape.closed() {
                        "polygon"
                    } else {
                        "polyline"
                    };
                    let mut contour = |points: &[[f32; 2]], fill: &str, stroke: &str| {
                        write!(out, "<{element} points='").unwrap();
                        for [a, b] in points {
                            write!(out, "{a},{b} ").unwrap();
                        }
                        write!(out,"' stroke='{stroke}' stroke-width='{width}' fill='{fill}' fill-rule='evenodd'/>").unwrap();
                    };
                    let vertices = shape.vertices(self.w, self.h);
                    if shape.fill {
                        contour(&vertices, fill, "none");
                    }
                    if width > 0. {
                        for points in shape.outlines(&vertices) {
                            contour(points, "none", outline);
                        }
                    }
                }
            }
            out.push_str("</g>");
        }
        out.push_str("</svg>");
    }

    fn map(&mut self, layer: &crate::map::Layer) -> Result<(), String> {
        use crate::map::{Shape, Vec2};
        let Some(bounds) = layer.bounds else {
            text(
                self.out,
                0.,
                20.,
                self.w,
                14.,
                MUTED,
                crate::i18n::t("boards.export.no_locations"),
            );
            return Ok(());
        };
        let span = Vec2::new(bounds.max.x - bounds.min.x, bounds.max.y - bounds.min.y);
        let scale = (f64::from(self.w - 10.) / span.x).min(f64::from(self.h - 10.) / span.y);
        let scale = if scale.is_finite() { scale } else { 1. };
        let xy = |p: Vec2| {
            (
                (p.x - bounds.min.x - span.x / 2.) * scale + f64::from(self.w) / 2.,
                (p.y - bounds.min.y - span.y / 2.) * scale + f64::from(self.h) / 2.,
            )
        };
        let ink = self.color;
        let mut vertices = 0;
        for shape in layer.features.iter().flat_map(|f| &f.shapes) {
            vertices += shape.coords().count();
            if vertices > 50000 {
                return Err(
                    crate::i18n::t("boards.export.this_map_is_too_detailed_to_export").into(),
                );
            }
            let path = |out: &mut String, line: &[Vec2]| {
                for (i, p) in line.iter().enumerate() {
                    let (x, y) = xy(*p);
                    write!(out, "{}{x:.2} {y:.2}", if i == 0 { 'M' } else { 'L' }).unwrap();
                }
            };
            match shape {
                Shape::Point(p) => {
                    let (x, y) = xy(*p);
                    write!(self.out, "<circle cx='{x}' cy='{y}' r='3' fill='{ink}'/>").unwrap();
                }
                Shape::Line(line) => {
                    self.out.push_str("<path d='");
                    path(self.out, line);
                    write!(self.out, "' stroke='{ink}' fill='none'/>").unwrap();
                }
                Shape::Polygon(rings) => {
                    self.out.push_str("<path d='");
                    for ring in rings {
                        path(self.out, ring);
                    }
                    write!(
                        self.out,
                        "' stroke='{ink}' fill='{ink}' fill-opacity='.2' fill-rule='evenodd'/>"
                    )
                    .unwrap();
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_area_exports_every_point_and_leaves_breaks_open() {
        let card: Card =
            serde_json::from_str(r#"{"kind":"area","title":"Detail","x":0,"y":1}"#).unwrap();
        let data = Data {
            marks: (0..100_000)
                .map(|i| Mark {
                    x: (i + if i >= 50_000 { 2 } else { 0 }) as f64,
                    y: ((i * 71) % 400) as f64,
                    group: 0,
                })
                .collect(),
            ..Default::default()
        };
        let mut out = String::new();
        Panel {
            out: &mut out,
            w: 640.,
            h: 300.,
            color: INK,
        }
        .chart(&card, &data);
        assert_eq!(out.matches("opacity='.17'").count(), 2);
        assert_eq!(out.matches("stroke-linejoin='round'").count(), 2);
        assert_eq!(out.matches('L').count(), 200_000);
        check_size(&out).unwrap();
        println!("100,000-point area chart exported in {} bytes", out.len());
    }

    #[test]
    fn a_grouped_line_keeps_both_empty_end_bands_in_exports() {
        let card: Card = serde_json::from_str(
            r#"{"kind":"line","title":"Revenue","x":0,"group":1,"y":2,"aggregate":"sum"}"#,
        )
        .unwrap();
        let data = db::result(
            &["month", "channel", "revenue"],
            &[
                &[Some("Jan"), Some("Direct"), None],
                &[Some("Feb"), Some("Direct"), Some("10")],
                &[Some("Mar"), Some("Direct"), Some("20")],
                &[Some("Apr"), Some("Direct"), None],
            ],
        );
        let Content::Series(series) = project(&data, &card, &[0, 1, 2, 3]).content else {
            panic!()
        };
        let points = &series.points;
        assert_eq!(points.x_domain().position(points.marks[0].x), 1. / 3.);
        let mut out = String::new();
        Panel {
            out: &mut out,
            w: 360.,
            h: 240.,
            color: INK,
        }
        .chart(&card, points);
        for label in ["Jan", "Feb", "Mar", "Apr"] {
            assert!(out.contains(&format!(">{label}</text>")));
        }
    }

    #[test]
    fn drawing_exports_keep_thick_borders_inside_the_frame_and_rings_open() {
        let source = r#"return dashboard{title="Marks",cards={draw{title="Shapes",shapes={
            {kind="rect",x=0,y=0,w=100,h=100,stroke=12,fill=false},
            {kind="circle",x=50,y=50,r=20,stroke=4,fill=false},
            {kind="sector",x=50,y=50,r=40,inner=30,start=0,finish=360,fill=false},
            {kind="diamond",x=10,y=10,w=30,h=40,stroke=2,opacity=0.5},
        }}}}"#;
        let input = visual::script::Input {
            data: Arc::new(db::result(&["x"], &[&[Some("1")]])),
            rows: Arc::from([0]),
        };
        let result = visual::evaluate(source, &[input]).unwrap();
        assert_eq!(result.errors, [None]);
        let mut out = String::new();
        Panel {
            out: &mut out,
            w: 100.,
            h: 100.,
            color: INK,
        }
        .drawing(&result.spec.cards[0]);
        assert!(out.contains("x='6' y='6' width='88' height='88'"));
        assert!(out.contains("cx='50' cy='50' r='18'"));
        assert!(out.contains("fill-opacity='0.5' stroke-opacity='0.5'"));
        assert_eq!(out.matches("<polygon ").count(), 4);
    }

    #[test]
    fn print_uses_the_measured_values_escapes_labels_and_marks_partial_data() {
        let mut input = db::result(
            &["ordered_at", "region", "amount"],
            &[
                &[Some("2025-01-15"), Some("East & West"), Some("100")],
                &[Some("2025-03-12"), Some("<Coast>"), Some("250")],
            ],
        );
        input.capped_from = Some(3);
        let source = include_str!("../../../docs/examples/monthly-revenue.luau");
        let mut c = Canvas::prepare(Board {
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
            name: "Local".into(),
            source: source.into(),
            data: Arc::new(input),
            refresh: None,
            extra: vec![],
        })
        .unwrap();
        let result = visual::evaluate(source, &c.inputs()).unwrap();
        c.spec = result.spec;
        c.project_evaluated(result.computed, result.errors);
        let mut report = Report::from(&c);
        report.title = "</title><script>alert(1)</script>".into();
        let html = report.html().unwrap();
        assert!(html.contains("&lt;/title&gt;&lt;script&gt;"));
        assert!(!html.contains("<script") && !html.contains("local monthly"));
        assert!(html.contains("default-src 'none'") && html.contains("&lt;Coast&gt;"));
        assert!(html.contains("$350.00") && html.contains("2025-02"));
        assert_eq!(html.matches("Partial data").count(), 5);
        report.summary = format!("{} · Last control = On", "a".repeat(230));
        let svg = report.svg().unwrap();
        assert!(svg.contains("control = On"));
        assert!(svg.contains("East &amp; West"));
        assert!(svg.contains("&lt;Coast&gt;"));
        assert!(svg.contains("$350.00") && svg.contains("2025-02"));
        assert_eq!(svg.matches("Partial data").count(), 5);
        // Every card here is a total, so none counts the rows behind it.
        for count in ["calculated rows", "First 2 rows"] {
            assert!(!svg.contains(count) && !html.contains(count), "{count}");
        }
        // The shorter ranking shares a baseline with the time series.
        assert_eq!(svg.matches("height='330' fill='white'").count(), 2);
        assert!(!svg.contains("local monthly") && !svg.contains("2025-01-15"));
        resvg::usvg::Tree::from_str(&svg, &Default::default()).unwrap();
    }
}
