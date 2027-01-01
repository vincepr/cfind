//! The scanner must cope with any input: it never panics, and takes time that is
//! proportional to the size of the file.

use std::time::{Duration, Instant};

use super::scan;
use crate::language::decode;

const FIXTURES: [&str; 5] = [
    include_str!("../../../tests/fixtures/csharp/bodies.cs"),
    include_str!("../../../tests/fixtures/csharp/literals.cs"),
    include_str!("../../../tests/fixtures/csharp/members.cs"),
    include_str!("../../../tests/fixtures/csharp/preprocessor.cs"),
    include_str!("../../../tests/fixtures/csharp/unicode.cs"),
];

/// Scans `source` and checks what index and search rely on.
fn check(source: &[u8]) {
    let text = decode(source);
    let lines = text.split('\n').count() as u32;
    for (index, found) in scan(&text).declarations.iter().enumerate() {
        let is_earlier = |other: Option<u32>| other.is_none_or(|other| (other as usize) < index);
        assert!(!found.name.is_empty(), "{found:?}");
        assert!(
            1 <= found.start_line && found.start_line <= found.end_line,
            "{found:?}"
        );
        assert!(found.end_line <= lines, "{found:?}");
        assert!(
            is_earlier(found.parent) && is_earlier(found.namespace),
            "{found:?}"
        );
    }
}

/// A small deterministic generator (xorshift).
pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }
}

#[test]
fn truncated_files_are_accepted() {
    for source in FIXTURES {
        for end in 0..source.len() {
            check(&source.as_bytes()[..end]);
            check(&source.as_bytes()[end..]);
        }
    }
}

/// Set `CFIND_FUZZ_ROUNDS` to run longer, for example with `--release`.
#[test]
fn damaged_files_are_accepted() {
    let rounds = std::env::var("CFIND_FUZZ_ROUNDS").ok();
    let rounds = rounds.map_or(2_000, |rounds| rounds.parse().unwrap());
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    for round in 0..rounds {
        let mut bytes = FIXTURES[round % FIXTURES.len()].as_bytes().to_vec();
        for _ in 0..1 + random.below(12) {
            if bytes.is_empty() {
                break;
            }
            let start = random.below(bytes.len());
            let end = (start + random.below(40)).min(bytes.len());
            match random.below(4) {
                0 => drop(bytes.drain(start..end)),
                1 => bytes[start] = random.below(256) as u8,
                2 => {
                    const MARKS: &[u8] = b"{}()[]<>\"'$@#/\\*=;:,.?\n!-";
                    bytes.insert(start, MARKS[random.below(MARKS.len())]);
                }
                _ => {
                    let copy = bytes[start..end].to_vec();
                    let target = random.below(bytes.len());
                    bytes.splice(target..target, copy);
                }
            }
        }
        check(&bytes);
    }
}

#[test]
fn random_bytes_are_accepted() {
    let mut random = Random(42);
    for length in 0..600 {
        let bytes: Vec<_> = (0..length).map(|_| random.below(256) as u8).collect();
        check(&bytes);
    }
}

/// Repeats fragments that backtracking, or recursion on nesting, could not finish.
#[test]
fn time_is_linear_and_nesting_is_unlimited() {
    const SIZE: usize = 100_000;
    let fragments = [
        "{",
        "}",
        "(",
        ")",
        "[",
        "<",
        ">",
        "/",
        "'",
        "\"",
        "$",
        "@",
        "@\"",
        "\"\"\"",
        "$\"{",
        "$\"{\"",
        "$$\"\"\"{{",
        "#",
        "#if\n",
        "#else\n",
        "#if\n#else\n",
        "#if\n{#else\n",
        "#endif\n",
        " #",
        "/*",
        "/* ",
        "//",
        "\\",
        "a",
        "a ",
        "a.",
        "a<",
        "a<b,",
        "=>",
        "x=>{",
        "=",
        "=(",
        ":",
        "?",
        ",",
        ";",
        "\n",
        " ",
        "[a]",
        "[a",
        "class A{",
        "class A<",
        "class A:",
        "class A(",
        "namespace A{",
        "namespace A;",
        "void F(){",
        "void F(",
        "int P{get;}=",
        "public ",
        "delegate*<",
        "union A(",
        "extension(",
        "if(",
        "1.",
        "\u{e9}",
        "\u{3000}",
        "\u{feff}",
        "\0",
    ];
    let start = Instant::now();
    for fragment in fragments {
        check(fragment.repeat(SIZE / fragment.len()).as_bytes());
    }
    let nested = "class A{".repeat(SIZE / 8);
    assert_eq!(scan(&nested).declarations.len(), SIZE / 8);
    // Takes a few seconds at most; quadratic time would take many minutes.
    assert!(start.elapsed() < Duration::from_secs(60));
}

fn names(source: &[u8]) -> Vec<String> {
    let text = decode(source);
    let names = scan(&text)
        .declarations
        .into_iter()
        .map(|found| found.name.into_owned());
    names.collect()
}

#[test]
fn any_encoding_is_accepted() {
    let source = "// \u{e9} \"\nclass A { string s = \"\u{fc}{\"; void B() { } }";
    let utf16 = source.encode_utf16().flat_map(u16::to_le_bytes);
    let with_marks = [
        [b"\xef\xbb\xbf", source.as_bytes()].concat(),
        [0xff, 0xfe].into_iter().chain(utf16).collect(),
        source.chars().map(|character| character as u8).collect(),
    ];
    for bytes in with_marks {
        assert_eq!(names(&bytes), ["A", "B"]);
    }
}

/// Generated files with inline data are too expensive for a syntax tree, which is
/// why Tree-sitter has a budget. The scanner needs none.
#[test]
fn files_with_millions_of_literals_are_read() {
    let source = format!(
        "class Data {{ byte[] bytes = [{}]; void After() {{ }} }}",
        "1, ".repeat(800_000)
    );
    assert_eq!(names(source.as_bytes()), ["Data", "After"]);
}
