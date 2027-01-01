//! The diagram as an SVG file: what the canvas draws at 100%, in the theme's
//! opaque tones, wherever the user left each card and whatever size they gave
//! it. Text is `<text>` in the app's families, so the file stays editable and
//! searchable; the PNG export sets it from the same document.

use std::borrow::Cow;
use std::fmt::Write;

use crate::db::{GraphColumn, KeyTarget, SchemaGraph};
use crate::theme::color::Srgb;

use super::geometry::{
    Detail, FRAME_TITLE, HEADER_HEIGHT, ROW_HEIGHT, Rect, Segment, Stroke, type_room,
};
use super::layout::{Layout, Subject};
use super::schema_color::{FRAME_OPACITY, HEADER_ACCENT_HEIGHT, HEADER_OPACITY, SchemaColors};

/// Room around the drawn diagram, in pixels at 100%.
pub const MARGIN: f32 = 32.0;
/// The band above a drawing with frames that the database's name is set in.
const HEADING: f32 = 48.0;
const CARD_PAD: f32 = 10.0;
const ICON_GAP: f32 = 6.0;
const EDGE_WIDTH: f32 = 1.25;
const ELLIPSIS: char = '…';

/// The tones a file is drawn in, every one opaque: glass has no backdrop in
/// a file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub canvas: Srgb,
    pub card: Srgb,
    pub header: Srgb,
    pub border: Srgb,
    pub text: Srgb,
    pub muted: Srgb,
    pub edge: Srgb,
    pub primary: Srgb,
    pub foreign: Srgb,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub palette: Palette,
    /// The chrome family, which names are set in.
    pub chrome: String,
    /// The grid family, which types are set in.
    pub grid: String,
    pub name_size: f32,
    pub type_size: f32,
}

/// What a level of detail at 100% draws: every column, or with Keys only on,
/// the key columns.
pub fn detail(layout: &Layout) -> Detail {
    layout.detail(1.0)
}

/// What the file covers, in world units: the drawing and its margin.
pub fn frame(layout: &Layout) -> Rect {
    layout.bounds().inflate(MARGIN)
}

/// The name a card shows: its table's, schema-qualified in a graph of more
/// than one schema, or a stub's schema-qualified one.
pub fn card_name(graph: &SchemaGraph, subject: Subject) -> Cow<'_, str> {
    let table = |table: u32| {
        let table = &graph.tables[table as usize];
        match graph.schemas.len() > 1 {
            true => Cow::Owned(format!("{}.{}", table.schema, table.name)),
            false => Cow::Borrowed(&*table.name),
        }
    };
    match subject {
        Subject::Table(index) => table(index),
        Subject::Stub(key) => match &graph.keys[key as usize].referenced {
            KeyTarget::Elsewhere { schema, table } => Cow::Owned(format!("{schema}.{table}")),
            KeyTarget::Table { table: index, .. } => table(*index),
        },
    }
}

