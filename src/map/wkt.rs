//! Reads the well-known text the Postgres boundary renders (`db::postgres`),
//! and the OGC spelling of every type that text can hold.

use super::{Shape, Vec2};

/// How deep collections may nest. Real data stops at two; the cap keeps a
/// hostile value from taking the stack with it.
const MAX_DEPTH: usize = 8;

/// The pieces a geometry draws as, or `None` for text that is not a geometry
/// this map can draw (a curve type, a typo, a clipped value). An empty
/// geometry draws as nothing, which is `Some` of no pieces.
///
/// Z and M ordinates are read and dropped: the map is flat.
pub fn parse(text: &str) -> Option<Vec<Shape>> {
    let text = text.trim();
    let mut reader = Reader {
        rest: strip_srid(text).unwrap_or(text),
    };
    let mut shapes = Vec::new();
    reader.geometry(&mut shapes, 0)?;
    reader.rest.trim().is_empty().then_some(shapes)
}

/// `SRID=4326;POINT(...)`, which EWKT writes and the boundary does not.
fn strip_srid(text: &str) -> Option<&str> {
    let (head, rest) = text.split_once(';')?;
    head.get(..5)?
        .eq_ignore_ascii_case("SRID=")
        .then_some(rest.trim_start())
}

struct Reader<'a> {
    rest: &'a str,
}

impl Reader<'_> {
    fn skip_space(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn eat(&mut self, symbol: char) -> bool {
        self.skip_space();
        match self.rest.strip_prefix(symbol) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn expect(&mut self, symbol: char) -> Option<()> {
        self.eat(symbol).then_some(())
    }

    fn word(&mut self) -> Option<String> {
        self.skip_space();
        let end = self
            .rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        if word.is_empty() {
            return None;
        }
        self.rest = rest;
        Some(word.to_ascii_uppercase())
    }

    fn peek_word(&mut self) -> Option<String> {
        let saved = self.rest;
        let word = self.word();
        self.rest = saved;
        word
    }

    fn number(&mut self) -> Option<f64> {
        self.skip_space();
        let end = self
            .rest
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')))
            .unwrap_or(self.rest.len());
        let (text, rest) = self.rest.split_at(end);
        let value: f64 = text.parse().ok()?;
        self.rest = rest;
        value.is_finite().then_some(value)
    }

    /// `x y` with any number of further ordinates.
    fn coord(&mut self) -> Option<Vec2> {
        let at = Vec2::new(self.number()?, self.number()?);
        while self
            .rest
            .trim_start()
            .starts_with(|c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
        {
            self.number()?;
        }
        Some(at)
    }

    /// `( item, item, ... )`.
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        self.expect('(')?;
        let mut items = vec![item(self)?];
        while self.eat(',') {
            items.push(item(self)?);
        }
        self.expect(')')?;
        Some(items)
    }

    fn is_empty_next(&mut self) -> bool {
        if self.peek_word().as_deref() == Some("EMPTY") {
            self.word();
            true
        } else {
            false
        }
    }

    fn geometry(&mut self, out: &mut Vec<Shape>, depth: usize) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let word = self.word()?;
        // `POINT Z`, `POINTZ`, `POINT ZM`: the dimension is spelled either way.
        let kind = word
            .strip_suffix("ZM")
            .or_else(|| word.strip_suffix('Z'))
            .or_else(|| word.strip_suffix('M'))
            .filter(|base| is_geometry_name(base))
            .unwrap_or(&word)
            .to_string();
        if matches!(self.peek_word().as_deref(), Some("Z" | "M" | "ZM")) {
            self.word();
        }
        if self.is_empty_next() {
            return is_geometry_name(&kind).then_some(());
        }
        match kind.as_str() {
            "POINT" => {
                self.expect('(')?;
                out.push(Shape::Point(self.coord()?));
                self.expect(')')
            }
            "LINESTRING" => {
                out.push(Shape::Line(self.list(Self::coord)?));
                Some(())
            }
            "POLYGON" => {
                out.push(self.polygon()?);
                Some(())
            }
            // PostGIS writes each point in parentheses, the standard allows
            // them bare, and an empty member is legal either way.
            "MULTIPOINT" => {
                let points = self.list(|reader| {
                    if reader.is_empty_next() {
                        return Some(None);
                    }
                    let wrapped = reader.eat('(');
                    let at = reader.coord()?;
                    (!wrapped || reader.eat(')')).then_some(Some(at))
                })?;
                out.extend(points.into_iter().flatten().map(Shape::Point));
                Some(())
            }
            "MULTILINESTRING" => {
                let lines = self.list(|reader| {
                    if reader.is_empty_next() {
                        return Some(None);
                    }
                    reader.list(Self::coord).map(Some)
                })?;
                out.extend(lines.into_iter().flatten().map(Shape::Line));
                Some(())
            }
            "MULTIPOLYGON" => {
                let polygons = self.list(|reader| {
                    if reader.is_empty_next() {
                        return Some(None);
                    }
                    reader.polygon().map(Some)
                })?;
                out.extend(polygons.into_iter().flatten());
                Some(())
            }
            "GEOMETRYCOLLECTION" => {
                self.list(|reader| reader.geometry(out, depth + 1))?;
                Some(())
            }
            _ => None,
        }
    }

    fn polygon(&mut self) -> Option<Shape> {
        Some(Shape::Polygon(
            self.list(|reader| reader.list(Self::coord))?,
        ))
    }
}

