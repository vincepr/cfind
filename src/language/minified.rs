//! Recognizes minified JavaScript, such as vendored libraries and bundles. It is slow to parse, and
//! its shortened names are of no use in a search.

use crate::config::SupportedLanguage;

/// Lines longer than this are not written by hand.
const LONG_LINE: usize = 500;

/// A file with this many usual lines is indexed even if it also has long ones, such as embedded
/// images.
const ENOUGH_USUAL_LINES: usize = 20;

/// Minified code has next to no spaces, unlike generated declarations with one on each line.
const MAX_SPACES_PERCENT: usize = 10;

/// Smaller files can be a few long lines of readable code.
const MIN_SIZE: usize = 5_000;

fn can_be_minified(language: SupportedLanguage) -> bool {
    matches!(
        language,
        SupportedLanguage::JavaScript | SupportedLanguage::TypeScript
    )
}

/// Whether the file is named like the minified version of another one.
pub fn has_minified_name(path: &str, language: SupportedLanguage) -> bool {
    can_be_minified(language)
        && path
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with(".min"))
}

/// Whether most of the source is in dense lines that are too long for a person, with hardly any
/// others.
pub fn is_minified(source: &str, language: SupportedLanguage) -> bool {
    if !can_be_minified(language) || source.len() < MIN_SIZE {
        return false;
    }
    let (mut in_long_lines, mut spaces, mut usual_lines) = (0, 0, 0);
    for line in source.split(['\n', '\r']) {
        if line.len() > LONG_LINE {
            in_long_lines += line.len();
            spaces += line.bytes().filter(|byte| *byte == b' ').count();
            continue;
        }
        let line = line.trim_start();
        let is_comment = ["//", "/*", "*"]
            .iter()
            .any(|start| line.starts_with(start));
        if !line.is_empty() && !is_comment {
            usual_lines += 1;
            if usual_lines == ENOUGH_USUAL_LINES {
                return false;
            }
        }
    }
    in_long_lines > source.len() / 2 && spaces * 100 < in_long_lines * MAX_SPACES_PERCENT
}

#[cfg(test)]
mod tests {
    use super::*;

    const JAVASCRIPT: SupportedLanguage = SupportedLanguage::JavaScript;

    #[test]
    fn minified_files_are_known_by_their_name() {
        assert!(has_minified_name("wwwroot/lib/jquery.min.js", JAVASCRIPT));
        assert!(has_minified_name(
            "player.min.ts",
            SupportedLanguage::TypeScript
        ));
        for path in [
            "src/app.js",
            "src/min.js",
            "src.min.old/app.js",
            "src/validators.min.spec.js",
        ] {
            assert!(!has_minified_name(path, JAVASCRIPT), "{path}");
        }
        assert!(!has_minified_name("Sum.min.cs", SupportedLanguage::CSharp));
    }

    #[test]
    fn minified_files_are_known_by_their_lines() {
        let code = "function a(b){return b+1}".repeat(400);
        assert!(is_minified(&code, JAVASCRIPT));
        let with_license = format!("/*!\n{}*/\n{code}\n", " * License\n".repeat(200));
        assert!(is_minified(&with_license, JAVASCRIPT));

        assert!(!is_minified(&code, SupportedLanguage::CSharp));
        assert!(!is_minified(&code[..4_000], JAVASCRIPT));
        let readable = "function add(left, right) {\n    return left + right;\n}\n".repeat(400);
        assert!(!is_minified(&readable, JAVASCRIPT));
    }

    #[test]
    fn code_with_an_embedded_blob_is_not_minified() {
        let code = "function add(left, right) {\n    return left + right;\n}\n".repeat(7);
        let image = "A".repeat(300_000);
        let source = format!("const image = \"{image}\";\n{code}");
        assert!(!is_minified(&source, JAVASCRIPT));
    }

    #[test]
    fn readable_declarations_on_long_lines_are_not_minified() {
        // Like the types that GraphQL clients generate for their queries.
        let fields = (0..40).map(|number| format!("field{number}?: string | null, "));
        let fields = fields.collect::<String>();
        let types = (0..15).map(|number| format!("export type Query{number} = {{ {fields}}};\n"));
        assert!(!is_minified(
            &types.collect::<String>(),
            SupportedLanguage::TypeScript
        ));
    }

    #[test]
    fn every_kind_of_line_break_ends_a_line() {
        let readable = "function add(left, right) {\n    return left + right;\n}\n".repeat(400);
        for line_break in ["\r\n", "\r"] {
            assert!(!is_minified(
                &readable.replace('\n', line_break),
                JAVASCRIPT
            ));
        }
    }
}
