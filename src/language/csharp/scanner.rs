//! Finds C# declarations without building a syntax tree.
//!
//! Members are read up to the token that shows what they declare. Their bodies
//! and initializers are then skipped by counting brackets, which [`Lexer`]
//! already separates from comments, literals and preprocessor directives.
//! Scopes are kept in a vector: nothing recurses, and every token is read once.
//!
//! To support new syntax, add modifiers to [`is_modifier`], and keywords that
//! introduce a declaration to [`Scanner::member`].

use std::borrow::Cow;

use super::lexer::{Lexer, Token};
use crate::language::{
    outline::{Declaration, Outline},
    qualify_namespace,
};

pub(in crate::language) fn scan(text: &str) -> Outline<'_> {
    let mut scanner = Scanner {
        lexer: Lexer::new(text),
        outline: Outline::default(),
        scopes: Vec::new(),
        scope: Scope::default(),
        start_line: 1,
    };
    while scanner.member() {}
    scanner.outline
}

/// What a member is declared in.
#[derive(Clone, Copy, Default)]
struct Scope {
    /// The declaration to end at the closing brace.
    declaration: Option<u32>,
    namespace: Option<u32>,
    /// The enclosing type, if any.
    parent: Option<u32>,
}

struct Scanner<'s> {
    lexer: Lexer<'s>,
    outline: Outline<'s>,
    /// Scopes around the current one.
    scopes: Vec<Scope>,
    scope: Scope,
    /// Line on which the current member starts.
    start_line: u32,
}

fn is_modifier(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "async"
            | "closed"
            | "const"
            | "extern"
            | "file"
            | "fixed"
            | "internal"
            | "new"
            | "override"
            | "partial"
            | "private"
            | "protected"
            | "public"
            | "readonly"
            | "ref"
            | "required"
            | "safe"
            | "sealed"
            | "static"
            | "unsafe"
            | "virtual"
            | "volatile"
    )
}

impl<'s> Scanner<'s> {
    /// Reads one member, or whatever else is between members. Returns false at
    /// the end of the file.
    fn member(&mut self) -> bool {
        self.lexer.in_header = false;
        let mut token = self.lexer.next();
        self.lexer.in_header = true;
        self.start_line = self.lexer.line;
        self.lexer.closed_if = None;
        while token == Token::Mark(b'[') {
            let start = self.lexer.start;
            self.skip_group();
            let text = self.lexer.text_since(start);
            if let Some((target, _)) = text.split_once(':')
                && matches!(target[1..].trim(), "assembly" | "module")
            {
                return true;
            }
            token = self.lexer.next();
            // Attributes in an `#if` of their own start with it.
            if let Some(line) = self.lexer.closed_if {
                self.start_line = self.start_line.min(line);
            }
        }
        match token {
            Token::End => return false,
            Token::Mark(b'}') => self.close_scope(),
            // The initializer of the property before.
            Token::Mark(b'=') => {
                self.skip_expression();
                self.end((self.outline.declarations.len() as u32).checked_sub(1));
            }
            _ => self.declaration(token),
        }
        true
    }

