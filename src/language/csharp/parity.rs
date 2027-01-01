//! Compares the scanner with Tree-sitter, which cfind uses for the other languages
//! and used for C# before. Tree-sitter's C# grammar is only a dependency of these
//! tests.
//!
//! Every field of every symbol must be equal, in the same order. Where Tree-sitter
//! is wrong, a test states both answers and the reason; no comparison is relaxed.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    time::Instant,
};

use rayon::prelude::*;
use tree_sitter::{Language, Node};
use walkdir::WalkDir;

use super::{CSharpAdapter, robustness::Random, scan};
use crate::language::{Definition, Outline, Symbol, TreeAdapter, decode, parse};

impl TreeAdapter for CSharpAdapter {
    fn grammar(&self, _path: Option<&Path>) -> Language {
        tree_sitter_c_sharp::LANGUAGE.into()
    }

    fn definition<'tree>(&self, node: Node<'tree>) -> Option<Definition<'tree>> {
        let kind = match node.kind() {
            "namespace_declaration" | "file_scoped_namespace_declaration" => "namespace",
            "class_declaration" | "record_declaration" | "struct_declaration" => "class",
            "interface_declaration" => "interface",
            "enum_declaration" => "enum",
            "delegate_declaration" => "delegate",
            "method_declaration" => "method",
            "constructor_declaration" => "constructor",
            "property_declaration" => "property",
            _ => return None,
        };
        Definition::named(node, kind)
    }

    fn applies_to_following_siblings(&self, node: Node<'_>) -> bool {
        node.kind() == "file_scoped_namespace_declaration"
    }
}

/// One line per symbol with everything that is stored: lines, kind, name, qualified
/// name, and the namespace and parent it has.
fn rows(outline: &Outline<'_>) -> Vec<String> {
    let scope = |label, name: Option<&str>| match name {
        Some(name) => format!(" {label} {name}"),
        None => String::new(),
    };
    let rows = outline.to_symbols(".").into_iter().map(|symbol| {
        format!(
            "{}-{} {} {} = {}{}{}",
            symbol.start_line,
            symbol.end_line,
            symbol.kind,
            symbol.name,
            symbol.qualified_name,
            scope("namespace", symbol.namespace.as_deref()),
            scope("parent", symbol.parent.as_deref()),
        )
    });
    rows.collect()
}

fn tree_sitter(source: &str) -> Vec<String> {
    rows(&parse(source, &CSharpAdapter, None).unwrap())
}

#[track_caller]
fn assert_parity(source: &str) {
    let (expected, found) = (tree_sitter(source), rows(&scan(source)));
    for (expected, found) in expected.iter().zip(&found) {
        assert_eq!(found, expected, "scanner (left) and Tree-sitter (right)");
    }
    assert_eq!(found.len(), expected.len(), "{found:#?} {expected:#?}");
}

macro_rules! fixtures {
    ($($name:ident)*) => {
        $(#[test]
        fn $name() {
            let source = include_str!(concat!(
                "../../../tests/fixtures/csharp/",
                stringify!($name),
                ".cs"
            ));
            // The fixture must be one that Tree-sitter understands.
            assert!(!has_errors(source));
            assert!(rows(&scan(source)).len() > 3);
            assert_parity(source);
            // Git may already have converted the line endings of the fixture.
            assert_parity(&source.replace('\r', "").replace('\n', "\r\n"));
        })*
    };
}

fixtures! {
    bodies contextual_keywords generated interop legacy literals members namespaces
    preprocessor top_level types unicode unit_tests web_api
}

fn has_errors(source: &str) -> bool {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&CSharpAdapter.grammar(None)).unwrap();
    parser.parse(source, None).unwrap().root_node().has_error()
}

