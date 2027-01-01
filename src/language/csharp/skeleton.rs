//! Shortens C# before Tree-sitter reads it. Bodies, initializers, parameters, attributes, fields,
//! `using` lines and comments are most of a typical file, and none of them hold a declaration that
//! is indexed.
//!
//! This only finds where such a part starts and ends, from a few keywords, brackets, literals,
//! comments and preprocessor lines. Anything unusual makes it give up. Then, or
//! if Tree-sitter finds a syntax error in the result, the whole file is parsed instead. Line breaks
//! are kept, so lines of the result are lines of the source.

/// Interpolated strings inside each other before giving up, which bounds the recursion.
const MAX_STRING_NESTING: usize = 16;

/// Conditions inside each other before giving up, as each is read again for the one inside of it.
const MAX_CONDITION_NESTING: usize = 64;

/// Words that are in no expression, except inside of brackets.
const DECLARATION_WORDS: [&str; 12] = [
    "public",
    "private",
    "protected",
    "internal",
    "abstract",
    "virtual",
    "override",
    "void",
    "class",
    "struct",
    "interface",
    "enum",
];

const BYTE_ORDER_MARK: char = '\u{feff}';

/// The source without the parts that cannot hold declarations, or `None` if it is not plain enough.
pub(super) fn skeleton(source: &str) -> Option<String> {
    let mut shortener = Shortener {
        source,
        bytes: source.as_bytes(),
        position: if source.starts_with(BYTE_ORDER_MARK) {
            BYTE_ORDER_MARK.len_utf8()
        } else {
            0
        },
        copied: 0,
        output: String::with_capacity(source.len() / 2),
        conditionals: Vec::new(),
        containers: 0,
        string_nesting: 0,
    };
    shortener.declarations()?;
    shortener.output.push_str(&source[shortener.copied..]);
    Some(shortener.output)
}

struct Shortener<'s> {
    source: &'s str,
    bytes: &'s [u8],
    position: usize,
    /// End of the source that is already in the output, or left out of it.
    copied: usize,
    output: String,
    /// Bracket depth at every open `#if`.
    conditionals: Vec<usize>,
    /// Types and namespaces around the current position.
    containers: usize,
    string_nesting: usize,
}

/// What the words of a declaration say about it.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// Nothing but attributes so far.
    Unknown,
    /// A type or namespace, whose braces hold declarations.
    Container,
    /// Words that can still become anything. A field or `using` if it ends like this.
    Field,
    /// A member that is known not to be a field. In `where T : class`, it does not become a type.
    Other,
}

impl<'s> Shortener<'s> {
    fn declarations(&mut self) -> Option<()> {
        loop {
            self.between_declarations()?;
            match self.peek(0) {
                None => break,
                Some(b'}') => {
                    self.containers = self.containers.checked_sub(1)?;
                    self.position += 1;
                }
                Some(_) => self.declaration()?,
            }
        }
        (self.containers == 0 && self.conditionals.is_empty()).then_some(())
    }