fn is_geometry_name(name: &str) -> bool {
    matches!(
        name,
        "POINT"
            | "LINESTRING"
            | "POLYGON"
            | "MULTIPOINT"
            | "MULTILINESTRING"
            | "MULTIPOLYGON"
            | "GEOMETRYCOLLECTION"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64, y: f64) -> Vec2 {
        Vec2::new(x, y)
    }

    #[test]
    fn a_point_a_line_and_a_polygon_with_a_hole() {
        assert_eq!(parse("POINT (1 2)"), Some(vec![Shape::Point(at(1.0, 2.0))]));
        assert_eq!(
            parse("LINESTRING (0 0, 1 1.5, -2e1 3)"),
            Some(vec![Shape::Line(vec![
                at(0.0, 0.0),
                at(1.0, 1.5),
                at(-20.0, 3.0)
            ])])
        );
        let Some(shapes) = parse("POLYGON ((0 0, 4 0, 4 4, 0 0), (1 1, 2 1, 2 2, 1 1))") else {
            panic!("polygon did not parse");
        };
        let [Shape::Polygon(rings)] = shapes.as_slice() else {
            panic!("{shapes:?}");
        };
        assert_eq!(rings.len(), 2);
        assert_eq!(rings[1][1], at(2.0, 1.0));
    }

    #[test]
    fn multi_types_flatten_into_their_parts() {
        assert_eq!(parse("MULTIPOINT ((1 2), (3 4))").map(|s| s.len()), Some(2));
        assert_eq!(parse("MULTIPOINT (1 2, 3 4)").map(|s| s.len()), Some(2));
        assert_eq!(
            parse("MULTILINESTRING ((0 0, 1 1), (2 2, 3 3))").map(|s| s.len()),
            Some(2)
        );
        assert_eq!(
            parse("MULTIPOLYGON (((0 0, 1 0, 1 1, 0 0)), ((5 5, 6 5, 6 6, 5 5)))").map(|s| s.len()),
            Some(2)
        );
    }

    #[test]
    fn a_collection_holds_any_of_them_and_nests() {
        let shapes = parse(
            "GEOMETRYCOLLECTION (POINT (1 2), LINESTRING (0 0, 1 1), \
             GEOMETRYCOLLECTION (MULTIPOINT ((5 5), (6 6))))",
        );
        assert_eq!(shapes.map(|s| s.len()), Some(4));
    }

    #[test]
    fn z_and_m_ordinates_are_read_and_dropped_however_they_are_spelled() {
        let expected = Some(vec![Shape::Point(at(1.0, 2.0))]);
        assert_eq!(parse("POINT Z (1 2 3)"), expected);
        assert_eq!(parse("POINTZ(1 2 3)"), expected);
        assert_eq!(parse("POINT ZM (1 2 3 4)"), expected);
        assert_eq!(parse("point m (1 2 9)"), expected);
        assert_eq!(
            parse("LINESTRING Z (0 0 5, 1 1 6)"),
            Some(vec![Shape::Line(vec![at(0.0, 0.0), at(1.0, 1.0)])])
        );
    }

    #[test]
    fn empty_geometries_draw_as_nothing() {
        for text in [
            "POINT EMPTY",
            "LINESTRING EMPTY",
            "POLYGON EMPTY",
            "MULTIPOLYGON EMPTY",
            "GEOMETRYCOLLECTION EMPTY",
            "POINT Z EMPTY",
        ] {
            assert_eq!(parse(text), Some(Vec::new()), "{text}");
        }
        assert_eq!(parse("MULTIPOINT (EMPTY, (1 2))").map(|s| s.len()), Some(1));
    }

    #[test]
    fn an_srid_prefix_is_skipped() {
        assert_eq!(
            parse("SRID=4326;POINT (1 2)"),
            Some(vec![Shape::Point(at(1.0, 2.0))])
        );
    }

    #[test]
    fn text_that_is_not_a_drawable_geometry_is_refused() {
        for text in [
            "",
            "NULL",
            "POINT (1)",
            "POINT (1 2",
            "POINT (1 2) extra",
            "CIRCULARSTRING (0 0, 1 1, 2 0)",
            "LINESTRING (0 0, 1",
            "hello",
            "POINT (NaN 1)",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn nesting_without_end_does_not_overflow_the_stack() {
        let deep = "GEOMETRYCOLLECTION (".repeat(10_000);
        assert_eq!(parse(&deep), None);
    }
}
