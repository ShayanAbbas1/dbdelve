//! Oracle's SDO_ELEM_INFO offsets count ordinates from one, not vertices.
//! Only straight elements have a lossless spelling the map can draw. Refuse
//! the whole value on an unknown element rather than showing a partial map.

use std::fmt::Write;

// Oracle caps both VARRAYs. A decimal NUMBER can expand considerably in
// text, and a two-corner rectangle repeats each coordinate several times.
const MAX_VALUES: usize = 1_048_576;
const MAX_TEXT: usize = 16 * 1024 * 1024;

pub(super) fn ewkt(
    gtype: u32,
    srid: Option<u32>,
    point: Option<[Option<String>; 3]>,
    info: &[u32],
    ordinates: &[String],
) -> Option<String> {
    // DLTT. Only XY and XYZ with L=0: a measure must never appear as height.
    let dimensions = match gtype / 100 {
        20 => 2,
        30 => 3,
        _ => return None,
    };
    let kind = gtype % 100;
    let name = match kind {
        1 => "POINT",
        2 => "LINESTRING",
        3 => "POLYGON",
        5 => "MULTIPOINT",
        6 => "MULTILINESTRING",
        7 => "MULTIPOLYGON",
        _ => return None,
    };
    let mut text = String::new();
    if let Some(id) = srid {
        write!(text, "SRID={id};").ok()?;
    }
    text.push_str(name);
    text.push_str(if dimensions == 3 { " Z (" } else { " (" });

    if let Some([x, y, z]) = point {
        if kind != 1
            || !info.is_empty()
            || !ordinates.is_empty()
            || z.is_some() != (dimensions == 3)
        {
            return None;
        }
        let mut values = vec![x?, y?];
        values.extend(z);
        vertices(&mut text, &values, dimensions, false)?;
        text.push(')');
        return Some(text);
    }

    let (elements, tail) = info.as_chunks::<3>();
    if info.len() > MAX_VALUES
        || ordinates.len() > MAX_VALUES
        || info.first() != Some(&1)
        || !tail.is_empty()
    {
        return None;
    }

    if kind == 7 {
        text.push('(');
    }
    for (i, &[offset, element, interpretation]) in elements.iter().enumerate() {
        let start = offset.checked_sub(1)? as usize;
        let end = match elements.get(i + 1) {
            Some(next) => next[0].checked_sub(1)? as usize,
            None => ordinates.len(),
        };
        let values = ordinates.get(start..end)?;
        if values.is_empty() || !values.len().is_multiple_of(dimensions) {
            return None;
        }
        let count = values.len() / dimensions;
        if i != 0 {
            // Interior rings belong to the preceding exterior ring. Only a
            // new exterior starts another polygon in a multipolygon.
            text.push_str(if kind == 7 && element == 1003 {
                "), ("
            } else {
                ", "
            });
        }
        match (kind, element, interpretation) {
            (1, 1, 1) if i == 0 && count == 1 => vertices(&mut text, values, dimensions, false)?,
            (5, 1, n) if count == n as usize => vertices(&mut text, values, dimensions, true)?,
            (2 | 6, 2, 1) if count >= 2 && (i == 0 || kind == 6) => {
                if kind == 6 {
                    text.push('(');
                }
                vertices(&mut text, values, dimensions, false)?;
                if kind == 6 {
                    text.push(')');
                }
            }
            (3 | 7, 1003 | 2003, _) => {
                if (element == 2003 && i == 0) || (element == 1003 && kind == 3 && i != 0) {
                    return None;
                }
                text.push('(');
                match interpretation {
                    1 if count >= 4
                        && values[..dimensions] == values[values.len() - dimensions..] =>
                    {
                        vertices(&mut text, values, dimensions, false)?;
                    }
                    3 if dimensions == 2 => rectangle(&mut text, values, element == 2003)?,
                    _ => return None,
                }
                text.push(')');
            }
            _ => return None,
        }
    }
    if kind == 7 {
        text.push(')');
    }
    text.push(')');
    (text.len() <= MAX_TEXT).then_some(text)
}