/// The SVG document for `layout`, a layout of `graph`. A layout with frames
/// is titled with `database`, the one its schemas are in, where it is known.
pub fn svg(graph: &SchemaGraph, layout: &Layout, style: &Style, database: Option<&str>) -> String {
    let detail = detail(layout);
    let schema_colors = SchemaColors::new(graph);
    let heading = database.filter(|_| !layout.groups.is_empty());
    let mut frame = frame(layout);
    if heading.is_some() {
        (frame.y, frame.height) = (frame.y - HEADING, frame.height + HEADING);
    }
    let title = match heading {
        Some(database) => Cow::Borrowed(database),
        None => Cow::Owned(graph.schemas.join(", ")),
    };
    let p = &style.palette;
    let mut out = String::with_capacity(512 + layout.cards.len() * 1024);
    let (chrome, grid) = (
        family(
            &style.chrome,
            "system-ui, -apple-system, 'Segoe UI', sans-serif",
        ),
        family(&style.grid, "ui-monospace, Menlo, Consolas, monospace"),
    );
    let icon_size = icon_size(style);
    // Written only where there are frames, so a drawing of one schema is
    // the same file it was before frames.
    let frame_style = match layout.groups.is_empty() {
        true => String::new(),
        false => format!(
            ".frame{{fill:{header};fill-opacity:0.35;stroke:{border};stroke-width:1}}\n\
             .frame-title{{font-family:{chrome};font-size:{name_size}px;font-weight:600;fill:{muted}}}\n\
             .heading{{font-family:{chrome};font-size:{heading_size}px;font-weight:600;fill:{text}}}\n",
            header = hex(style.palette.header),
            border = hex(style.palette.border),
            name_size = num(style.name_size),
            heading_size = num(style.name_size * 1.5),
            muted = hex(style.palette.muted),
            text = hex(style.palette.text),
        ),
    };
    _ = write!(
        out,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xml:space="preserve" width="{w}" height="{h}" viewBox="{x} {y} {w} {h}">
<title>{title}</title>
<style>
.card{{fill:{card}}}
.head{{fill:{header}}}
.edge{{fill:{edge_fill}}}
.outline{{fill:none;stroke:{border};stroke-width:1}}
.edges{{fill:none;stroke:{edge};stroke-width:{edge_width};stroke-linecap:round;stroke-linejoin:round}}
.name{{font-family:{chrome};font-size:{name_size}px;fill:{text}}}
.title{{font-weight:600}}
.type{{font-family:{grid};font-size:{type_size}px;fill:{muted};text-anchor:end}}
.more{{font-family:{chrome};font-size:{name_size}px;fill:{muted}}}
{frame_style}</style>
<defs>
<symbol id="pk" viewBox="0 0 24 24" fill="none" stroke="{primary}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{pk}</symbol>
<symbol id="fk" viewBox="0 0 24 24" fill="none" stroke="{foreign}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{fk}</symbol>
</defs>
<rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{canvas}"/>
"#,
        x = num(frame.x),
        y = num(frame.y),
        w = num(frame.width),
        h = num(frame.height),
        title = escape(&title),
        card = hex(p.card),
        header = hex(p.header),
        edge_fill = hex(p.canvas),
        border = hex(p.border),
        edge = hex(p.edge),
        edge_width = num(EDGE_WIDTH),
        name_size = num(style.name_size),
        type_size = num(style.type_size),
        text = hex(p.text),
        muted = hex(p.muted),
        primary = hex(p.primary),
        foreign = hex(p.foreign),
        canvas = hex(p.canvas),
        pk = icondata_lu::LuKey.data,
        fk = icondata_lu::LuLink.data,
    );

    if let Some(database) = heading {
        let room = frame.width - 2.0 * MARGIN;
        if let Some(text) = fitted(database, room, style.name_size * 1.5, Face::Title) {
            _ = writeln!(
                out,
                r#"<text class="heading" x="{}" y="{}">{}</text>"#,
                num(frame.x + MARGIN),
                num(baseline(frame.y, HEADING + MARGIN, style.name_size * 1.5)),
                escape(&text),
            );
        }
    }
    if !layout.groups.is_empty() {
        out.push_str("<g class=\"frames\">\n");
        for group in &layout.groups {
            let rect = group.rect;
            let outline = schema_colors
                .for_frame(group)
                .map_or_else(String::new, |accent| {
                    format!(
                        r#" style="stroke:{};stroke-opacity:{}""#,
                        hex(accent),
                        num(FRAME_OPACITY),
                    )
                });
            _ = writeln!(
                out,
                r#"<rect class="frame" x="{}" y="{}" width="{}" height="{}" rx="14"{outline}/>"#,
                num(rect.x),
                num(rect.y),
                num(rect.width),
                num(rect.height),
            );
            let room = rect.width - 4.0 * CARD_PAD;
            if let Some(label) = fitted(&group.label, room, style.name_size, Face::Title) {
                _ = writeln!(
                    out,
                    r#"<text class="frame-title" x="{}" y="{}">{}</text>"#,
                    num(rect.x + 2.0 * CARD_PAD),
                    num(baseline(rect.y, FRAME_TITLE, style.name_size)),
                    escape(&label),
                );
            }
        }
        out.push_str("</g>\n");
    }

    out.push_str("<g class=\"edges\">\n");
    for edge in 0..layout.edges.len() as u32 {
        let path = layout.edge_path(edge, detail, 1.0);
        out.push_str("<path class=\"key\" d=\"");
        for segment in &path.segments {
            match *segment {
                Segment::Move(to) => _ = write!(out, "M{} {}", num(to.x), num(to.y)),
                Segment::Line(to) => _ = write!(out, "L{} {}", num(to.x), num(to.y)),
                Segment::Cubic {
                    control_a: a,
                    control_b: b,
                    to,
                } => {
                    _ = write!(
                        out,
                        "C{} {} {} {} {} {}",
                        num(a.x),
                        num(a.y),
                        num(b.x),
                        num(b.y),
                        num(to.x),
                        num(to.y)
                    )
                }
            }
        }
        for mark in &path.marks {
            if let Stroke::Line(a, b) = *mark {
                _ = write!(out, "M{} {}L{} {}", num(a.x), num(a.y), num(b.x), num(b.y));
            }
        }
        out.push_str("\"/>\n");
        for mark in &path.marks {
            if let Stroke::Circle { centre, radius } = *mark {
                _ = writeln!(
                    out,
                    r#"<circle class="edge" cx="{}" cy="{}" r="{}"/>"#,
                    num(centre.x),
                    num(centre.y),
                    num(radius)
                );
            }
        }
    }
    out.push_str("</g>\n");

    for card in 0..layout.cards.len() as u32 {
        let rect = layout.card_rect(card, detail, 1.0);
        let shown = &layout.cards[card as usize];
        let radius = match detail {
            Detail::Keys => 8.0,
            _ => 10.0,
        };
        let (x, y, w, h) = (rect.x, rect.y, rect.width, rect.height);
        _ = writeln!(
            out,
            r#"<g><rect class="card" x="{}" y="{}" width="{}" height="{}" rx="{r}"/>"#,
            num(x),
            num(y),
            num(w),
            num(h),
            r = num(radius),
        );
        let head = HEADER_HEIGHT.min(h);
        let bottom_radius = match head >= h {
            true => radius,
            false => 0.0,
        };
        _ = writeln!(
            out,
            r#"<path class="head" d="{}"/>"#,
            header_path(rect, head, radius, bottom_radius)
        );
        if let Some(accent) = schema_colors.for_card(graph, shown.subject) {
            _ = writeln!(
                out,
                r#"<rect class="schema-accent" x="{}" y="{}" width="{}" height="{}" fill="{}" opacity="{}"/>"#,
                num(x + radius),
                num(y + head - HEADER_ACCENT_HEIGHT),
                num(w - 2.0 * radius),
                num(HEADER_ACCENT_HEIGHT),
                hex(accent),
                num(HEADER_OPACITY),
            );
        }
        _ = writeln!(
            out,
            r#"<rect class="outline" x="{}" y="{}" width="{}" height="{}" rx="{}"/>"#,
            num(x + 0.5),
            num(y + 0.5),
            num(w - 1.0),
            num(h - 1.0),
            num(radius - 0.5),
        );
        let name = card_name(graph, shown.subject);
        let room = w - 2.0 * CARD_PAD;
        if let Some(title) = fitted(&name, room, style.name_size, Face::Title) {
            _ = writeln!(
                out,
                r#"<text class="name title" x="{}" y="{}">{}</text>"#,
                num(x + CARD_PAD),
                num(baseline(y, head, style.name_size)),
                escape(&title),
            );
        }

        if let Subject::Table(table) = shown.subject {
            let columns = &graph.tables[table as usize].columns;
            for row in layout.rows(card, detail) {
                let column = &columns[row.column as usize];
                write_row(&mut out, graph, column, row.rect, detail, style, icon_size);
            }
            if let Some(more) = layout.more(card, detail) {
                let text_x = more.rect.x + CARD_PAD + icon_size + ICON_GAP;
                let room = more.rect.right() - CARD_PAD - text_x;
                let label = format!("+{} more", more.hidden);
                if let Some(label) = fitted(&label, room, style.name_size, Face::Chrome) {
                    _ = writeln!(
                        out,
                        r#"<text class="more" x="{}" y="{}">{}</text>"#,
                        num(text_x),
                        num(baseline(more.rect.y, more.rect.height, style.name_size)),
                        escape(&label),
                    );
                }
            }
        }
        out.push_str("</g>\n");
    }
    out.push_str("</svg>\n");
    out
}