    /// Steps over whitespace, comments and preprocessor lines, and keeps only the conditions.
    fn between_declarations(&mut self) -> Option<()> {
        while let Some(byte) = self.peek(0) {
            let start = self.position;
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' => self.position += 1,
                b'/' if matches!(self.peek(1), Some(b'/' | b'*')) => {
                    self.comment()?;
                    self.cut(start, " ");
                }
                b'#' => {
                    if !self.directive(self.containers, 0)? {
                        self.cut(start, "");
                    }
                }
                _ => break,
            }
            if byte == b'\n' {
                self.cut_indentation();
            }
        }
        Some(())
    }

    /// Reads one declaration up to its `;`, the end of its body, or the start of the declarations
    /// in it. What follows a body, like `= 1;` after a property, counts as a declaration of its own.
    fn declaration(&mut self) -> Option<()> {
        let start = self.position;
        self.output.push_str(&self.source[self.copied..start]);
        self.copied = start;
        let output_length = self.output.len();
        let mut kind = match self.peek(0) {
            Some(b'=') => Kind::Other,
            _ => Kind::Unknown,
        };
        let (mut has_attributes, mut has_directives) = (false, false);
        // Open parentheses and square brackets.
        let mut brackets = 0_usize;
        while let Some(byte) = self.peek(0) {
            match byte {
                b'\n' => {
                    self.position += 1;
                    self.cut_indentation();
                }
                b'{' if brackets == 0 && kind == Kind::Container => {
                    self.containers += 1;
                    self.position += 1;
                    return Some(());
                }
                b'{' => {
                    self.cut_until(b"}", "")?;
                    self.position += 1;
                    if brackets == 0 {
                        return Some(());
                    }
                }
                b'}' => return None,
                b'[' if kind == Kind::Unknown && brackets == 0 => {
                    has_attributes |= self.attribute_list(has_attributes)?;
                }
                b'(' | b'[' => {
                    if byte == b'(' {
                        kind = kind.with_parentheses();
                        if brackets == 0 && self.containers > 0 && self.cut_parameters()? {
                            continue;
                        }
                    }
                    self.position += 1;
                    brackets += 1;
                }
                b')' | b']' => {
                    self.position += 1;
                    brackets = brackets.checked_sub(1)?;
                }
                b';' => {
                    self.position += 1;
                    if brackets == 0 {
                        if kind == Kind::Field && !has_directives {
                            self.output.truncate(output_length);
                            self.copied = start;
                            self.cut(start, "");
                        }
                        return Some(());
                    }
                }
                b'=' | b'<' | b'>' | b'!' if self.peek(1) == Some(b'=') => self.position += 2,
                b'=' if brackets == 0 => {
                    // The name of an operator like `+=`, and not an initializer.
                    if b"+-*/%&|^".contains(&self.bytes[self.position.saturating_sub(1)]) {
                        return None;
                    }
                    if self.peek(1) == Some(b'>') {
                        self.position += 1;
                        kind = Kind::Other;
                    }
                    self.cut_until(b";", " 0")?;
                }
                b'"' => self.string()?,
                b'\'' => self.character()?,
                b'#' => {
                    self.directive(self.containers + brackets, 0)?;
                    has_directives = true;
                }
                b'/' if matches!(self.peek(1), Some(b'/' | b'*')) => {
                    let start = self.position;
                    self.comment()?;
                    self.cut(start, " ");
                }
                _ if is_word(byte) => {
                    let word = self.word();
                    // Some spaces are not ASCII, and would hide a keyword.
                    if !word.is_ascii()
                        && word.contains(|c: char| !(c.is_alphanumeric() || c == '_'))
                    {
                        return None;
                    }
                    // A block of extension members looks like a constructor.
                    if word == "extension" && matches!(self.next_visible(), Some(b'(' | b'<')) {
                        return None;
                    }
                    // Tree-sitter knows only some forms of `union Pet(Cat, Dog) { }`.
                    if word == "union" && self.next_visible().is_some_and(is_word) {
                        return None;
                    }
                    if brackets == 0 {
                        kind = kind.after(word);
                    }
                }
                _ => self.position += 1,
            }
        }
        // Attributes of the assembly belong to no declaration.
        (brackets == 0 && kind == Kind::Unknown).then_some(())
    }

    /// Shortens the attributes in one pair of brackets, or leaves them out if the declaration has
    /// some already. Returns whether they belong to a declaration.
    fn attribute_list(&mut self, has_attributes: bool) -> Option<bool> {
        let start = self.position;
        self.position += 1;
        let target = self.source[self.position..].trim_ascii_start();
        if target.starts_with('/') {
            return None;
        }
        let is_global = ["assembly", "module"].iter().any(|word| {
            let rest = target.strip_prefix(word).map(str::trim_ascii_start);
            rest.is_some_and(|rest| rest.starts_with(':') && !rest.starts_with("::"))
        });
        self.skip_until(b"]")?;
        self.position += 1;
        // A declaration starts on the line of its first attribute, or of the `#if` around it. There,
        // Tree-sitter accepts only one list, so it has to see that there are more.
        let is_needed = !has_attributes || !self.conditionals.is_empty();
        self.cut(start, if is_needed && !is_global { "[A]" } else { "" });
        Some(!is_global)
    }

    /// Leaves out the parameters in the parentheses at the current position. Returns false, and
    /// stays there, if something else follows than a body, `;`, `=` or `:`, like the name after a
    /// tuple type.
    fn cut_parameters(&mut self) -> Option<bool> {
        let open = self.position;
        self.position += 1;
        self.skip_until(b")")?;
        let close = self.position;
        self.position += 1;
        if !matches!(self.next_visible(), Some(b'{' | b';' | b'=' | b':')) {
            self.position = open;
            return Some(false);
        }
        self.position = close;
        self.cut(open + 1, "");
        self.position += 1;
        Some(true)
    }

    /// Leaves out everything between the byte at the current position and `end`, and stops there.
    fn cut_until(&mut self, end: &[u8], replacement: &str) -> Option<()> {
        self.position += 1;
        let start = self.position;
        self.skip_until(end)?;
        self.cut(start, replacement);
        Some(())
    }

    /// Replaces the source from `start` to the current position, except for its line breaks.
    fn cut(&mut self, start: usize, replacement: &str) {
        self.output.push_str(&self.source[self.copied..start]);
        self.output.push_str(replacement);
        let lines = self.bytes[start..self.position]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count();
        self.output.extend(std::iter::repeat_n('\n', lines));
        self.copied = self.position;
    }

    fn cut_indentation(&mut self) {
        let start = self.position;
        while matches!(self.peek(0), Some(b' ' | b'\t')) {
            self.position += 1;
        }
        if self.position > start {
            self.cut(start, "");
        }
    }

    /// Moves to the first of `ends` that is outside of any brackets opened on the way.
    fn skip_until(&mut self, ends: &[u8]) -> Option<()> {
        let conditionals = self.conditionals.len();
        let mut depth = 0_usize;
        loop {
            let byte = self.peek(0)?;
            if depth == 0 && ends.contains(&byte) {
                return (self.conditionals.len() == conditionals).then_some(());
            }
            match byte {
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    self.position += 1;
                }
                b')' | b']' | b'}' => {
                    depth = depth.checked_sub(1)?;
                    self.position += 1;
                }
                b'"' => self.string()?,
                b'\'' => self.character()?,
                b'#' => {
                    // A `;` in there may be the end. Nothing else would tell that it was missed.
                    let may_hold_end = depth == 0 && ends == b";";
                    if may_hold_end || !self.condition_without_branches()? {
                        self.directive(depth, conditionals)?;
                    }
                }
                b'/' if matches!(self.peek(1), Some(b'/' | b'*')) => self.comment()?,
                _ if depth == 0 && ends == b";" && is_word(byte) => {
                    // The `;` is missing, and this is the next declaration.
                    if DECLARATION_WORDS.contains(&self.word()) {
                        return None;
                    }
                }
                _ => self.position += 1,
            }
        }
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.position + offset).copied()
    }

    fn word(&mut self) -> &'s str {
        let start = self.position;
        while self.peek(0).is_some_and(is_word) {
            self.position += 1;
        }
        &self.source[start..self.position]
    }

    /// The next byte that is no whitespace.
    fn next_visible(&self) -> Option<u8> {
        let rest = &self.bytes[self.position..];
        rest.iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
    }

    fn skip_line(&mut self) -> Option<()> {
        let rest = &self.bytes[self.position..];
        let length = rest
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))
            .unwrap_or(rest.len());
        self.position += length;
        // A carriage return alone ends the line for some readers, but not for others.
        (rest.get(length) != Some(&b'\r') || rest.get(length + 1) == Some(&b'\n')).then_some(())
    }

    fn comment(&mut self) -> Option<()> {
        if self.peek(1) == Some(b'/') {
            self.skip_line()?;
        } else {
            self.position += 2 + self.source[self.position + 2..].find("*/")? + 2;
        }
        Some(())
    }

    /// Steps from an `#if` to its `#endif` if there is no other branch, like a compiler for which the
    /// condition is false. So it can open a bracket that another one closes. Returns false, and
    /// stays there, if there are branches or this is another directive.
    fn condition_without_branches(&mut self) -> Option<bool> {
        let rest = &self.source[self.position..];
        if !self.is_at_line_start() || directive_name(rest) != Some("if") {
            return Some(false);
        }
        let mut nesting = 0;
        let mut end = self.position;
        for line in rest.split_inclusive('\n') {
            end += line.len();
            match directive_name(line) {
                Some("if") => nesting += 1,
                Some("elif" | "else") if nesting == 1 => return Some(false),
                Some("endif") => nesting -= 1,
                _ => {}
            }
            let text = line.trim_end_matches('\n');
            let text = text.strip_suffix('\r').unwrap_or(text);
            if nesting > MAX_CONDITION_NESTING || text.contains('\r') {
                return None;
            }
            if nesting == 0 {
                self.position = end - (line.len() - text.len());
                return Some(true);
            }
        }
        None
    }

    fn is_at_line_start(&self) -> bool {
        let before = self.source[..self.position].trim_end_matches([' ', '\t']);
        before.is_empty() || before.ends_with(['\n', BYTE_ORDER_MARK])
    }

    /// Steps over a preprocessor line, and returns whether it belongs to a condition. A condition
    /// has to end in the part of the source where it began, and every branch has to close the
    /// brackets that it opens.
    fn directive(&mut self, depth: usize, outer_conditionals: usize) -> Option<bool> {
        if !self.is_at_line_start() {
            return None;
        }
        self.position += 1;
        while matches!(self.peek(0), Some(b' ' | b'\t')) {
            self.position += 1;
        }
        let word = self.word();
        self.skip_line()?;
        match word {
            "if" => self.conditionals.push(depth),
            "elif" | "else" | "endif" => {
                if self.conditionals.len() <= outer_conditionals {
                    return None;
                }
                if self.conditionals.last() != Some(&depth) {
                    return None;
                }
                if word == "endif" {
                    self.conditionals.pop();
                }
            }
            _ => return Some(false),
        }
        Some(true)
    }

    fn character(&mut self) -> Option<()> {
        let content = if self.peek(1)? == b'\\' { 2 } else { 1 };
        // Any more bytes than in '\U0001F600' are an apostrophe in text that is not code.
        let end = (content + 1..12).find(|offset| self.peek(*offset) == Some(b'\''))?;
        self.position += end + 1;
        Some(())
    }

    /// Steps over a string of any kind, from its first quote.
    fn string(&mut self) -> Option<()> {
        let prefix = self.bytes[..self.position]
            .iter()
            .rev()
            .take_while(|byte| matches!(byte, b'$' | b'@'));
        let (mut dollars, mut is_verbatim) = (0, false);
        for byte in prefix {
            match byte {
                b'$' => dollars += 1,
                _ => is_verbatim = true,
            }
        }
        let quotes = self.run_of(b'"');
        if !is_verbatim && quotes >= 3 {
            self.position += quotes;
            return self.raw_string(quotes, dollars);
        }
        self.position += 1;
        loop {
            match self.peek(0)? {
                b'"' if is_verbatim && self.peek(1) == Some(b'"') => self.position += 2,
                b'"' => break,
                b'\\' if !is_verbatim => self.position += 2,
                b'\n' if !is_verbatim => return None,
                b'{' if dollars > 0 && self.peek(1) == Some(b'{') => self.position += 2,
                b'{' if dollars > 0 => self.hole()?,
                _ => self.position += 1,
            }
        }
        self.position += 1;
        Some(())
    }

    fn raw_string(&mut self, quotes: usize, dollars: usize) -> Option<()> {
        loop {
            match self.peek(0)? {
                b'"' => {
                    let run = self.run_of(b'"');
                    self.position += run;
                    if run >= quotes {
                        return (run == quotes).then_some(());
                    }
                }
                b'{' if dollars > 0 => {
                    let run = self.run_of(b'{');
                    self.position += run;
                    if run >= dollars {
                        self.position -= 1;
                        self.hole()?;
                        self.position += dollars - 1;
                    }
                }
                _ => self.position += 1,
            }
        }
    }

    /// Steps over `{code}` or `{code:format}` in an interpolated string.
    fn hole(&mut self) -> Option<()> {
        self.string_nesting += 1;
        if self.string_nesting > MAX_STRING_NESTING {
            return None;
        }
        self.position += 1;
        self.skip_until(b":}")?;
        loop {
            match self.peek(0)? {
                b'}' => break,
                b'\\' => self.position += 2,
                b'"' | b'{' | b'\n' => return None,
                _ => self.position += 1,
            }
        }
        self.position += 1;
        self.string_nesting -= 1;
        Some(())
    }

    fn run_of(&self, byte: u8) -> usize {
        self.bytes[self.position..]
            .iter()
            .take_while(|next| **next == byte)
            .count()
    }
}

