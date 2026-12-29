//! A portable snapshot. Keep user strings in escaped text nodes and restrict
//! graphics to the same internally generated SVG as print export.
use super::*;

const HEAD: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
* { box-sizing:border-box }
body { margin:0 auto; max-width:1280px; padding:clamp(12px,3vw,36px); font:16px/1.5 system-ui,sans-serif; color:#1b2c40; background:#edf1f7; overflow-wrap:anywhere }
header, article { padding:20px; border-radius:14px; background:white }
header { margin-bottom:16px; background:#1b2c40; color:white }
h1,h2,p { margin:0 }
h1 { font-size:1.8rem; margin:.3rem 0 }
h2 { font-size:1.1rem; border-left:4px solid var(--ink); padding-left:10px }
small { font-weight:600; letter-spacing:.08em }
nav { margin-top:1em }
a { color:inherit }
li { margin:.25em 0 }
main { display:grid; grid-template-columns:repeat(12,minmax(0,1fr)); gap:16px }
article { grid-column:span var(--span); break-inside:avoid }
article:target { outline:2px solid var(--ink) }
article p { margin-top:8px }
strong { display:block; color:var(--ink); font-size:2rem; margin-top:8px }
.caption { font-size:.9rem; color:#53677d }
.warning { color:#995300 }
.error { color:#b82f47 }
.scroll { overflow-x:auto; margin-top:12px }
.scroll > svg { display:block; width:100%; min-width:var(--minimum) }
table { border-collapse:collapse; width:100%; font-size:.92rem }
th,td { text-align:left; padding:6px 10px; min-width:7em; border-bottom:1px solid #dfe5ee }
th { color:var(--ink) }
article { container-type:inline-size }
.zoom, .zoom + label { display:none }
@container (max-width:540px) {
  .zoom, .zoom + label { display:inline-block; margin:10px 6px 0 0; font-size:.9rem; cursor:pointer }
  .zoom:checked + label + .scroll > svg { min-width:max(720px,var(--full)) }
}
@media(max-width:850px), print { article { grid-column:1/-1 } }
@media print {
  body,header { background:white; color:#1b2c40; padding:0 }
  nav, .zoom, .zoom + label { display:none }
  article { container-type:normal }
  main { display:block }
  .scroll { overflow:visible }
  th,td { min-width:0; padding:3px }
  .scroll > svg { min-width:0; max-height:85vh }
}
</style>"#;

impl Report {
    pub(super) fn html(&self) -> Result<String, String> {
        let mut out = String::from(HEAD);
        let title = escape(&self.title);
        write!(out, "<title>{title}</title></head><body><header><small>DBDELVE · SNAPSHOT</small><h1>{title}</h1><p>{}</p>", escape(&self.summary)).unwrap();
        out.push_str("<nav><details><summary>Jump to a card</summary><ol>");
        for (i, card) in self.cards.iter().enumerate() {
            write!(
                out,
                "<li><a href='#card{i}'>{}</a></li>",
                escape(&card.title)
            )
            .unwrap();
        }
        out.push_str("</ol></details></nav></header><main>");
        for (i, card) in self.cards.iter().enumerate() {
            let color = ink(card.tone.unwrap_or(self.tone));
            let span = if card.wide || card.kind == Kind::Section {
                12
            } else if card.kind == Kind::Kpi {
                card.span.unwrap_or(3).max(3)
            } else {
                card.span.unwrap_or(6).max(4)
            };
            write!(
                out,
                "<article id='card{i}' style='--ink:{color};--span:{span}'><h2>{}</h2>",
                escape(&card.title)
            )
            .unwrap();
            let set = &self.sets[card.dataset];
            let view = self.view(i, card, set);
            if let Some(warning) = &self.warnings[i] {
                write!(out, "<p class='warning'>{}</p>", escape(warning)).unwrap();
            }
            if let Some(label) = &self.labels[i] {
                write!(out, "<p class='caption'>{}</p>", escape(label)).unwrap();
            }
            if !view.caption.is_empty() {
                write!(out, "<p class='caption'>{}</p>", escape(&view.caption)).unwrap();
            }
            match &view.content {
                Content::Error(e) => write!(out, "<p class='error'>{}</p>", escape(e)).unwrap(),
                Content::Prose => {
                    if let Some(body) = &card.body {
                        for line in body.lines() {
                            write!(out, "<p>{}</p>", escape(line)).unwrap();
                        }
                    }
                }
                Content::Kpi(value, _) => {
                    write!(out, "<strong>{}</strong>", escape(value)).unwrap()
                }
                Content::Table => set.html_table(&mut out),
                content => {
                    let w = (span as f32 * 94.).max(500.);
                    let h = match content {
                        Content::Ranking(r) => 40. + r.displayed().len() as f32 * 32.,
                        Content::Heatmap(m) => 60. + m.groups.len() as f32 * 31.,
                        _ => 260.,
                    }
                    .max(card.height.unwrap_or_default() as f32);
                    // Fit the drawing canvas as a unit on phones. Native charts
                    // keep space for their axis labels and can scroll sideways.
                    let minimum = if matches!(content, Content::Drawing(..)) {
                        0
                    } else {
                        460
                    };
                    write!(out, "<input class='zoom' type='checkbox' id='zoom{i}'><label for='zoom{i}'>Enlarge chart</label>").unwrap();
                    write!(out, "<div class='scroll'><svg xmlns='http://www.w3.org/2000/svg' viewBox='-4 -8 {} {}' style='--minimum:{minimum}px;--full:{w}px' role='img'><title>{}</title>", w + 8., h + 16., escape(&card.title)).unwrap();
                    Panel {
                        out: &mut out,
                        w,
                        h,
                        color,
                    }
                    .draw(card, set, content)?;
                    out.push_str("</svg></div>");
                }
            }
            out.push_str("</article>");
            check_size(&out)?;
        }
        out.push_str("</main></body></html>");
        Ok(out)
    }
}

impl Rows {
    fn html_table(&self, out: &mut String) {
        let start = self.page * PAGE;
        let end = (start + PAGE).min(self.visible.len());
        out.push_str("<div class='scroll'><table><thead><tr>");
        for col in self.columns.clone() {
            write!(
                out,
                "<th scope='col'>{}</th>",
                escape(&short(&self.data.columns[col].name))
            )
            .unwrap();
        }
        out.push_str("</tr></thead><tbody>");
        for &r in &self.visible[start..end] {
            out.push_str("<tr>");
            for col in self.columns.clone() {
                let cell = self.data.rows[r].get(col).unwrap_or("NULL");
                write!(out, "<td>{}</td>", escape(&short(cell))).unwrap();
            }
            out.push_str("</tr>");
        }
        write!(out, "</tbody></table></div><p class='caption'>Rows {}–{end} of {} · Columns {}–{} of {}</p>",
            start + usize::from(end > 0), self.visible.len(), self.columns.start + 1, self.columns.end, self.data.columns.len()).unwrap();
    }
}
