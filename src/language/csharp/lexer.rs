//! Splits C# source into the few kinds of tokens that declarations are made of.
//! White space, comments and preprocessor directives are skipped, and a literal
//! is a single token, so brackets inside of them are never seen.

use super::literals::{skip_character, skip_comment, skip_string};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Token {
    /// An identifier or keyword.
    Word,
    /// A string, character or number.
    Literal,
    /// `=>`
    Arrow,
    /// Any other character, where `::` counts as a dot.
    Mark(u8),
    End,
}

/// An `#if` whose `#endif` was not reached yet.
struct Conditional {
    line: u32,
    /// Depth at the `#if`, unless it stood in the middle of a header or expression.
    depth: Option<usize>,
}

pub(super) struct Lexer<'s> {
    text: &'s str,
    source: &'s [u8],
    offset: usize,
    /// One-based line of the offset.
    pub(super) line: u32,
    /// Number of open braces.
    pub(super) depth: usize,
    /// To be set in the middle of a header or expression, which an `#else` cannot
    /// start again.
    pub(super) in_header: bool,
    /// Line of the `#if` that the last passed `#endif` belongs to.
    pub(super) closed_if: Option<u32>,
    conditionals: Vec<Conditional>,
    /// Whether only white space precedes the offset on its line.
    at_line_start: bool,
    token: Token,
    /// Offset of the last token.
    pub(super) start: usize,
    repeat: bool,
}

/// White space, or a byte order mark that a generator put code in front of.
fn is_space(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

/// Whether `character` can be part of a name. Any character outside of ASCII is
/// either this or a space, so the lexer never stops inside of one.
fn is_word(character: char) -> bool {
    match character {
        '_' | '\\' => true,
        _ if character.is_ascii() => character.is_ascii_alphanumeric(),
        _ => !is_space(character),
    }
}

fn line_end(source: &[u8], offset: usize) -> usize {
    let rest = &source[offset..];
    offset
        + rest
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(rest.len())
}

/// The word after the `#` at the start of `line`, or nothing for other lines.
fn directive(line: &[u8]) -> &[u8] {
    let Some(rest) = line.trim_ascii_start().strip_prefix(b"#") else {
        return b"";
    };
    let rest = rest.trim_ascii_start();
    let length = rest.iter().position(|byte| !byte.is_ascii_alphabetic());
    &rest[..length.unwrap_or(rest.len())]
}

impl<'s> Lexer<'s> {
    pub(super) fn new(text: &'s str) -> Self {
        Self {
            text,
            source: text.as_bytes(),
            offset: 0,
            line: 1,
            depth: 0,
            in_header: false,
            closed_if: None,
            conditionals: Vec::new(),
            at_line_start: true,
            token: Token::End,
            start: 0,
            repeat: false,
        }
    }

    /// Text of the last token.
    pub(super) fn word(&self) -> &'s str {
        self.text_since(self.start)
    }

    pub(super) fn text_since(&self, start: usize) -> &'s str {
        &self.text[start..self.offset]
    }

    /// Makes `next` return the last token once more.
    pub(super) fn unread(&mut self) {
        self.repeat = true;
    }

    pub(super) fn next(&mut self) -> Token {
        if !std::mem::take(&mut self.repeat) {
            self.skip_trivia();
            self.start = self.offset;
            self.at_line_start = false;
            self.token = self.read();
        }
        self.token
    }

    fn read(&mut self) -> Token {
        let Some(&byte) = self.source.get(self.offset) else {
            return Token::End;
        };
        match byte {
            b'"' | b'$' | b'@' => {
                let rest = &self.source[self.offset..];
                let prefix = rest.iter().take_while(|byte| matches!(byte, b'$' | b'@'));
                let quote = self.offset + prefix.count();
                if self.source.get(quote) == Some(&b'"') {
                    self.skip_to(skip_string(self.source, self.offset, quote));
                    return Token::Literal;
                }
                // `@` also allows a keyword as a name.
                self.skip_word(quote)
            }
            b'\'' => {
                self.offset = skip_character(self.source, self.offset);
                Token::Literal
            }
            b'=' if self.source.get(self.offset + 1) == Some(&b'>') => {
                self.offset += 2;
                Token::Arrow
            }
            b':' if self.source.get(self.offset + 1) == Some(&b':') => {
                self.offset += 2;
                Token::Mark(b'.')
            }
            b'0'..=b'9' => {
                self.skip_word(self.offset);
                Token::Literal
            }
            _ if !byte.is_ascii() || is_word(byte.into()) => self.skip_word(self.offset),
            _ => {
                self.offset += 1;
                match byte {
                    b'{' => self.depth += 1,
                    b'}' => self.depth = self.depth.saturating_sub(1),
                    _ => {}
                }
                Token::Mark(byte)
            }
        }
    }

    fn skip_word(&mut self, from: usize) -> Token {
        let rest = &self.text[from..];
        let length = rest.find(|character| !is_word(character));
        self.offset = from + length.unwrap_or(rest.len());
        Token::Word
    }

    /// Moves to `offset`, counting the lines in between.
    fn skip_to(&mut self, offset: usize) {
        let passed = &self.source[self.offset..offset];
        self.line += passed.iter().filter(|byte| **byte == b'\n').count() as u32;
        self.offset = offset;
    }

    fn skip_trivia(&mut self) {
        while let Some(&byte) = self.source.get(self.offset) {
            match byte {
                b'\n' => {
                    self.line += 1;
                    self.offset += 1;
                    self.at_line_start = true;
                }
                b'/' => match skip_comment(self.source, self.offset) {
                    Some(end) => self.skip_to(end),
                    None => return,
                },
                b'#' if self.at_line_start => self.directive(),
                _ if byte.is_ascii() && !byte.is_ascii_whitespace() => return,
                _ => match self.text[self.offset..].chars().next() {
                    Some(space) if is_space(space) => self.offset += space.len_utf8(),
                    _ => return,
                },
            }
        }
    }

    /// Skips a directive, and with it the branches that are not read.
    ///
    /// The first branch of an `#if` is always read, and the next one as long as the
    /// ones before left no brace open or closed one from before. After that, or in
    /// the middle of a header, the branches are variants of the same code, and
    /// reading another one would leave the braces unbalanced.
    fn directive(&mut self) {
        let end = line_end(self.source, self.offset);
        match directive(&self.source[self.offset..end]) {
            b"if" => self.conditionals.push(Conditional {
                line: self.line,
                depth: (!self.in_header).then_some(self.depth),
            }),
            b"elif" | b"else" => {
                let depth = self.conditionals.last().and_then(|found| found.depth);
                if self.in_header || depth != Some(self.depth) {
                    self.offset = end;
                    return self.skip_branches();
                }
            }
            b"endif" => {
                self.closed_if = self.conditionals.pop().map(|found| found.line);
            }
            _ => {}
        }
        self.offset = end;
    }

    /// Skips from the end of an `#elif` or `#else` line to the matching `#endif`.
    fn skip_branches(&mut self) {
        let mut nested = 0;
        while self.offset < self.source.len() {
            let start = self.offset + 1;
            let end = line_end(self.source, start);
            match directive(&self.source[start..end]) {
                b"if" => nested += 1,
                b"endif" if nested == 0 => return,
                b"endif" => nested -= 1,
                _ => {}
            }
            self.skip_to(end);
        }
    }
}
