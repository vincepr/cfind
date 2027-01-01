//! The result of scanning one file.

use std::borrow::Cow;

use crate::Symbol;

/// One declaration. Its name is borrowed from the source where possible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration<'s> {
    /// Short name; the full dotted name for a namespace.
    pub name: Cow<'s, str>,
    pub kind: &'static str,
    /// One-based lines, both inclusive.
    pub start_line: u32,
    pub end_line: u32,
    /// Index of the namespace declaration this one is in.
    pub namespace: Option<u32>,
    /// Index of the nearest enclosing declaration that is not a namespace.
    pub parent: Option<u32>,
}

/// The declarations of one file in source order, so a `namespace` or `parent`
/// index always refers to an earlier element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outline<'s> {
    pub declarations: Vec<Declaration<'s>>,
}

impl<'s> Outline<'s> {
    /// Number of enclosing declarations that a qualified name can start with. Only broken or hostile
    /// files nest deeper, for which names would grow without bound.
    pub(crate) const MAX_ENCLOSING: usize = 512;

    pub(super) fn push(&mut self, declaration: Declaration<'s>) -> u32 {
        let index = self.declarations.len() as u32;
        self.declarations.push(declaration);
        index
    }

    /// Copies the names, for an outline that has to outlive the text it was read from.
    pub(super) fn into_owned(self) -> Outline<'static> {
        let own = |declaration: Declaration<'s>| Declaration {
            name: Cow::Owned(declaration.name.into_owned()),
            ..declaration
        };
        Outline {
            declarations: self.declarations.into_iter().map(own).collect(),
        }
    }

    pub fn namespace(&self, declaration: &Declaration<'s>) -> Option<&str> {
        let index = declaration.namespace?;
        Some(&self.declarations.get(index as usize)?.name)
    }

    pub fn parent(&self, declaration: &Declaration<'s>) -> Option<&str> {
        let index = declaration.parent?;
        Some(&self.declarations.get(index as usize)?.name)
    }

    /// Appends the namespace, the enclosing declarations and the name to `output`.
    pub fn write_qualified_name(
        &self,
        declaration: &Declaration<'s>,
        separator: &str,
        output: &mut String,
    ) {
        if declaration.kind != "namespace"
            && let Some(namespace) = self.namespace(declaration)
        {
            output.push_str(namespace);
            output.push_str(separator);
        }
        let mut enclosing = Vec::new();
        let mut next = declaration.parent;
        while let Some(parent) = next.and_then(|index| self.declarations.get(index as usize))
            && enclosing.len() < Self::MAX_ENCLOSING
        {
            enclosing.push(parent.name.as_ref());
            next = parent.parent;
        }
        for name in enclosing.iter().rev() {
            output.push_str(name);
            output.push_str(separator);
        }
        output.push_str(&declaration.name);
    }

    pub fn to_symbols(&self, separator: &str) -> Vec<Symbol> {
        self.declarations
            .iter()
            .map(|declaration| {
                let mut qualified_name = String::new();
                self.write_qualified_name(declaration, separator, &mut qualified_name);
                let is_namespace = declaration.kind == "namespace";
                let owner = |name: Option<&str>| name.filter(|_| !is_namespace).map(str::to_owned);
                Symbol {
                    name: declaration.name.clone().into_owned(),
                    qualified_name,
                    kind: declaration.kind.to_owned(),
                    namespace: owner(self.namespace(declaration)),
                    parent: owner(self.parent(declaration)),
                    start_line: declaration.start_line as usize,
                    end_line: declaration.end_line as usize,
                }
            })
            .collect()
    }
}

/// Source text as UTF-8. Legacy encodings keep their line structure and their
/// ASCII names; UTF-16 files with a byte order mark are converted.
pub fn decode(source: &[u8]) -> Cow<'_, str> {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let (pairs, _) = source[2..].as_chunks::<2>();
        let units = pairs.iter().map(|pair| unit(*pair));
        Cow::Owned(
            char::decode_utf16(units)
                .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
        )
    };
    match source {
        [0xFF, 0xFE, ..] => utf16(u16::from_le_bytes),
        [0xFE, 0xFF, ..] => utf16(u16::from_be_bytes),
        // The check alone is much faster than the lossy conversion, and nearly always enough.
        _ => match std::str::from_utf8(source) {
            Ok(text) => Cow::Borrowed(text),
            Err(_) => String::from_utf8_lossy(source),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf_16_and_broken_utf_8_are_converted() {
        let text = "class Gr\u{f6}\u{df}e\n\u{1f600}";
        let units = text.encode_utf16().collect::<Vec<_>>();
        let encode = |mark: [u8; 2], bytes: fn(u16) -> [u8; 2]| {
            let units = units.iter().flat_map(|unit| bytes(*unit));
            mark.into_iter().chain(units).collect::<Vec<_>>()
        };
        let mut little = encode([0xFF, 0xFE], u16::to_le_bytes);
        assert_eq!(decode(&little), text);
        assert_eq!(decode(&encode([0xFE, 0xFF], u16::to_be_bytes)), text);
        // Half a character at the end.
        little.push(b'a');
        assert_eq!(decode(&little), text);

        assert!(matches!(decode(text.as_bytes()), Cow::Borrowed(same) if same == text));
        assert_eq!(decode(b"class A\xE9\nclass B"), "class A\u{fffd}\nclass B");
    }
}