    /// Reads a member from its first token after the attributes.
    fn declaration(&mut self, mut token: Token) {
        // A method or property is a type followed by a name. `names` counts both,
        // and `name` is the last one.
        let mut names = 0;
        let mut name = "";
        let mut kind = "method";
        loop {
            match token {
                Token::Word => match self.lexer.word() {
                    "class" | "struct" => return self.type_declaration("class"),
                    "interface" => return self.type_declaration("interface"),
                    "enum" => return self.type_declaration("enum"),
                    "operator" | "this" => return self.skip_member(None),
                    word if names > 0 => (names, name) = (names + 1, word),
                    "record" => return self.type_declaration("class"),
                    "namespace" => return self.namespace(),
                    "using" | "event" => return self.skip_statement(),
                    "extension" if self.scope.parent.is_some() => return self.extension(),
                    // `delegate*` is a type, also as the return type of a delegate.
                    "delegate" if kind == "delegate" => names = 1,
                    "delegate" => kind = "delegate",
                    // Starts like a member whose type has this name.
                    "union" => (kind, names) = ("union", 1),
                    word if is_modifier(word) => {}
                    // Outside of types, anything else is a statement.
                    _ if kind == "method" && self.scope.parent.is_none() => {
                        return self.skip_statement();
                    }
                    word => (names, name) = (1, word),
                },
                // The part of a name before a dot does not count.
                Token::Mark(b'.') => names = names.max(1) - 1,
                Token::Mark(b'<') => self.skip_angles(),
                Token::Mark(b'[') => self.skip_group(),
                Token::Mark(b'*') if kind == "delegate" && names == 0 => {
                    (kind, names) = ("method", 1);
                }
                // `?` and `*` follow a type.
                Token::Mark(b'?' | b'*') => {}
                // Outside of types, a tuple also starts a statement.
                Token::Mark(b'(')
                    if names == 0 && kind == "method" && self.scope.parent.is_none() =>
                {
                    self.skip_group();
                    return self.skip_statement();
                }
                // A tuple type.
                Token::Mark(b'(') if names == 0 => {
                    names = 1;
                    self.skip_group();
                }
                Token::Mark(b'(') => {
                    let declaration = match names {
                        1 if self.is_constructor(name) => Some(self.declare("constructor", name)),
                        1 => None,
                        _ if kind == "union" => {
                            let declaration = self.declare("class", name);
                            self.skip_group();
                            return self.type_body(declaration);
                        }
                        _ => Some(self.declare(kind, name)),
                    };
                    self.skip_group();
                    return self.skip_member(declaration);
                }
                Token::Mark(b'{') | Token::Arrow => {
                    let declaration = (names > 1).then(|| self.declare("property", name));
                    self.lexer.unread();
                    return self.skip_member(declaration);
                }
                Token::Mark(b'=' | b',') => return self.skip_expression(),
                Token::Mark(b'~') => return self.skip_member(None),
                Token::Mark(b'}') => return self.lexer.unread(),
                _ => return,
            }
            token = self.lexer.next();
        }
    }

    fn is_constructor(&self, name: &str) -> bool {
        let parent = self.scope.parent;
        let parent = parent.map(|index| &*self.outline.declarations[index as usize].name);
        parent.is_some_and(|parent| parent.trim_start_matches('@') == name.trim_start_matches('@'))
    }

    fn declare(&mut self, kind: &'static str, name: &'s str) -> u32 {
        self.outline.push(Declaration {
            name: Cow::Borrowed(name),
            kind,
            start_line: self.start_line,
            end_line: self.lexer.line,
            namespace: self.scope.namespace,
            parent: self.scope.parent,
        })
    }

    /// Ends a declaration on the current line.
    fn end(&mut self, declaration: Option<u32>) {
        if let Some(index) = declaration {
            self.outline.declarations[index as usize].end_line = self.lexer.line;
        }
    }

    /// Reads a type from its name on.
    fn type_declaration(&mut self, kind: &'static str) {
        let mut token = self.lexer.next();
        if matches!(self.lexer.word(), "class" | "struct") {
            // `record class` and `record struct`.
            token = self.lexer.next();
        }
        if token != Token::Word {
            return self.lexer.unread();
        }
        let declaration = self.declare(kind, self.lexer.word());
        if kind == "enum" {
            self.skip_member(Some(declaration));
        } else {
            self.type_body(declaration);
        }
    }

    fn type_body(&mut self, declaration: u32) {
        if self.skip_header() == Token::Mark(b'{') {
            self.open_scope(Scope {
                declaration: Some(declaration),
                parent: Some(declaration),
                ..self.scope
            });
        }
        self.end(Some(declaration));
    }

    /// Reads an extension block. Its members belong to the class around it.
    fn extension(&mut self) {
        if self.skip_header() == Token::Mark(b'{') {
            self.open_scope(Scope {
                declaration: None,
                ..self.scope
            });
        }
    }