/// Puts declarations together at random, so that each follows and contains others.
#[test]
fn recombined_declarations() {
    const MEMBERS: &[&str] = &[
        "public int Total { get; private set; } = new List<int> { 1 }.Count;",
        "[Obsolete(\"no } here\")]\npublic required string Name { get; init; }",
        "internal static int Sum => items.Sum(x => { return x; });",
        "public int this[int index] { get => data[index]; set { data[index] = value; } }",
        "private readonly Dictionary<string, (int Id, string? Name)> cache = new() { [\"a\"] = (1, null) };",
        "private static Func<int, int> twice = x => { return x * 2; }, same = x => x;",
        "public event EventHandler? Changed;",
        "event Action ISource.Done { add { } remove { } }",
        "public static Item operator +(Item a, Item b) => a;",
        "public static implicit operator int(Item item) { return 1; }",
        "static Item() { }",
        "public Item(int a, string b = \"{\") : this() => this.a = a;",
        "~Item() { Dispose(false); }",
        "public async Task<List<T>> Load<T>(CancellationToken token = default) where T : class, new()\n{\n\
         await foreach (var x in y) { if (x is { A: > 1 }) { continue; } }\n}",
        "void IDisposable.Dispose() => Close();",
        "public abstract void Run();",
        "[DllImport(\"k\")] static extern unsafe int* Call(byte* p, params int[] rest);",
        "public (int, string[]) Pair(int[,] a, int?[] b) => (1, [\"}\"]);",
        "string Text() { return $\"{(a ? $\"{{{b}}}\" : \"}\")}\" + @\"\\\" + '\"' + '{'; }",
        "string Raw = \"\"\"\n  class No { }\n  \"\"\";",
        "string Json => $$\"\"\"{ \"a\": {{new { X = 1 }}} }\"\"\";",
        "bool Less() => a < b || F<A, B>(c) || d > (e);",
        "int Pick(object o) => o switch { A { B: 1 } => 1, not null => 2, _ => throw new E() };",
        "void Locals() { int Inner(int x) { return x; } var q = from a in b where a.C select new { a }; }",
        "public enum Color : byte { Red = 1, Green, }",
        "public delegate TOut Map<in TIn, out TOut>(TIn value) where TIn : struct;",
        "public record Point(int X, int Y = 1) : Base(X), IPoint;",
        "public readonly record struct Money(decimal Amount) { public bool IsZero => Amount == 0; }",
        "private sealed class Empty;",
        "interface IShape { static abstract int Count { get; } double Area() => 0; }",
        "// class Comment { \"",
        "/* struct Comment { ' */",
        "#region class Region {\n#endregion",
        "#if DEBUG\npublic void Trace() { }\n#else\npublic void Trace(int x) { }\n#endif",
        "#pragma warning disable CS0618 // it's",
    ];
    let mut random = Random(7);
    for round in 0..150 {
        let mut source = String::from("using System;\n");
        let mut depth = random.below(2);
        source.push_str(["namespace App.Core;\n", "namespace App.Core\n{\n"][depth]);
        source.push_str("public partial class Item : Base<int>, IItem\n{\n");
        for _ in 0..12 {
            source.push_str(MEMBERS[random.below(MEMBERS.len())]);
            source.push('\n');
            if random.below(5) == 0 {
                source.push_str("internal static partial class Item<T> where T : notnull\n{\n");
                depth += 1;
            }
        }
        source.push_str(&"}\n".repeat(depth + 1));
        assert!(!has_errors(&source), "round {round}:\n{source}");
        let (expected, found) = (tree_sitter(&source), rows(&scan(&source)));
        assert_eq!(found, expected, "round {round}:\n{source}");
    }
}

/// Tree-sitter reports errors in these valid files, but recovers all symbols.
#[test]
fn constructs_that_tree_sitter_recovers_from() {
    for source in [
        "partial class Order : IMessage\n#if NET\n , IBufferMessage\n#endif\n{\n void Write() { }\n}",
        "class C\n{\n async Task Async() { await async(); }\n void After() { }\n}",
        "class C\n{\n public\n#if NET\n static\n#endif\n void F() { }\n void After() { }\n}",
        "class C\n{\n void F(int a\n#if NET\n , int b\n#endif\n ) { }\n void After() { }\n}",
        "struct S\n{\n void operator +=(int x) { }\n static S operator checked +(S a, S b) => a;\n int P => 1;\n}",
        "interface I<T> where T : allows ref struct\n{\n int P { get => field; set; }\n}",
    ] {
        assert!(has_errors(source), "no longer an error, move it: {source}");
        assert_parity(source);
    }
}

