mod csharp;
mod javascript;
mod minified;
mod outline;
mod rust;
mod typescript;

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fs,
    path::Path,
};

use anyhow::{Context, Result};
use tree_sitter::{Language, Node, ParseOptions, ParseState, Parser, Point, Tree};

use crate::{Symbol, config::SupportedLanguage};
pub use minified::{has_minified_name, is_minified};
pub use outline::{Declaration, Outline, decode};

/// Parse steps one file may spend before it is skipped. Token-dense generated
/// files (inline byte arrays) cost gigabytes of syntax tree for no symbols.
const MAX_PARSE_STEPS: u64 = 100_000;

use self::{
    csharp::CSharpAdapter, javascript::JavaScriptAdapter, rust::RustAdapter,
    typescript::TypeScriptAdapter,
};

pub(super) struct Definition<'tree> {
    pub kind: &'static str,
    pub name: Node<'tree>,
}

impl<'tree> Definition<'tree> {
    pub fn named(node: Node<'tree>, kind: &'static str) -> Option<Self> {
        Some(Self {
            kind,
            name: node.child_by_field_name("name")?,
        })
    }
}

pub(super) trait LanguageAdapter {
    fn name(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str];
    fn extensions(&self) -> &'static [&'static str];

    fn qualification_separator(&self) -> &'static str {
        "."
    }
}

/// A language that is parsed with Tree-sitter.
pub(super) trait TreeAdapter: LanguageAdapter {
    fn grammar(&self, path: Option<&Path>) -> Language;
    fn definition<'tree>(&self, node: Node<'tree>) -> Option<Definition<'tree>>;

    /// Whether the definition at `node` encloses the siblings after it instead of its children,
    /// like `namespace Acme;` in C#.
    fn applies_to_following_siblings(&self, _node: Node<'_>) -> bool {
        false
    }
}

static RUST: RustAdapter = RustAdapter;
static JAVASCRIPT: JavaScriptAdapter = JavaScriptAdapter;
static TYPESCRIPT: TypeScriptAdapter = TypeScriptAdapter;
static CSHARP: CSharpAdapter = CSharpAdapter;

fn adapter(language: SupportedLanguage) -> &'static dyn LanguageAdapter {
    match language {
        SupportedLanguage::Rust => &RUST,
        SupportedLanguage::JavaScript => &JAVASCRIPT,
        SupportedLanguage::TypeScript => &TYPESCRIPT,
        SupportedLanguage::CSharp => &CSHARP,
    }
}

pub(crate) fn language_from_alias(value: &str) -> Option<SupportedLanguage> {
    let value = value.trim().to_ascii_lowercase();
    SupportedLanguage::ALL
        .into_iter()
        .find(|language| adapter(*language).aliases().contains(&value.as_str()))
}

pub(crate) fn language_from_path(path: &Path) -> Option<SupportedLanguage> {
    language_from_extension(path.extension()?.to_str()?)
}

pub(crate) fn language_from_extension(extension: &str) -> Option<SupportedLanguage> {
    SupportedLanguage::ALL.into_iter().find(|language| {
        adapter(*language)
            .extensions()
            .iter()
            .any(|supported| extension.eq_ignore_ascii_case(supported))
    })
}

pub(crate) fn language_name(language: SupportedLanguage) -> &'static str {
    adapter(language).name()
}

/// Separates the parts of a qualified name in `language`.
pub fn qualification_separator(language: SupportedLanguage) -> &'static str {
    adapter(language).qualification_separator()
}

pub fn parse_file(path: &Path, language: SupportedLanguage) -> Result<Vec<Symbol>> {
    let source = fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    symbols(&source, language, Some(path))
}

pub fn parse_source(source: &[u8], language: SupportedLanguage) -> Result<Vec<Symbol>> {
    symbols(source, language, None)
}

pub(crate) fn symbols(
    source: &[u8],
    language: SupportedLanguage,
    path: Option<&Path>,
) -> Result<Vec<Symbol>> {
    Ok(outline(&decode(source), language, path)?.to_symbols(qualification_separator(language)))
}