fn write_row(
    out: &mut String,
    graph: &SchemaGraph,
    column: &GraphColumn,
    rect: Rect,
    detail: Detail,
    style: &Style,
    icon_size: f32,
) {
    let icon_x = rect.x + CARD_PAD;
    let marker = match (column.primary, column.foreign) {
        (true, _) => Some("pk"),
        (false, true) => Some("fk"),
        _ => None,
    };
    if let Some(marker) = marker {
        _ = writeln!(
            out,
            r##"<use xlink:href="#{marker}" x="{}" y="{}" width="{s}" height="{s}"/>"##,
            num(icon_x),
            num(rect.y + (rect.height - icon_size) / 2.0),
            s = num(icon_size),
        );
    }
    let name_x = icon_x + icon_size + ICON_GAP;
    let right = rect.right() - CARD_PAD;
    let mut room = right - name_x;
    if detail.types() {
        let label = graph.types[column.type_label as usize].to_string();
        let label = match column.nullable {
            true => label + "?",
            false => label,
        };
        let label_room = type_room(
            room,
            estimate(&column.name, style.name_size, Face::Chrome),
            estimate(&label, style.type_size, Face::Mono),
            ICON_GAP,
        );
        if let Some(label) = fitted(&label, label_room, style.type_size, Face::Mono) {
            _ = writeln!(
                out,
                r#"<text class="type" x="{}" y="{}">{}</text>"#,
                num(right),
                num(baseline(rect.y, rect.height, style.type_size)),
                escape(&label),
            );
            room -= estimate(&label, style.type_size, Face::Mono) + ICON_GAP;
        }
    }
    if let Some(name) = fitted(&column.name, room, style.name_size, Face::Chrome) {
        _ = writeln!(
            out,
            r#"<text class="name" x="{}" y="{}">{}</text>"#,
            num(name_x),
            num(baseline(rect.y, rect.height, style.name_size)),
            escape(&name),
        );
    }
}