/// Requires both answers to be exactly the given ones.
#[track_caller]
fn assert_difference(source: &str, tree: &[&str], scanner: &[&str]) {
    assert_eq!(tree_sitter(source), tree, "Tree-sitter");
    assert_eq!(rows(&scan(source)), scanner, "scanner");
}

// Where the scanner is right and Tree-sitter is wrong.

/// C# 14 extension blocks. The grammar does not know them, takes `extension` for a
/// constructor, and misses members. The members belong to the class, which is also
/// how they are called without the extension syntax.
#[test]
fn difference_extension_blocks() {
    assert_difference(
        "static class Text\n{\n    extension(string text)\n    {\n        \
         public int Words => 1;\n        public string Cut(int length) => text;\n    }\n}",
        &[
            "1-8 class Text = Text",
            "3-7 constructor extension = Text.extension parent Text",
        ],
        &[
            "1-8 class Text = Text",
            "5-5 property Words = Text.Words parent Text",
            "6-6 method Cut = Text.Cut parent Text",
        ],
    );
}

/// C# 15 unions. The grammar takes the declaration for a method and its body for a
/// block of statements. cfind stores all value and reference types as `class`.
#[test]
fn difference_unions() {
    assert_difference(
        "public union Pet(Cat, Dog)\n{\n    public string Name() => \"\";\n}",
        &[],
        &[
            "1-4 class Pet = Pet",
            "3-3 method Name = Pet.Name parent Pet",
        ],
    );
}

/// C# 15 closed hierarchies: the grammar loses a type with an unknown modifier.
#[test]
fn difference_new_modifiers() {
    assert_difference(
        "public closed class Shape { }\npublic closed record Circle(int Radius) : Shape;",
        &[],
        &["1-1 class Shape = Shape", "2-2 class Circle = Circle"],
    );
}

/// The grammar wants `partial` directly before `struct` but not after `ref`, and
/// then takes `struct` for the name of a method.
#[test]
fn difference_ref_partial_struct() {
    assert_difference(
        "namespace App\n{\n    internal ref partial struct Builder\n    {\n        \
         void Add(int value) { }\n    }\n}",
        &[
            "1-6 namespace App = App",
            "3-5 method struct = App.struct namespace App",
        ],
        &[
            "1-7 namespace App = App",
            "3-6 class Builder = App.Builder namespace App",
            "5-5 method Add = App.Builder.Add namespace App parent Builder",
        ],
    );
}

/// Two conditions that open the same block. Only one of them is ever compiled, but
/// the grammar sees both, misses a closing brace, and loses the whole class.
#[test]
fn difference_alternative_openings_of_a_block() {
    assert_difference(
        "class C\n{\n    void F()\n    {\n#if NET\n        if (x) {\n#else\n        \
         if (y) {\n#endif\n        }\n    }\n    void G() { }\n}",
        &[],
        &[
            "1-13 class C = C",
            "3-11 method F = C.F parent C",
            "12-12 method G = C.G parent C",
        ],
    );
}

/// Alternative names of one namespace are joined as if one contained the other.
#[test]
fn difference_alternative_namespaces() {
    assert_difference(
        "#if NET\nnamespace One.New\n#else\nnamespace One.Old\n#endif\n{\n    class A { }\n}",
        &[
            "2-2 namespace One.New = One.New",
            "4-8 namespace One.New.One.Old = One.New.One.Old",
            "7-7 class A = One.New.One.Old.A namespace One.New.One.Old",
        ],
        &[
            "2-8 namespace One.New = One.New",
            "7-7 class A = One.New.A namespace One.New",
        ],
    );
}