    fn namespace(&mut self) {
        if self.lexer.next() != Token::Word {
            return self.lexer.unread();
        }
        let (start, line) = (self.lexer.start, self.lexer.line);
        let mut name = self.lexer.word();
        while matches!(self.lexer.next(), Token::Word | Token::Mark(b'.'))
            && self.lexer.line == line
        {
            name = self.lexer.text_since(start);
        }
        self.lexer.unread();
        let index = self.outline.declarations.len() as u32;
        let end = self.skip_header();
        // `namespace A;` is always at the top level, and replaces an earlier one.
        let around = self.scope.namespace.filter(|_| end == Token::Mark(b'{'));
        let around = around.map(|index| &*self.outline.declarations[index as usize].name);
        let name = qualify_namespace(around, name);
        self.outline.push(Declaration {
            name,
            kind: "namespace",
            start_line: self.start_line,
            end_line: self.lexer.line,
            namespace: None,
            parent: None,
        });
        if end == Token::Mark(b'{') {
            self.open_scope(Scope {
                declaration: Some(index),
                namespace: Some(index),
                parent: None,
            });
        } else {
            self.scope.namespace = Some(index);
        }
    }

    fn open_scope(&mut self, scope: Scope) {
        self.scopes.push(std::mem::replace(&mut self.scope, scope));
    }

    fn close_scope(&mut self) {
        // A closing brace too many is ignored.
        if let Some(outer) = self.scopes.pop() {
            self.end(self.scope.declaration);
            self.scope = outer;
        }
    }

    // Skipping.

    /// Skips to after the brace that closes the block just opened. Nothing else is
    /// counted, as inactive code need not have balanced parentheses.
    fn skip_block(&mut self) {
        let depth = self.lexer.depth;
        self.lexer.in_header = false;
        while self.lexer.depth >= depth && self.lexer.next() != Token::End {}
        self.lexer.in_header = true;
    }

    /// Skips to after the parenthesis or bracket that closes the one just opened.
    fn skip_group(&mut self) {
        let mut depth = 1;
        while depth > 0 {
            match self.lexer.next() {
                Token::Mark(b'(' | b'[') => depth += 1,
                Token::Mark(b')' | b']') => depth -= 1,
                Token::Mark(b'{') => self.skip_block(),
                // It was never closed.
                Token::Mark(b'}') | Token::End => return self.lexer.unread(),
                _ => {}
            }
        }
    }

    /// Skips type arguments or parameters after their `<`.
    fn skip_angles(&mut self) {
        let mut depth = 1;
        while depth > 0 {
            match self.lexer.next() {
                Token::Mark(b'<') => depth += 1,
                Token::Mark(b'>') => depth -= 1,
                Token::Mark(b'(' | b'[') => self.skip_group(),
                Token::Mark(b';' | b'{' | b'}') | Token::Arrow | Token::End => {
                    return self.lexer.unread();
                }
                _ => {}
            }
        }
    }

    /// Skips base types, constraints and the like, and returns the token that
    /// starts the body or ends a declaration without one.
    fn skip_header(&mut self) -> Token {
        loop {
            match self.lexer.next() {
                Token::Mark(b'(' | b'[') => self.skip_group(),
                token @ (Token::Mark(b'{' | b';') | Token::Arrow | Token::End) => return token,
                Token::Mark(b'}') => {
                    self.lexer.unread();
                    return Token::Mark(b';');
                }
                _ => {}
            }
        }
    }

    /// Skips the rest of a member with its body, and ends its declaration there.
    fn skip_member(&mut self, declaration: Option<u32>) {
        match self.skip_header() {
            Token::Mark(b'{') => self.skip_block(),
            Token::Arrow => self.skip_expression(),
            _ => {}
        }
        self.end(declaration);
    }

    /// Skips to after the next semicolon outside of brackets.
    fn skip_expression(&mut self) {
        loop {
            match self.lexer.next() {
                Token::Mark(b'(' | b'[') => self.skip_group(),
                Token::Mark(b'{') => self.skip_block(),
                // Without a semicolon, the brace closes the scope.
                Token::Mark(b'}') => return self.lexer.unread(),
                Token::Mark(b';') | Token::End => return,
                _ => {}
            }
        }
    }

    /// Skips to after the next semicolon or block outside of parentheses.
    fn skip_statement(&mut self) {
        loop {
            match self.lexer.next() {
                Token::Mark(b'(' | b'[') => self.skip_group(),
                Token::Mark(b'{') => return self.skip_block(),
                Token::Mark(b'}') => return self.lexer.unread(),
                Token::Mark(b';') | Token::End => return,
                _ => {}
            }
        }
    }
}