/// A key or link icon's side, as the canvas sizes it at 100%.
fn icon_size(style: &Style) -> f32 {
    (style.name_size * 0.9).min(ROW_HEIGHT * 0.7)
}

/// The header's shape: rounded at the top, and at the bottom too when it is
/// the whole card (a stub, or a card cut to its name).
fn header_path(rect: Rect, height: f32, top: f32, bottom: f32) -> String {
    let (x, y, w) = (rect.x, rect.y, rect.width);
    let b = y + height;
    let mut d = format!(
        "M{} {}A{t} {t} 0 0 1 {} {}H{}A{t} {t} 0 0 1 {} {}",
        num(x),
        num(y + top),
        num(x + top),
        num(y),
        num(x + w - top),
        num(x + w),
        num(y + top),
        t = num(top),
    );
    match bottom > 0.0 {
        true => {
            _ = write!(
                d,
                "V{}A{r} {r} 0 0 1 {} {}H{}A{r} {r} 0 0 1 {} {}Z",
                num(b - bottom),
                num(x + w - bottom),
                num(b),
                num(x + bottom),
                num(x),
                num(b - bottom),
                r = num(bottom),
            )
        }
        false => _ = write!(d, "V{}H{}Z", num(b), num(x)),
    }
    d
}

/// Where text `size` high sits so it reads as centred in a band from `top`,
/// `height` tall: a baseline rather than `dominant-baseline`, which viewers
/// disagree on.
fn baseline(top: f32, height: f32, size: f32) -> f32 {
    top + height / 2.0 + size * 0.35
}

/// The faces text is measured in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Face {
    Chrome,
    Title,
    Mono,
}

/// About how wide `text` sets at `size`. A file carries no shaper, so this
/// stands in for one: generous per character class, so a label is cut a
/// little early rather than run past its card.
fn estimate(text: &str, size: f32, face: Face) -> f32 {
    let ems: f32 = text
        .chars()
        .map(|c| {
            let wide = c > '\u{2E7F}';
            match face {
                Face::Mono => match wide {
                    true => 1.2,
                    false => 0.6,
                },
                Face::Chrome | Face::Title => match c {
                    _ if wide => 1.05,
                    ' ' => 0.28,
                    'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' => 0.3,
                    'f' | 't' | 'r' | '(' | ')' | '[' | ']' => 0.38,
                    'm' | 'w' | 'M' | 'W' | '@' => 0.86,
                    'A'..='Z' => 0.68,
                    '0'..='9' => 0.58,
                    _ => 0.56,
                },
            }
        })
        .sum();
    let weight = match face {
        Face::Title => 1.05,
        Face::Chrome | Face::Mono => 1.0,
    };
    ems * size * weight
}