impl Kind {
    fn with_parentheses(self) -> Self {
        match self {
            Self::Container => self,
            _ => Self::Other,
        }
    }

    fn after(self, word: &str) -> Self {
        match (self, word) {
            (
                Self::Unknown | Self::Field,
                "namespace" | "class" | "struct" | "interface" | "record",
            ) => Self::Container,
            // `enum A;` is not a field.
            (Self::Unknown | Self::Field, "enum") => Self::Other,
            (Self::Unknown, _) => Self::Field,
            _ => self,
        }
    }
}

fn directive_name(line: &str) -> Option<&str> {
    let text = line.trim_start_matches([' ', '\t']).strip_prefix('#')?;
    let text = text.trim_start_matches([' ', '\t']);
    let end = text.bytes().position(|byte| !is_word(byte));
    Some(&text[..end.unwrap_or(text.len())])
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::{CSHARP, LanguageAdapter, collect, outline::Outline, parser_for};

    /// Parses `source` as it is. `None` if it has syntax errors.
    fn parse(source: &str) -> Option<Outline<'static>> {
        thread_local! {
            static PARSERS: std::cell::RefCell<Vec<(tree_sitter::Language, tree_sitter::Parser)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let tree = PARSERS.with_borrow_mut(|parsers| {
            let parser = parser_for(parsers, CSHARP.grammar(None)).unwrap();
            parser.parse(source, None).unwrap()
        });
        (!tree.root_node().has_error()).then(|| collect(&tree, source, &CSHARP).into_owned())
    }

    /// Checks that the skeleton has the declarations of the source, and returns their number.
    #[track_caller]
    fn assert_equivalent(source: &str) -> usize {
        let skeleton = skeleton(source).expect("gave up");
        let expected = parse(source).expect("the source has syntax errors");
        let actual = parse(&skeleton)
            .unwrap_or_else(|| panic!("the skeleton has syntax errors: {skeleton}"));
        assert_eq!(actual, expected, "{skeleton}");
        expected.declarations.len()
    }

    const SAMPLE: &str = r##"// Apostrophe's and "quotes" { in a comment
using System;
using Table = System.Collections.Generic.Dictionary<string, int>;
[assembly: Description("} class Wrong { ")]
#nullable enable
namespace Acme.Tools
{
    #region It's a region {
    /// <summary>class Commented { }</summary>
    [Serializable, Description("]")]
    [Obsolete(nameof(Größe))]
    public partial class Größe<T> : Base, IDisposable where T : class, new()
    {
        private const string Regular = "\\\" } {", Second = @"C:\" + @"a "" } b";
        private static readonly char[] Characters = { '{', '\'', '\\', '"', '\u007B' };
        private string hole = $"{{ {(a ? "}" : $"{b["}"]}")} {time:hh\:mm} {global::System.Math.PI:F2}";
        private string verbatim = $@"{{ ""{a["x"]}"" \", reversed = @$"\{a}";
        private string raw = """ " "" } { \ """, interpolated = $$"""{ {{a["}"]}} }""";
        public event EventHandler? Changed, Closed;
        public event EventHandler Custom { add { Use(value); } remove { } }
        public int Count { get; private set; } = Math.Max(1,
            2);
        public int this[int index] { get => index; set { } }
        public string Name => Get(() => { return "}"; });
        (int Left, string Right) Pair { get; }
        public Größe(int a = '(') : base(a, new[] { 1 }) { }
        ~Größe() { }
        public static bool operator ==(Größe<T> a, Größe<T> b) { return a <= b; }
        public static (int, int) Tuple((int, int) pair, [CallerFilePath] string path = ")") => pair;
        void IDisposable.Dispose() /* } */ { if (a) { class_ = "class"; } else { } }
        public void Constrained<U>(U value)
            where U : class
        {
            void Local() { }
            Run(delegate { });
        }
#if DEBUG && !TRACE
        void Branch() { }
#elif TRACE
        void Branch(int a) { }
#else
        void Branch(string a)
        {
#if NESTED
            Use('{');
#pragma warning disable CS0168 // it's
#endif
        }
#endif
#if NET
        [Obsolete]
#endif
        [Other(1)]
        extern static int Last(int a);
        public enum State : byte { [Description("a")] On = 1, Off }
        internal delegate void Handler(object sender, int[] values);
        protected interface INested { void Run(); int Value { get; } }
        record struct Point(int X, int Y);
        public record Person(string Name) { public int Age { get; init; } };
    }
    #endregion
}
"##;

    #[test]
    fn keeps_the_declarations_and_their_lines() {
        let source = format!("{BYTE_ORDER_MARK}{SAMPLE}");
        assert_eq!(assert_equivalent(&source), 21);
        assert_equivalent(&source.replace('\n', "\r\n"));
        let skeleton = skeleton(&source).unwrap();
        assert!(skeleton.len() < source.len() / 2, "{skeleton}");
        assert_eq!(skeleton.lines().count(), source.lines().count());
    }

    #[test]
    fn shortens_other_kinds_of_files() {
        for source in [
            "",
            "// only a comment",
            "[assembly: A(\"b\")]\n[module: B]\n",
            "namespace A.B;\n\nusing C;\n[D(1)]\n[E]\nclass F;\ninterface G { }\n",
            "using A;\nusing var b = C(\"}\");\nif (b) { D(); } else { E(); }\nclass F { int G() => 1; }",
            "class A { private enum B; [C] enum D : byte; enum E { F } }",
            "class A { int record; int B { get; }\n= new int[] { 1, 2 }.Length; struct C { } };\n",
            "#if A\nusing B;\n#endif\n#if C\n[D]\n#endif\nclass E { }\n",
            "class A {\n[assembly::B.C]\nvoid D() { }\n}",
            "class A { int union; static bool operator >=(A b, A c) => b.union >= 1; }",
        ] {
            assert_equivalent(source);
        }
    }

    #[test]
    fn a_condition_in_a_body_counts_as_if_it_was_not_there() {
        // In the second one, the loop of `B` must not reach the end of `D`.
        for source in [
            "class A {\n void B() {\n#if X\n do {\n#endif\n#if X\n } while (b); // '\n#endif\n }\n void F() { }\n}",
            "class A {\n void B() {\n#if X\n foreach (var b in c) {\n#endif\n }\n class C { }\n void D() {\n\
             #if X\n#if Y\n }\n#else\n }\n#endif\n#endif\n }\n}",
        ] {
            let skeleton = skeleton(source).unwrap();
            let names = parse(&skeleton).unwrap().declarations;
            let names = names.iter().map(|found| (&*found.name, found.start_line));
            let expected: &[(&str, u32)] = if source.contains("class C") {
                &[("A", 1), ("B", 2), ("C", 7), ("D", 8)]
            } else {
                &[("A", 1), ("B", 2), ("F", 10)]
            };
            assert_eq!(names.collect::<Vec<_>>(), expected, "{skeleton}");
        }
    }

    #[test]
    fn gives_up_on_anything_unclear() {
        for source in [
            "class A {",
            "class A { } }",
            "class A { void B() { ( } }",
            "class A { int b = 1 }",
            "class A { string b = \"c; }",
            "class A { string b = \"c\n\"; }",
            "class A { string b = @\"c; }",
            "class A { string b = \"\"\"c\"\"; }",
            "class A { string b = $\"{c\"; }",
            "class A { char b = '; }",
            "class A { /* }",
            "class A { } // old Mac line end\rclass B { }",
            "class A { void B() { c #if D\n } }",
            "class A { void B() {\n#if C\n } }",
            "class A { void B() {\n#endif\n } }",
            "class A { void operator +=(A b) { } void C() { } int D; }",
            "class A { void operator /=(A b) { } void C() { } int D; }",
            "class A { int b = 5\n public void C() { } int D; }",
            "class A { int b =\n#if C\n 1;\n#endif\n#if !C\n 2;\n#endif\n int D() { } int E; }",
            "class A { int b =>\n#if C\n 1; int D() { } int E =\n#endif\n 2; }",
            "class A { int B => 5\n class C { } int D; }",
            "public union A(B, C) { public class D { } }",
            "[ /* a */ assembly: B]\nclass C { }",
            "#if A\nclass B {\n#else\nclass C {\n#endif\n }",
            "class A {\n void B() {\n#if C\n if (c) {\n#else\n#endif\n }\n }\n}",
            "static class A { extension(B b) { void C() { } } }",
            "public\u{a0}class A { }",
            "class A",
        ] {
            assert_eq!(skeleton(source), None, "{source}");
        }
        let nested = format!("{}1{}", "$\"{".repeat(100_000), "}\"".repeat(100_000));
        assert_eq!(
            skeleton(&format!("class A {{ string B = {nested}; }}")),
            None
        );
    }

    #[test]
    fn hostile_sources_take_linear_time() {
        let started = std::time::Instant::now();
        for part in [
            "(",
            "{",
            "[",
            "[(",
            "<",
            "\"",
            "$\"{",
            "$",
            "'",
            "/*",
            "#if\n",
            "#if\n#else\n",
            "#",
            "class A{",
            "=",
            "()",
            "() ",
            "[]\n",
            "extension ",
            "a;",
        ] {
            let parts = part.repeat(50_000);
            let _ = skeleton(&parts);
            let _ = skeleton(&format!("class A {{ {parts}"));
        }
        assert!(started.elapsed().as_secs() < 10);
    }

    /// Replaces every character of the sample in turn.
    #[test]
    fn damaged_sources_keep_their_declarations_or_are_refused() {
        let mut compared = 0;
        for (position, character) in SAMPLE.char_indices() {
            let (before, after) = SAMPLE.split_at(position);
            let rest = &after[character.len_utf8()..];
            let replacement = ["", "\"", "{", "}", "(", "/", "#", "\n"][position % 8];
            let damaged = format!("{before}{replacement}{rest}");
            if let Some(skeleton) = skeleton(&damaged)
                && let Some(actual) = parse(&skeleton)
                && let Some(expected) = parse(&damaged)
            {
                assert_eq!(
                    actual, expected,
                    "{replacement:?} at {position}: {skeleton}"
                );
                compared += 1;
            }
        }
        assert!(compared > 400, "{compared}");
    }
}