/// Finds the declarations in `source` without copying their names. The path names the file in
/// messages, and its extension selects between dialects of a language.
pub fn outline<'s>(
    source: &'s str,
    language: SupportedLanguage,
    path: Option<&Path>,
) -> Result<Outline<'s>> {
    match language {
        SupportedLanguage::Rust => parse(source, &RUST, path),
        SupportedLanguage::JavaScript => parse(source, &JAVASCRIPT, path),
        SupportedLanguage::TypeScript => parse(source, &TYPESCRIPT, path),
        SupportedLanguage::CSharp => Ok(csharp::scan(source)),
    }
}

fn parse<'s>(
    source: &'s str,
    adapter: &dyn TreeAdapter,
    path: Option<&Path>,
) -> Result<Outline<'s>> {
    let tree = PARSERS
        .with_borrow_mut(|parsers| {
            let parser = parser_for(parsers, adapter.grammar(path))?;
            parse_tree(parser, source.as_bytes(), path)
        })
        .with_context(|| match path {
            Some(path) => format!("could not parse {} as {}", path.display(), adapter.name()),
            None => format!("could not parse {} source", adapter.name()),
        })?;
    Ok(tree.map_or_else(Outline::default, |tree| collect(&tree, source, adapter)))
}

thread_local! {
    /// Parsers are costly to set up compared with a typical source file, so each thread keeps one
    /// per grammar it has met.
    static PARSERS: RefCell<Vec<(Language, Parser)>> = const { RefCell::new(Vec::new()) };
}

fn parser_for(parsers: &mut Vec<(Language, Parser)>, grammar: Language) -> Result<&mut Parser> {
    let position = match parsers.iter().position(|(known, _)| *known == grammar) {
        Some(position) => position,
        None => {
            let mut parser = Parser::new();
            parser.set_language(&grammar)?;
            parsers.push((grammar, parser));
            parsers.len() - 1
        }
    };
    Ok(&mut parsers[position].1)
}

/// `None` means the file exceeded its parse budget and is skipped.
fn parse_tree(parser: &mut Parser, source: &[u8], path: Option<&Path>) -> Result<Option<Tree>> {
    let steps = Cell::new(0_u64);
    let mut progress = |_: &ParseState| {
        steps.set(steps.get() + 1);
        steps.get() > MAX_PARSE_STEPS
    };
    let mut read = |byte: usize, _: Point| source.get(byte..).unwrap_or_default();
    let tree = parser.parse_with_options(
        &mut read,
        None,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    );
    if tree.is_none() {
        // A cancelled parse would otherwise resume with the next file's source.
        parser.reset();
        if steps.get() <= MAX_PARSE_STEPS {
            anyhow::bail!("Tree-sitter did not produce a syntax tree");
        }
        eprintln!(
            "warning: skipping {} after {MAX_PARSE_STEPS} parse steps",
            path.map_or("<source>".into(), |path| path.display().to_string())
        );
    }
    Ok(tree)
}

/// Innermost declarations around a syntax node, as indices into the outline.
#[derive(Clone, Copy, Default)]
struct Scope {
    namespace: Option<u32>,
    parent: Option<u32>,
}

/// The children of one syntax node.
#[derive(Clone, Copy, Default)]
struct Siblings {
    /// Scope of the first child.
    outer: Scope,
    /// Scope of the next child, which an earlier one can have changed.
    next: Scope,
}

/// Walks the tree in source order. Scopes are kept on the heap because expressions can nest as
/// deep as the source is long, which would overflow a thread's stack.
fn collect<'s>(tree: &Tree, source: &'s str, adapter: &dyn TreeAdapter) -> Outline<'s> {
    let mut outline = Outline::default();
    let mut ancestors = Vec::new();
    let mut siblings = Siblings::default();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let mut inner = siblings.next;
        // Keywords and punctuation are most of a tree and never define anything.
        if node.is_named()
            && let Some(definition) = adapter.definition(node)
        {
            let is_sequel = adapter.applies_to_following_siblings(node);
            // `namespace A;` replaces an earlier one, as in the branches of an `#if`.
            let scope = if is_sequel {
                siblings.outer
            } else {
                siblings.next
            };
            inner = declare(node, &definition, source, scope, &mut outline).unwrap_or(inner);
            if is_sequel {
                siblings.next = inner;
            }
        }
        if cursor.goto_first_child() {
            ancestors.push(siblings);
            siblings = Siblings {
                outer: inner,
                next: inner,
            };
            continue;
        }
        while !cursor.goto_next_sibling() {
            let Some(parent) = ancestors.pop() else {
                return outline;
            };
            siblings = parent;
            cursor.goto_parent();
        }
    }
}