/// `text` as it fits `room`: whole, cut with an ellipsis (never after a
/// space), or nothing when not even the ellipsis fits.
fn fitted(text: &str, room: f32, size: f32, face: Face) -> Option<Cow<'_, str>> {
    if estimate(text, size, face) <= room {
        return Some(Cow::Borrowed(text));
    }
    let ellipsis = estimate("…", size, face);
    if ellipsis > room {
        return None;
    }
    let mut width = ellipsis;
    let mut end = 0;
    for (at, c) in text.char_indices() {
        width += estimate(c.encode_utf8(&mut [0; 4]), size, face);
        if width > room {
            break;
        }
        end = at + c.len_utf8();
    }
    let mut kept = text[..end].trim_end().to_string();
    kept.push(ELLIPSIS);
    Some(Cow::Owned(kept))
}

/// A font-family list: the user's family, quoted, then `fallback`. A family
/// name is the user's to type, so only characters a family name has are kept.
fn family(name: &str, fallback: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        .collect();
    match name.trim() {
        "" => fallback.to_string(),
        name => format!("'{name}', {fallback}"),
    }
}

/// Text for an XML element or attribute. Names come from the database and
/// can hold anything, and XML 1.0 has no way to write most control
/// characters or U+FFFE and U+FFFF even escaped, so those become a
/// replacement character (as do the C1 controls it merely discourages), and
/// line breaks and tabs a space.
pub fn escape(text: &str) -> Cow<'_, str> {
    let forbidden = |c: char| c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}');
    let clean = |c: char| !matches!(c, '<' | '>' | '&' | '"' | '\'') && !forbidden(c);
    if text.chars().all(clean) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(' '),
            c if forbidden(c) => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn hex(colour: Srgb) -> String {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        channel(colour.r),
        channel(colour.g),
        channel(colour.b)
    )
}

