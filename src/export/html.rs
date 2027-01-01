//! The HTML table an export writes: what a mail or a document takes as a table
//! on paste, where every text format arrives as text. One fragment serves the
//! clipboard and a file alike: a browser reads a file of it as a page.
//!
//! The styling is attributes and inline styles only. Mail drops a `<style>`
//! block, and the older mail and document editors keep `border` and `align`
//! where they ignore CSS.

use std::io::{self, Write};

/// Ahead of the table: without it a file is read in the platform's own
/// encoding, and so is HTML on the Linux clipboard by some readers.
const OPEN: &str = "<meta charset=\"utf-8\">\n<table border=\"1\" cellpadding=\"4\" \
style=\"border-collapse:collapse\">\n";
const CLOSE: &str = "</table>\n";

/// The opening of the table and its header row, `numeric` columns aligned
/// right as the grid aligns them.
pub(super) fn header<'a>(
    out: &mut impl Write,
    names: impl Iterator<Item = &'a str>,
    numeric: &[bool],
) -> io::Result<()> {
    out.write_all(OPEN.as_bytes())?;
    row(out, "th", names, numeric)
}

/// One `<tr>` of `tag` cells. Only what the default would get wrong is
/// spelled out, which keeps a long table lean: a `<td>` is left-aligned
/// already, and a `<th>` is centred, so the one header row says each side.
pub(super) fn row<'a>(
    out: &mut impl Write,
    tag: &str,
    cells: impl Iterator<Item = &'a str>,
    numeric: &[bool],
) -> io::Result<()> {
    out.write_all(b"<tr>")?;
    for (ix, cell) in cells.enumerate() {
        match (numeric.get(ix), tag) {
            (Some(true), _) => write!(out, "<{tag} align=\"right\">")?,
            (_, "th") => write!(out, "<{tag} align=\"left\">")?,
            _ => write!(out, "<{tag}>")?,
        }
        escaped(out, cell)?;
        write!(out, "</{tag}>")?;
    }
    out.write_all(b"</tr>\n")
}

pub(super) fn close(out: &mut impl Write) -> io::Result<()> {
    out.write_all(CLOSE.as_bytes())
}

/// `value` as text inside a cell. A line break is a `<br>`, since HTML would
/// otherwise run the lines of a value together. A space that HTML would
/// collapse (at either end of a line, or after another) is a `&nbsp;`, so
/// the value keeps its spaces; the others stay spaces, where a line may wrap.
fn escaped(out: &mut impl Write, value: &str) -> io::Result<()> {
    let mut chars = value.chars().peekable();
    let mut line_start_or_space = true;
    while let Some(c) = chars.next() {
        match c {
            '&' => out.write_all(b"&amp;")?,
            '<' => out.write_all(b"&lt;")?,
            '>' => out.write_all(b"&gt;")?,
            '"' => out.write_all(b"&quot;")?,
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' | '\n' => out.write_all(b"<br>")?,
            ' ' if line_start_or_space || matches!(chars.peek(), None | Some('\r' | '\n')) => {
                out.write_all(b"&nbsp;")?
            }
            // HTML has no character for a control but a tab or a line break,
            // and a raw one, a NUL above all, is what other readers of the file
            // trip on: a reference keeps the value without the byte.
            c if c.is_ascii_control() && c != '\t' => write!(out, "&#x{:X};", u32::from(c))?,
            c => out.write_all(c.encode_utf8(&mut [0; 4]).as_bytes())?,
        }
        line_start_or_space = matches!(c, ' ' | '\r' | '\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(value: &str) -> String {
        let mut out = Vec::new();
        escaped(&mut out, value).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_value_is_text_and_keeps_its_lines() {
        assert_eq!(
            cell("<b>\"a\" & 'b'</b>"),
            "&lt;b&gt;&quot;a&quot; &amp; 'b'&lt;/b&gt;"
        );
        assert_eq!(
            cell("one\r\ntwo\nthree\rfour"),
            "one<br>two<br>three<br>four"
        );
        assert_eq!(cell("a\tb\0c\u{c}d\u{7f}"), "a\tb&#x0;c&#xC;d&#x7F;");
        assert_eq!(
            cell("  a  b \n c"),
            "&nbsp;&nbsp;a &nbsp;b&nbsp;<br>&nbsp;c"
        );
    }
}