/// Records a definition and returns the scope of what it encloses. `None` if it has no name.
fn declare<'s>(
    node: Node<'_>,
    definition: &Definition<'_>,
    source: &'s str,
    scope: Scope,
    outline: &mut Outline<'s>,
) -> Option<Scope> {
    let name = source.get(definition.name.byte_range())?.trim();
    if name.is_empty() {
        return None;
    }
    let is_namespace = definition.kind == "namespace";
    let name = if is_namespace {
        let around = scope
            .namespace
            .map(|index| &*outline.declarations[index as usize].name);
        qualify_namespace(around, name)
    } else {
        Cow::Borrowed(name)
    };
    let index = Some(outline.push(Declaration {
        name,
        kind: definition.kind,
        start_line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
        namespace: scope.namespace,
        parent: scope.parent,
    }));
    Some(if is_namespace {
        Scope {
            namespace: index,
            ..scope
        }
    } else {
        Scope {
            parent: index,
            ..scope
        }
    })
}

/// Full name of the namespace `name` declared inside of `parent`.
fn qualify_namespace<'s>(parent: Option<&str>, name: &'s str) -> Cow<'s, str> {
    match parent {
        // The limit only matters in hostile files, for which names would grow without bound.
        Some(parent) if parent.len() < 1024 && !is_within(name, parent) => {
            Cow::Owned(format!("{parent}.{name}"))
        }
        _ => Cow::Borrowed(name),
    }
}

fn is_within(name: &str, parent: &str) -> bool {
    name.strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_dense_files_are_skipped_instead_of_exhausting_memory() {
        let elements = (0..800_000)
            .map(|value| format!("({})", value % 256))
            .collect::<Vec<_>>()
            .join(", ");
        let dense = format!("class ImageData {{ static values = [{elements}]; }}");

        let symbols = parse_source(dense.as_bytes(), SupportedLanguage::JavaScript).unwrap();

        assert!(symbols.is_empty());
    }

    #[test]
    fn files_within_the_parse_budget_still_yield_symbols() {
        let source = b"class Small { static values = [(1), (2), (3)]; }";

        let symbols = parse_source(source, SupportedLanguage::JavaScript).unwrap();

        assert!(symbols.iter().any(|symbol| symbol.name == "Small"));
    }

    #[test]
    fn a_skipped_file_does_not_affect_the_next_one() {
        let dense = format!("class Dense {{ values = [{}]; }}", "(1), ".repeat(800_000));
        let skipped = parse_source(dense.as_bytes(), SupportedLanguage::JavaScript).unwrap();
        assert!(skipped.is_empty());

        let symbols = parse_source(b"class Next { run() {} }", SupportedLanguage::JavaScript);

        let names = symbols.unwrap().into_iter().map(|symbol| symbol.name);
        assert_eq!(names.collect::<Vec<_>>(), ["Next", "run"]);
    }

    #[test]
    fn deeply_nested_sources_do_not_exhaust_the_stack() {
        let nested = format!(
            "class Deep {{ value = {}1{}; }} class After {{}}",
            "(".repeat(20_000),
            ")".repeat(20_000)
        );

        let symbols = parse_source(nested.as_bytes(), SupportedLanguage::JavaScript).unwrap();

        assert!(symbols.iter().any(|symbol| symbol.name == "After"));
    }

    #[test]
    fn nested_and_repeated_namespaces_qualify_their_own_declarations() {
        let qualified = |source: &str| {
            parse_source(source.as_bytes(), SupportedLanguage::CSharp)
                .unwrap()
                .into_iter()
                .map(|symbol| symbol.qualified_name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            qualified(
                "namespace A { namespace B { class C { class D {} } } class E {} }
                 namespace F { class G {} } class H {}"
            ),
            ["A", "A.B", "A.B.C", "A.B.C.D", "A.E", "F", "F.G", "H"]
        );
        assert_eq!(
            qualified("namespace A; class B {} namespace C; class D {}"),
            ["A", "A.B", "C", "C.D"]
        );
    }
}