/// A coordinate to two places, without trailing zeros.
fn num(value: f32) -> String {
    let fixed = format!("{:.2}", value);
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    match trimmed {
        "-0" | "" => "0".to_string(),
        trimmed => trimmed.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{GraphColumn, GraphKey, GraphTable};
    use crate::diagram::index::{Placement, Scene};
    use crate::diagram::layout::schema;
    use crate::diagram::tests::{graph, three_schemas};

    pub(crate) fn style() -> Style {
        let tone = Srgb::from_hex;
        Style {
            palette: Palette {
                canvas: tone(0x101010),
                card: tone(0x202020),
                header: tone(0x303030),
                border: tone(0x404040),
                text: tone(0xf0f0f0),
                muted: tone(0xa0a0a0),
                edge: tone(0x808080),
                primary: tone(0x3399ff),
                foreign: tone(0xcc66ff),
            },
            chrome: "IBM Plex Sans".into(),
            grid: "Lilex".into(),
            name_size: 13.0,
            type_size: 12.0,
        }
    }

    fn count(document: &str, needle: &str) -> usize {
        document.matches(needle).count()
    }

    /// The document is well-formed SVG: usvg refuses malformed markup.
    fn parses(document: &str) {
        resvg::usvg::Tree::from_str(document, &resvg::usvg::Options::default())
            .expect("the file is well-formed SVG");
    }

    #[test]
    fn a_file_has_a_card_per_table_a_path_per_key_and_text_for_every_name() {
        let graph = graph(3, &[(1, 0), (2, 1)]);
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), None);
        assert!(document.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg "));
        assert!(document.ends_with("</svg>\n"));
        assert_eq!(count(&document, r#"<rect class="card""#), 3);
        assert_eq!(count(&document, r#"<rect class="outline""#), 3);
        assert_eq!(
            count(&document, "<path class=\"key\" d=\"M"),
            2,
            "one path per key"
        );
        assert_eq!(count(&document, r#"<text class="name title""#), 3);
        for name in ["t0", "t1", "t2", "t1_id", "t0_id"] {
            assert!(document.contains(&format!(">{name}</text>")), "{name}");
        }
        assert_eq!(count(&document, r##"xlink:href="#pk""##), 3);
        assert_eq!(count(&document, r##"xlink:href="#fk""##), 2);
        assert_eq!(count(&document, ">bigint</text>"), 5, "a type per column");
        assert!(document.contains("font-family:'IBM Plex Sans', system-ui"));
        assert!(document.contains("font-family:'Lilex', ui-monospace"));
        assert!(document.contains(r##"fill="#101010""##), "the canvas tone");
        let frame = frame(&layout);
        assert!(document.contains(&format!(
            r#"width="{}" height="{}" viewBox="{} {} "#,
            num(frame.width),
            num(frame.height),
            num(frame.x),
            num(frame.y),
        )));
    }

    #[test]
    fn names_are_escaped_and_control_characters_never_reach_the_file() {
        let mut graph = graph(2, &[(1, 0)]);
        graph.schemas = vec!["a&b".into()];
        graph.tables[0].name = "<script>\"x\" & 'y'".into();
        graph.tables[1].columns[1].name = "bell\u{7}tab\tnul\0".into();
        graph.types[0] = "enum<'a'>".into();
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), None);
        assert!(document.contains("<title>a&amp;b</title>"));
        assert!(document.contains(">&lt;script&gt;&quot;x&quot; &amp; &apos;y&apos;</text>"));
        assert!(document.contains(">bell\u{FFFD}tab nul\u{FFFD}</text>"));
        assert!(document.contains(">enum&lt;&apos;a&apos;&gt;</text>"));
        assert!(!document.contains("<script"));
        assert!(
            !document.chars().any(|c| c.is_control() && c != '\n'),
            "no control character but the line breaks between elements"
        );
        parses(&document);
    }

    #[test]
    fn noncharacters_xml_forbids_are_replaced_too() {
        let mut graph = graph(1, &[]);
        graph.schemas = vec!["s\u{FFFE}".into()];
        graph.tables[0].name = "t\u{FFFF}".into();
        let document = svg(&graph, &schema(&graph, false), &style(), None);
        assert!(document.contains("<title>s\u{FFFD}</title>"));
        assert!(document.contains(">t\u{FFFD}</text>"));
        parses(&document);
    }

    #[test]
    fn a_self_reference_draws_a_loop_with_its_marks() {
        let graph = graph(1, &[(0, 0)]);
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), None);
        let card = &layout.cards[0];
        let right = num(card.origin.x + card.width);
        let path = document
            .lines()
            .find(|line| line.starts_with("<path class=\"key\" d=\"M"))
            .expect("the loop is drawn");
        assert!(
            path.starts_with(&format!("<path class=\"key\" d=\"M{right} ")),
            "{path}"
        );
        assert_eq!(count(path, "C"), 1, "one curve out and back: {path}");
        assert_eq!(
            count(path, "M"),
            1 + 3 + 2,
            "a crow's foot and two bars: {path}"
        );
        parses(&document);
    }

    #[test]
    fn a_key_into_another_schema_draws_a_stub_by_its_qualified_name() {
        let mut graph = graph(1, &[]);
        graph.tables[0].columns.push(GraphColumn {
            name: "owner".into(),
            type_label: 0,
            nullable: true,
            primary: false,
            foreign: true,
            unique: false,
        });
        graph.keys.push(GraphKey {
            child_unique: None,
            name: "fk_owner".into(),
            table: 0,
            columns: vec![1],
            referenced: KeyTarget::Elsewhere {
                schema: "auth".into(),
                table: "users".into(),
            },
        });
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), None);
        assert_eq!(count(&document, r#"<rect class="card""#), 2);
        assert!(document.contains(">auth.users</text>"));
        assert!(document.contains(">bigint?</text>"), "nullable wears a ?");
        assert_eq!(
            count(&document, r#"<circle class="edge""#),
            1,
            "a nullable key's zero-or-one circle"
        );
        parses(&document);
    }

    #[test]
    fn a_card_cut_short_ends_with_more_and_moved_cards_are_drawn_where_they_were_left() {
        let mut graph = graph(1, &[]);
        graph.tables[0] = GraphTable {
            schema: "public".into(),
            name: "wide".into(),
            columns: (0..10)
                .map(|column| GraphColumn {
                    name: format!("c{column}").into(),
                    type_label: 0,
                    nullable: false,
                    primary: column == 0,
                    foreign: false,
                    unique: column == 0,
                })
                .collect(),
            composite_unique_keys: Vec::new(),
        };
        let mut scene = Scene::new(schema(&graph, false));
        scene.place(
            0,
            &Placement {
                origin: Some(super::super::geometry::Point::new(500.0, 700.0)),
                width: Some(300.0),
                height: Some(HEADER_HEIGHT + 4.0 * ROW_HEIGHT + 8.0),
            },
        );
        let document = svg(&graph, scene.layout(), &style(), None);
        assert!(
            document.contains(">+7 more</text>"),
            "three rows and the cut"
        );
        assert_eq!(count(&document, ">bigint</text>"), 3);
        assert!(document.contains(r#"<rect class="card" x="500" y="700" width="300""#));
        assert!(document.contains(r#"viewBox="468 668 364 "#), "{document}");
    }

    #[test]
    fn keys_only_draws_the_key_columns_without_types() {
        let mut graph = graph(2, &[(1, 0)]);
        graph.tables[1].columns.push(GraphColumn {
            name: "payload".into(),
            type_label: 0,
            nullable: true,
            primary: false,
            foreign: false,
            unique: false,
        });
        let layout = schema(&graph, true);
        let document = svg(&graph, &layout, &style(), None);
        assert!(!document.contains(">payload</text>"));
        assert!(document.contains(">t0_id</text>"));
        assert!(
            !document.contains(r#"class="type""#),
            "no types at the keys level"
        );
    }

    #[test]
    fn a_long_name_is_cut_with_an_ellipsis_inside_its_card() {
        let mut graph = graph(1, &[]);
        graph.tables[0].name = "a_table_name_far_too_long_to_fit_on_any_card_at_all".into();
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), None);
        let title = document
            .lines()
            .find(|line| line.contains("class=\"name title\""))
            .unwrap();
        assert!(title.ends_with("…</text>"), "{title}");
        assert_eq!(fitted("abc", 1.0, 13.0, Face::Chrome), None);
        assert_eq!(
            fitted(
                "ab cd",
                estimate("ab c", 13.0, Face::Chrome),
                13.0,
                Face::Chrome
            )
            .as_deref(),
            Some("ab…"),
            "never a space before the ellipsis"
        );
    }

    #[test]
    fn numbers_are_short_and_families_hold_only_name_characters() {
        assert_eq!(num(1.0), "1");
        assert_eq!(num(-0.001), "0");
        assert_eq!(num(12.345), "12.35");
        assert_eq!(num(-3.5), "-3.5");
        assert_eq!(family("Evil'};<x>", "serif"), "'Evilx', serif");
        assert_eq!(family("  ", "serif"), "serif");
    }

    /// A schema's name, with `&` in it, on every table in it.
    fn renamed(mut graph: SchemaGraph, from: &str, to: &str) -> SchemaGraph {
        for schema in graph.schemas.iter_mut() {
            if schema == from {
                *schema = to.into();
            }
        }
        for table in graph.tables.iter_mut() {
            if table.schema == from {
                table.schema = to.into();
            }
        }
        graph
    }

    #[test]
    fn several_schemas_are_framed_behind_the_cards_and_titled_with_the_database() {
        let graph = renamed(three_schemas(), "b", "b&");
        let layout = schema(&graph, false);
        let document = svg(&graph, &layout, &style(), Some("shop & co"));
        parses(&document);
        assert!(
            document.contains("<title>shop &amp; co</title>"),
            "{document}"
        );
        assert_eq!(count(&document, r#"<text class="heading""#), 1);
        assert_eq!(count(&document, r#"<rect class="frame""#), 4);
        let frames: Vec<_> = document
            .lines()
            .filter(|line| line.starts_with(r#"<rect class="frame""#))
            .collect();
        for frame in &frames[..3] {
            assert!(frame.contains("stroke-opacity:0.55"));
        }
        assert!(!frames[3].contains("stroke-opacity"));
        assert_eq!(
            count(&document, r#"class="schema-accent""#),
            graph.tables.len()
        );
        for label in ["a", "b&amp;", "c", "Across schemas"] {
            assert!(document.contains(&format!(">{label}</text>")), "{label}");
        }
        assert!(document.contains(">a.users</text>"));
        assert!(document.contains(">b&amp;.users</text>"));
        let at = |needle: &str| document.find(needle).expect(needle);
        assert!(at(r#"<g class="frames">"#) < at(r#"<g class="edges">"#));

        // Where the database is not known, the schemas title it as before
        // and nothing claims to be its name.
        let untitled = svg(&graph, &layout, &style(), None);
        parses(&untitled);
        assert!(untitled.contains("<title>a, b&amp;, c</title>"));
        assert_eq!(count(&untitled, r#"class="heading""#), 0);

        // One schema has no frames, and its file has no heading either.
        let one = crate::diagram::tests::graph(3, &[(1, 0), (2, 1)]);
        let layout = schema(&one, false);
        let plain = svg(&one, &layout, &style(), None);
        assert_eq!(svg(&one, &layout, &style(), Some("shop")), plain);
        assert_eq!(count(&plain, "frame"), 0);
        assert_eq!(count(&plain, "schema-accent"), 0);
    }
}