/// The same for `namespace A;`, where the class is even left without a namespace.
#[test]
fn difference_alternative_file_scoped_namespaces() {
    assert_difference(
        "#if NET\nnamespace One.New;\n#else\nnamespace One.Old;\n#endif\nclass A { }",
        &[
            "2-2 namespace One.New = One.New",
            "4-4 namespace One.New.One.Old = One.New.One.Old",
            "6-6 class A = A",
        ],
        &[
            "2-2 namespace One.New = One.New",
            "4-4 namespace One.Old = One.Old",
            "6-6 class A = One.Old.A namespace One.Old",
        ],
    );
}

// Where Tree-sitter finds more: known limits of the scanner.

/// Of two alternative headers with one body, the scanner only keeps the first,
/// so a name that only the second one has is not found.
/// Reading both would need two states of everything that follows.
#[test]
fn limit_alternative_headers() {
    assert_difference(
        "class C\n{\n#if NET\n    int Read(Memory<byte> to)\n#else\n    int ReadOld(byte[] to)\n\
         #endif\n    {\n        return 1;\n    }\n}",
        &[
            "1-11 class C = C",
            "4-4 method Read = C.Read parent C",
            "6-10 method ReadOld = C.ReadOld parent C",
        ],
        &["1-11 class C = C", "4-10 method Read = C.Read parent C"],
    );
}

/// An unfinished parameter list: Tree-sitter repairs it, while the scanner reads on
/// to the end of the type and misses the members in between.
#[test]
fn limit_unclosed_parameter_lists() {
    assert_difference(
        "class C\n{\n    void A( { }\n    void B() { }\n}\nclass D { }",
        &[
            "1-5 class C = C",
            "3-3 property A = C.A parent C",
            "4-4 method B = C.B parent C",
            "6-6 class D = D",
        ],
        &[
            "1-5 class C = C",
            "3-5 method A = C.A parent C",
            "6-6 class D = D",
        ],
    );
}

/// An unclosed block: both are wrong from there on, in different ways.
#[test]
fn limit_unclosed_blocks() {
    assert_difference(
        "class C\n{\n    void A()\n    {\n        if (x) {\n    }\n    void B() { }\n}\nclass D { }",
        &["3-8 method A = A", "9-9 class D = D"],
        &[
            "1-2 class C = C",
            "3-8 method A = C.A parent C",
            "9-9 class D = C.D parent C",
        ],
    );
}

/// A constructor is recognized by the name of its type. Another name does not
/// compile, but occurs in code that is excluded from the build.
#[test]
fn limit_constructors_with_another_name() {
    assert_difference(
        "class A\n{\n    public B(int a) { }\n}",
        &["1-4 class A = A", "3-3 constructor B = A.B parent A"],
        &["1-4 class A = A"],
    );
}

/// Project templates are not C# until their placeholders are replaced.
#[test]
fn limit_template_placeholders() {
    assert_difference(
        "public class $name$ { }",
        &["1-1 class name = name"],
        &["1-1 class $name = $name"],
    );
}

/// What the comparison of one file counted, by cause, with an example for each.
#[derive(Default)]
struct Report {
    totals: BTreeMap<String, u64>,
    examples: BTreeMap<String, Vec<String>>,
}

impl Report {
    fn count(&mut self, cause: impl Into<String>, number: u64) {
        *self.totals.entry(cause.into()).or_default() += number;
    }

    /// Counts one symbol. Only the first example of a file is kept for each cause.
    fn example(&mut self, cause: String, example: String) {
        self.count(cause.clone(), 1);
        self.examples.entry(cause).or_insert_with(|| vec![example]);
    }

    fn merge(mut self, other: Self) -> Self {
        for (cause, number) in other.totals {
            self.count(cause, number);
        }
        for (cause, examples) in other.examples {
            let kept = self.examples.entry(cause).or_default();
            kept.extend(examples);
            kept.truncate(5);
        }
        self
    }
}

