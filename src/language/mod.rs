mod csharp;
mod javascript;
mod rust;
mod typescript;

use std::{cell::Cell, fs, path::Path, rc::Rc};

use anyhow::{Context, Result};
use tree_sitter::{Language, Node, ParseOptions, ParseState, Parser, Point, Tree};

use crate::{Symbol, config::SupportedLanguage};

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
    fn grammar(&self, path: Option<&Path>) -> Language;
    fn definition<'tree>(&self, node: Node<'tree>) -> Option<Definition<'tree>>;

    fn qualification_separator(&self) -> &'static str {
        "."
    }

    fn namespace_after(
        &self,
        _node: Node<'_>,
        _source: &[u8],
        _current: Option<&str>,
    ) -> Option<String> {
        None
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
    let extension = extension.to_ascii_lowercase();
    SupportedLanguage::ALL.into_iter().find(|language| {
        adapter(*language)
            .extensions()
            .contains(&extension.as_str())
    })
}

pub(crate) fn language_name(language: SupportedLanguage) -> &'static str {
    adapter(language).name()
}

pub fn parse_file(path: &Path, language: SupportedLanguage) -> Result<Vec<Symbol>> {
    let source = fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    parse_source_with_adapter(&source, language, Some(path)).with_context(|| {
        format!(
            "could not parse {} as {}",
            path.display(),
            language.as_str()
        )
    })
}

pub fn parse_source(source: &[u8], language: SupportedLanguage) -> Result<Vec<Symbol>> {
    parse_source_with_adapter(source, language, None)
}

fn parse_source_with_adapter(
    source: &[u8],
    language: SupportedLanguage,
    path: Option<&Path>,
) -> Result<Vec<Symbol>> {
    let adapter = adapter(language);
    let mut parser = Parser::new();
    parser.set_language(&adapter.grammar(path))?;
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
    let Some(tree) = tree else {
        if steps.get() > MAX_PARSE_STEPS {
            eprintln!(
                "warning: skipping {} after {MAX_PARSE_STEPS} parse steps",
                path.map_or("<source>".into(), |path| path.display().to_string())
            );
            return Ok(Vec::new());
        }
        anyhow::bail!("Tree-sitter did not produce a syntax tree");
    };
    Ok(collect_symbols(&tree, source, adapter))
}

/// A node on the path from the root to the node being visited.
struct OpenNode {
    /// Namespace inside this node, including the one it declares itself.
    inner_namespace: Option<Rc<str>>,
    /// Namespace of the next child: `inner_namespace` until a child changes it
    /// through `LanguageAdapter::namespace_after`.
    next_child_namespace: Option<Rc<str>>,
    is_enclosing_definition: bool,
}

/// Visits the tree in source order. Syntax trees can be as deep as the source is
/// long (`a + b + c + ...` nests once per operator), so the path to the current
/// node is kept on the heap instead of recursing on the thread's stack.
fn collect_symbols(tree: &Tree, source: &[u8], adapter: &dyn LanguageAdapter) -> Vec<Symbol> {
    let mut symbols = Vec::new();
    let mut enclosing_definitions = Vec::new();
    let mut open_nodes: Vec<OpenNode> = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let namespace = open_nodes
            .last()
            .and_then(|parent| parent.next_child_namespace.clone());
        open_nodes.push(open_node(
            cursor.node(),
            source,
            adapter,
            &mut enclosing_definitions,
            namespace,
            &mut symbols,
        ));
        if cursor.goto_first_child() {
            continue;
        }

        loop {
            if open_nodes
                .pop()
                .is_some_and(|node| node.is_enclosing_definition)
            {
                enclosing_definitions.pop();
            }
            let Some(parent) = open_nodes.last_mut() else {
                return symbols;
            };
            if let Some(namespace) =
                adapter.namespace_after(cursor.node(), source, parent.inner_namespace.as_deref())
            {
                parent.next_child_namespace = Some(namespace.into());
            }
            if cursor.goto_next_sibling() {
                break;
            }
            cursor.goto_parent();
        }
    }
}

/// Records the symbol `node` defines, if any, and the context for its children.
/// When `is_enclosing_definition` is set, the definition's name was pushed onto
/// `enclosing_definitions` and the caller must pop it after the last child.
fn open_node(
    node: Node<'_>,
    source: &[u8],
    adapter: &dyn LanguageAdapter,
    enclosing_definitions: &mut Vec<String>,
    namespace: Option<Rc<str>>,
    symbols: &mut Vec<Symbol>,
) -> OpenNode {
    let definition = adapter.definition(node).and_then(|definition| {
        let name = definition.name.utf8_text(source).ok()?.trim().to_owned();
        (!name.is_empty()).then_some((definition.kind, name))
    });

    let mut inner_namespace = namespace.clone();
    let mut is_enclosing_definition = false;
    if let Some((kind, name)) = definition {
        let namespace = namespace.as_deref();
        let start = node.start_position();
        let end = node.end_position();
        let is_namespace = kind == "namespace";
        let indexed_name = if is_namespace {
            qualify_namespace(namespace, &name)
        } else {
            name.clone()
        };
        let qualified_name = if is_namespace {
            indexed_name.clone()
        } else {
            let mut components = Vec::with_capacity(enclosing_definitions.len() + 2);
            if let Some(namespace) = namespace {
                components.push(namespace);
            }
            components.extend(enclosing_definitions.iter().map(String::as_str));
            components.push(&name);
            components.join(adapter.qualification_separator())
        };
        symbols.push(Symbol {
            name: indexed_name.clone(),
            qualified_name,
            kind: kind.to_owned(),
            namespace: if is_namespace {
                None
            } else {
                namespace.map(str::to_owned)
            },
            start_line: start.row + 1,
            start_column: start.column + 1,
            end_line: end.row + 1,
            end_column: end.column + 1,
            parent: if is_namespace {
                None
            } else {
                enclosing_definitions.last().cloned()
            },
        });
        if is_namespace {
            inner_namespace = Some(indexed_name.into());
        } else {
            enclosing_definitions.push(name);
            is_enclosing_definition = true;
        }
    }

    OpenNode {
        next_child_namespace: inner_namespace.clone(),
        inner_namespace,
        is_enclosing_definition,
    }
}

pub(super) fn qualify_namespace(parent: Option<&str>, name: &str) -> String {
    match parent {
        Some(parent) if name == parent || name.starts_with(&format!("{parent}.")) => {
            name.to_owned()
        }
        Some(parent) => format!("{parent}.{name}"),
        None => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_dense_files_are_skipped_instead_of_exhausting_memory() {
        let elements = (0..800_000)
            .map(|value| (value % 256).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let dense = format!("class ImageData {{ public static byte[] Bytes = [{elements}]; }}");

        let symbols = parse_source(dense.as_bytes(), SupportedLanguage::CSharp).unwrap();

        assert!(symbols.is_empty());
    }

    #[test]
    fn files_within_the_parse_budget_still_yield_symbols() {
        let source = b"class Small { public static byte[] Bytes = [1, 2, 3]; }";

        let symbols = parse_source(source, SupportedLanguage::CSharp).unwrap();

        assert!(symbols.iter().any(|symbol| symbol.name == "Small"));
    }
}