// Check that the map can consume the number but retain every digit of the
// driver's decimal representation for copy and export.
fn number(value: &str) -> Option<f64> {
    if value.len() > 180 {
        return None;
    }
    value.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn vertices(
    text: &mut String,
    values: &[String],
    dimensions: usize,
    multi_point: bool,
) -> Option<()> {
    for (index, vertex) in values.chunks_exact(dimensions).enumerate() {
        if index != 0 {
            text.push_str(", ");
        }
        if multi_point {
            text.push('(');
        }
        for (axis, value) in vertex.iter().enumerate() {
            number(value)?;
            if axis != 0 {
                text.push(' ');
            }
            text.push_str(value);
        }
        if multi_point {
            text.push(')');
        }
        if text.len() > MAX_TEXT {
            return None;
        }
    }
    Some(())
}

fn rectangle(text: &mut String, values: &[String], hole: bool) -> Option<()> {
    let [left, bottom, right, top] = values else {
        return None;
    };
    if number(left)? >= number(right)? || number(bottom)? >= number(top)? {
        return None;
    }
    // The exterior winds counterclockwise, a hole clockwise.
    write!(text, "{left} {bottom}, ").ok()?;
    if hole {
        write!(text, "{left} {top}, {right} {top}, {right} {bottom}").ok()?;
    } else {
        write!(text, "{right} {bottom}, {right} {top}, {left} {top}").ok()?;
    }
    write!(text, ", {left} {bottom}").ok()?;
    (text.len() <= MAX_TEXT).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn array(gtype: u32, info: &[u32], values: &str) -> Option<String> {
        let values: Vec<_> = values.split_whitespace().map(str::to_owned).collect();
        ewkt(gtype, None, None, info, &values)
    }

    #[test]
    fn both_point_encodings_preserve_precision_dimensions_and_srid() {
        let point = [
            Some("0.123456789012345678901".into()),
            Some("-2".into()),
            None,
        ];
        assert_eq!(
            ewkt(2001, Some(4326), Some(point.clone()), &[], &[]).as_deref(),
            Some("SRID=4326;POINT (0.123456789012345678901 -2)")
        );
        assert!(ewkt(3001, None, Some(point), &[], &[]).is_none());
        assert_eq!(
            array(3001, &[1, 1, 1], "1 2 3").as_deref(),
            Some("POINT Z (1 2 3)")
        );
        assert_eq!(
            array(2005, &[1, 1, 2, 5, 1, 1], "1 2 3 4 5 6").as_deref(),
            Some("MULTIPOINT ((1 2), (3 4), (5 6))")
        );
    }

    #[test]
    fn offsets_count_ordinates_and_holes_stay_with_their_exterior() {
        assert_eq!(
            array(3006, &[1, 2, 1, 7, 2, 1], "0 1 2 3 4 5 6 7 8 9 10 11").as_deref(),
            Some("MULTILINESTRING Z ((0 1 2, 3 4 5), (6 7 8, 9 10 11))")
        );
        assert_eq!(
            array(
                2007,
                &[1, 1003, 3, 5, 2003, 3, 9, 1003, 1],
                "0 0 4 4 1 1 2 2 5 5 6 5 5 6 5 5"
            )
            .as_deref(),
            Some(
                "MULTIPOLYGON (((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 1 2, 2 2, 2 1, 1 1)), ((5 5, 6 5, 5 6, 5 5)))"
            )
        );
    }

    #[test]
    fn no_partial_shape_for_bad_offsets_curves_measures_or_incomplete_rings() {
        for info in [
            &[1, 2][..],
            &[0, 2, 1],
            &[3, 2, 1],
            &[1, 2, 1, 1, 2, 1],
            &[1, 2, 1, u32::MAX, 2, 1],
            &[1, 2, 1, 4, 2, 1],
            &[1, 2, 1, 5, 2, 2],
        ] {
            assert_eq!(array(2006, info, "0 0 1 1 2 2 3 3"), None);
        }
        assert!(array(3301, &[1, 1, 1], "0 0 3").is_none());
        assert!(array(2005, &[1, 1, u32::MAX], "1 2 3 4").is_none());
        assert!(array(2002, &[1, 2, 1], "1 2 3 NaN").is_none());
        assert!(array(2003, &[1, 1003, 1], "0 0 1 0 0 1 0 2").is_none());
        assert!(array(2003, &[1, 2003, 3], "0 0 1 1").is_none());
    }
}
