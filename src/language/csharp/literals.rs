//! Skipping of C# comments and literals. Every function returns the offset after
//! what starts at the given one, or from which to resume if it does not end.

/// Skips a comment, or returns nothing if the `/` at `offset` does not start one.
pub(super) fn skip_comment(source: &[u8], offset: usize) -> Option<usize> {
    let body = offset + 2;
    match source.get(offset + 1)? {
        b'/' => {
            let end = source[body..].iter().position(|byte| *byte == b'\n');
            Some(end.map_or(source.len(), |length| body + length))
        }
        b'*' => {
            let end = source[body..].windows(2).position(|pair| pair == b"*/");
            Some(end.map_or(source.len(), |length| body + length + 2))
        }
        _ => None,
    }
}

/// Skips a character literal. An apostrophe that does not start one, as in the
/// text of an inactive `#if` branch, is skipped by itself.
pub(super) fn skip_character(source: &[u8], offset: usize) -> usize {
    const LONGEST: usize = r"'\U0010FFFF'".len();
    let body = offset + 1;
    let escape = usize::from(source.get(body) == Some(&b'\\'));
    let rest = source.get(body + escape + 1..).unwrap_or_default();
    // Without an escape, this is the rest of one UTF-8 encoded character.
    let longest = if escape == 1 { LONGEST } else { 4 };
    let end = rest
        .iter()
        .take(longest)
        .position(|byte| matches!(byte, b'\'' | b'\n'));
    match end {
        Some(length) if rest[length] == b'\'' => body + escape + length + 2,
        _ => body,
    }
}

fn run_length(source: &[u8], offset: usize, byte: u8) -> usize {
    let rest = &source[offset..];
    rest.iter().take_while(|next| **next == byte).count()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Regular,
    Verbatim,
    /// Closed by this many quotes.
    Raw(usize),
}

#[derive(Clone, Copy)]
struct Text {
    style: Style,
    /// Number of `$`; holes only exist if there are any.
    dollars: usize,
    /// Number of open braces in the code of the current hole.
    braces: usize,
}

impl Text {
    /// Returns an opened string and the offset after its opening quotes.
    fn open(source: &[u8], start: usize, quote: usize) -> (Self, usize) {
        let prefix = &source[start..quote];
        let quotes = run_length(source, quote, b'"');
        let (style, opening) = match quotes {
            _ if prefix.contains(&b'@') => (Style::Verbatim, 1),
            3.. => (Style::Raw(quotes), quotes),
            _ => (Style::Regular, 1),
        };
        let text = Self {
            style,
            dollars: prefix.iter().filter(|byte| **byte == b'$').count(),
            braces: 0,
        };
        (text, quote + opening)
    }

    /// Reads to the end of the string or into its next hole, and returns the
    /// offset there and whether it is a hole.
    fn skip_text(&self, source: &[u8], mut offset: usize) -> (usize, bool) {
        while let Some(&byte) = source.get(offset) {
            match (byte, self.style) {
                (b'\n', Style::Regular) => return (offset, false),
                (b'\\', Style::Regular) if source.get(offset + 1) != Some(&b'\n') => offset += 2,
                (b'"', Style::Verbatim) if source.get(offset + 1) == Some(&b'"') => offset += 2,
                (b'"', Style::Regular | Style::Verbatim) => return (offset + 1, false),
                (b'"', Style::Raw(closing)) => {
                    let quotes = run_length(source, offset, b'"');
                    offset += quotes;
                    if quotes >= closing {
                        return (offset, false);
                    }
                }
                (b'{', style) if self.dollars > 0 => {
                    let braces = run_length(source, offset, b'{');
                    offset += braces;
                    let is_hole = match style {
                        Style::Raw(_) => braces >= self.dollars,
                        // `{{` is an escaped brace.
                        _ => braces % 2 == 1,
                    };
                    if is_hole {
                        return (offset, true);
                    }
                }
                _ => offset += 1,
            }
        }
        (source.len(), false)
    }
}

/// Skips the string whose first quote is at `quote`, where `start` is the offset
/// of its first `$` or `@`. The holes of an interpolated string contain code,
/// which can contain further strings; those around it are kept in a vector.
pub(super) fn skip_string(source: &[u8], start: usize, quote: usize) -> usize {
    let mut enclosing = Vec::new();
    let (mut text, mut offset) = Text::open(source, start, quote);
    loop {
        let (end, is_hole) = text.skip_text(source, offset);
        offset = end;
        if !is_hole {
            match enclosing.pop() {
                Some(outer) => text = outer,
                None => return offset,
            }
        }
        // The code of a hole, just opened or after a string in it.
        loop {
            match source.get(offset) {
                None => return source.len(),
                Some(b'{') => text.braces += 1,
                Some(b'}') if text.braces > 0 => text.braces -= 1,
                Some(b'}') => {
                    offset += match text.style {
                        Style::Raw(_) => run_length(source, offset, b'}').min(text.dollars),
                        _ => 1,
                    };
                    break;
                }
                Some(b'"' | b'$' | b'@') => {
                    let prefix = source[offset..].iter();
                    let prefix = prefix.take_while(|byte| matches!(byte, b'$' | b'@'));
                    let quote = offset + prefix.count();
                    if source.get(quote) == Some(&b'"') {
                        enclosing.push(text);
                        (text, offset) = Text::open(source, offset, quote);
                        break;
                    }
                    offset = quote;
                    continue;
                }
                Some(b'\'') => {
                    offset = skip_character(source, offset);
                    continue;
                }
                Some(_) => {}
            }
            offset += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{skip_character, skip_string};

    /// Skips the literal `text` starts with and returns what follows it.
    fn after(text: &str) -> &str {
        let quote = text.find('"').unwrap();
        &text[skip_string(text.as_bytes(), 0, quote)..]
    }

    #[test]
    fn strings_end_at_their_closing_delimiter() {
        for literal in [
            r#""""#,
            r#""a\"b\\""#,
            r#"@"c:\""quoted""\""#,
            "@\"two\nlines\"",
            r#"$"{{{a}}} {b["k"]} {(c ? "}" : '}')}""#,
            r#"$"{a switch { 1 => $"{b}", _ => "c" }}""#,
            "$@\"{a} \"\"x\"\"\n{b}\"",
            r#"@$"{a}\""#,
            r#"$"{$"{$"{x}"}"}""#,
            r#""""say "hi" {""""#,
            "\"\"\"\"\n\"\"\"\n\"\"\"\"",
            r#"$$"""{"a": {{b}}, "c": {d}}""""#,
            r#"$"{t:hh\:mm}""#,
        ] {
            assert_eq!(after(&format!("{literal}; }}")), "; }", "{literal}");
        }
    }

    #[test]
    fn unterminated_strings_end_with_the_line() {
        assert_eq!(after("\"abc\nclass"), "\nclass");
        assert_eq!(after("$\"abc\nclass"), "\nclass");
        assert_eq!(after("@\"abc\nclass"), "");
    }

    #[test]
    fn stray_apostrophes_are_not_character_literals() {
        for (text, end) in [
            (r"'a' ", 3),
            (r"'\'' ", 4),
            (r"'\\' ", 4),
            (r"'\u0041' ", 8),
            ("'\u{20ac}' ", 5),
            ("'t ", 1),
        ] {
            assert_eq!(skip_character(text.as_bytes(), 0), end, "{text}");
        }
    }
}