fn compare_file(path: &Path) -> Report {
    let mut report = Report::default();
    let Ok(bytes) = std::fs::read(path) else {
        return report;
    };
    let source = decode(&bytes);
    let start = Instant::now();
    let found = scan(&source);
    report.count(
        "CPU time of the scanner, in us",
        start.elapsed().as_micros() as u64,
    );
    let start = Instant::now();
    let expected = parse(&source, &CSharpAdapter, None);
    report.count(
        "CPU time of Tree-sitter, in us",
        start.elapsed().as_micros() as u64,
    );

    report.count("files", 1);
    report.count("bytes", bytes.len() as u64);
    let found = found.to_symbols(".");
    let Ok(expected) = expected else {
        let example = format!("{}: {} symbols", path.display(), found.len());
        report.example("files that Tree-sitter gives up on".into(), example);
        return report;
    };
    let expected = expected.to_symbols(".");
    report.count("symbols of Tree-sitter", expected.len() as u64);
    report.count("symbols of the scanner", found.len() as u64);
    if expected == found {
        report.count("files that are equal", 1);
        return report;
    }

    let group = match has_errors(&source) {
        true => "with syntax errors",
        false => "without errors",
    };
    report.count(format!("{group}: files that differ"), 1);
    let header = |symbol: &Symbol| (symbol.start_line, symbol.kind.clone(), symbol.name.clone());
    let mut open: HashMap<_, Vec<&Symbol>> = HashMap::new();
    for symbol in &found {
        open.entry(header(symbol)).or_default().push(symbol);
    }
    let names: HashSet<_> = found.iter().map(|symbol| &symbol.name).collect();
    let mut add = |cause: &str, symbol: &Symbol| {
        let Symbol {
            start_line,
            kind,
            qualified_name,
            ..
        } = symbol;
        let example = format!("{}:{start_line} {kind} {qualified_name}", path.display());
        report.example(format!("{group}: symbols, {cause}"), example);
    };
    for symbol in &expected {
        let same = open.get_mut(&header(symbol)).and_then(Vec::pop);
        match same {
            Some(same) if same == symbol => {}
            Some(same) if same.qualified_name != symbol.qualified_name => {
                add("other namespace or parent", symbol);
            }
            Some(_) => add("other end line", symbol),
            None if KEYWORDS.contains(&symbol.name.as_str()) => {
                add("only Tree-sitter, a keyword as name", symbol);
            }
            None if names.contains(&symbol.name) => {
                add(
                    "only Tree-sitter, same name found elsewhere in the file",
                    symbol,
                );
            }
            None => add("only Tree-sitter", symbol),
        }
    }
    for symbol in open.values().flatten() {
        add("only scanner", symbol);
    }
    report
}

/// Reserved words, which cannot be names, that occur after an error.
const KEYWORDS: &[&str] = &[
    "base",
    "catch",
    "checked",
    "do",
    "else",
    "extension",
    "fixed",
    "for",
    "foreach",
    "if",
    "in",
    "lock",
    "new",
    "out",
    "ref",
    "return",
    "sizeof",
    "struct",
    "switch",
    "this",
    "throw",
    "try",
    "typeof",
    "using",
    "while",
];

/// Compares all C# files below a directory and prints totals for each cause:
///
/// `CFIND_PARITY_DIR=/path/to/code cargo test --release parity_of_directory -- --ignored --nocapture`
#[test]
#[ignore = "needs CFIND_PARITY_DIR"]
fn parity_of_directory() {
    let root = std::env::var_os("CFIND_PARITY_DIR").expect("CFIND_PARITY_DIR must be set");
    let files: Vec<_> = WalkDir::new(root)
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| {
            path.is_file() && path.extension().is_some_and(|extension| extension == "cs")
        })
        .collect();
    assert!(!files.is_empty(), "no C# files found");
    let report = files
        .par_iter()
        .map(|path| compare_file(path))
        .reduce(Report::default, Report::merge);
    for (cause, examples) in &report.examples {
        println!("\n{cause}, for example");
        for example in examples {
            println!("  {example}");
        }
    }
    println!("\nHere, \"with syntax errors\" means that Tree-sitter reports some in the file:\n");
    for (cause, number) in &report.totals {
        println!("{number:>12}  {cause}");
    }
}
