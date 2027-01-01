//! One file's symbols in the compact form the builder keeps in memory until it writes the index.
//! It uses the columns of the on-disk chunks, with the builder's own name and kind numbers.

use anyhow::{Result, bail, ensure};

use super::format::{
    BlobHead, CorruptIndex, Cursor, Decoded, LineColumns, LineTracker, NAMESPACE_KIND, NameSource,
    ScopeStep, Tag, put_block, put_varint, zigzag,
};
use crate::{Symbol, language::Outline};

#[derive(Default)]
pub(super) struct Record {
    pub rust_separator: bool,
    /// One per symbol.
    pub tags: Vec<Tag>,
    pub ids: Vec<u32>,
    pub extras: Vec<u8>,
    pub gaps: Vec<u8>,
    pub lengths: Vec<u8>,
    pub closes: Vec<u8>,
}

impl Record {
    pub(super) fn head(&self) -> Result<BlobHead> {
        let symbols = u32::try_from(self.tags.len())
            .ok()
            .filter(|symbols| *symbols < 1 << 31);
        let Some(symbols) = symbols else {
            bail!("a file has too many symbols");
        };
        Ok(BlobHead(symbols << 1 | u32::from(self.rust_separator)))
    }

    /// Equal records have equal bytes, which is how identical files are found.
    pub(super) fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(
            32 + 2 * self.tags.len()
                + 4 * self.ids.len()
                + self.extras.len()
                + self.gaps.len()
                + self.lengths.len()
                + self.closes.len(),
        );
        put_varint(&mut out, self.head()?.0.into());
        for tag in &self.tags {
            put_varint(&mut out, tag.slot() as u64);
        }
        put_varint(&mut out, self.ids.len() as u64);
        for id in &self.ids {
            put_varint(&mut out, (*id).into());
        }
        for column in [&self.extras, &self.gaps, &self.lengths, &self.closes] {
            put_block(&mut out, column);
        }
        Ok(out)
    }

    pub(super) fn head_of(bytes: &[u8]) -> Decoded<BlobHead> {
        Ok(BlobHead(Cursor::new(bytes).index()? as u32))
    }

    pub(super) fn from_bytes(bytes: &[u8]) -> Decoded<Self> {
        let mut input = Cursor::new(bytes);
        let head = BlobHead(input.index()? as u32);
        Ok(Self {
            rust_separator: head.rust_separator(),
            tags: (0..head.symbols())
                .map(|_| Tag::from_slot(input.index()?))
                .collect::<Decoded<_>>()?,
            ids: (0..input.index()?)
                .map(|_| Ok(input.index()? as u32))
                .collect::<Decoded<_>>()?,
            extras: input.block()?.to_vec(),
            gaps: input.block()?.to_vec(),
            lengths: input.block()?.to_vec(),
            closes: input.block()?.to_vec(),
        })
    }

    /// Calls `visit` with the name of every scope, possibly more than once.
    pub(super) fn for_each_scope_name(&self, mut visit: impl FnMut(u32)) -> Decoded<()> {
        const INVALID: CorruptIndex = CorruptIndex("inconsistent symbol record");
        let mut ids = self.ids.iter().copied();
        let mut extras = Cursor::new(&self.extras);
        let mut open = Vec::new();
        let mut previous = None;
        for tag in &self.tags {
            let up = match tag.scope {
                ScopeStep::Same => 0,
                ScopeStep::Enter => {
                    let name = previous.ok_or(INVALID)?;
                    visit(name);
                    open.push(name);
                    0
                }
                ScopeStep::Up1 => 1,
                ScopeStep::Up2 => 2,
                ScopeStep::UpMany => extras.index()?,
                ScopeStep::Explicit => {
                    open.clear();
                    let shape = extras.index()?;
                    for _ in 0..(shape >> 1) + (shape & 1) {
                        let name = ids.next().ok_or(INVALID)?;
                        visit(name);
                        open.push(name);
                    }
                    0
                }
            };
            open.truncate(open.len().checked_sub(up).ok_or(INVALID)?);
            previous = match tag.name {
                NameSource::Id => ids.next(),
                NameSource::Previous => previous,
                NameSource::Enclosing => open.last().copied(),
            };
        }
        Ok(())
    }

    /// Encodes what a scanner found. `intern` numbers names and `kind` numbers kinds.
    pub(super) fn from_outline(
        outline: &Outline<'_>,
        separator: &str,
        intern: impl FnMut(&str) -> Result<u32>,
        kind: impl FnMut(&str) -> Result<u8>,
    ) -> Result<Self> {
        let declarations = &outline.declarations;
        let lines = declarations
            .iter()
            .map(|declaration| (declaration.start_line, declaration.end_line))
            .collect::<Vec<_>>();
        let mut encoder = Encoder::new(&lines, intern, kind);
        encoder.record.rust_separator = separator == "::";
        // Open levels that stand for a declaration.
        let mut open: Vec<Option<u32>> = Vec::new();
        // How many declarations other than namespaces enclose each one.
        let mut depths: Vec<usize> = Vec::with_capacity(declarations.len());
        for (index, declaration) in declarations.iter().enumerate() {
            let parent = declaration.parent.map(|parent| parent as usize);
            let depth = parent.map_or(0, |parent| depths[parent] + 1);
            depths.push(depth);
            let scope = declaration.parent.or(declaration.namespace);
            // Entering the scope must give the qualified name of the declaration. That of a
            // namespace is its name, whatever its scope.
            let is_plain = declaration.kind == NAMESPACE_KIND
                || depth <= Outline::MAX_ENCLOSING
                    && parent.is_none_or(|parent| {
                        declarations[parent].namespace == declaration.namespace
                    });
            let level = match scope {
                None => Some(0),
                Some(_) => open
                    .iter()
                    .rposition(|level| *level == scope)
                    .map(|position| position + 1),
            };
            let step = match level {
                _ if is_plain && index > 0 && scope == Some(index as u32 - 1) => {
                    open.push(scope);
                    Step::Enter
                }
                Some(depth) if is_plain => {
                    let up = open.len() - depth;
                    open.truncate(depth);
                    Step::Up(up)
                }
                _ => {
                    // The scope has ended already, or is not what its names say.
                    let mut names = Vec::new();
                    let mut next = parent;
                    while let Some(parent) = next
                        && names.len() < Outline::MAX_ENCLOSING
                    {
                        names.push(&*declarations[parent].name);
                        next = declarations[parent].parent.map(|parent| parent as usize);
                    }
                    let namespace = outline.namespace(declaration);
                    names.extend(namespace);
                    names.reverse();
                    open.clear();
                    open.resize(names.len(), None);
                    Step::Explicit(names, namespace.is_some())
                }
            };
            encoder.add(&declaration.name, declaration.kind, step)?;
        }
        encoder.finish()
    }

    /// Encodes symbols given in source order.
    pub(super) fn from_symbols(
        symbols: &[Symbol],
        intern: impl FnMut(&str) -> Result<u32>,
        kind: impl FnMut(&str) -> Result<u8>,
    ) -> Result<Self> {
        let line = |line: usize| match u32::try_from(line) {
            Ok(line) => Ok(line),
            Err(_) => bail!("the file has too many lines"),
        };
        let lines = symbols
            .iter()
            .map(|symbol| Ok((line(symbol.start_line)?, line(symbol.end_line)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut encoder = Encoder::new(&lines, intern, kind);
        let mut separator = None;
        let mut open: Vec<Level> = Vec::new();
        for (index, symbol) in symbols.iter().enumerate() {
            let scope = Scope::of(symbol, &mut separator)?;
            let previous = index.checked_sub(1).map(Level::Symbol);
            let step = if previous.is_some_and(|level| level.encloses(symbols, symbol, &scope)) {
                open.extend(previous);
                Step::Enter
            } else if let Some(depth) = (0..=open.len()).rev().find(|depth| {
                match depth.checked_sub(1).map(|top| open[top]) {
                    Some(level) => level.encloses(symbols, symbol, &scope),
                    None => scope.text.is_none(),
                }
            }) {
                let up = open.len() - depth;
                open.truncate(depth);
                Step::Up(up)
            } else {
                // The scope is not among the preceding symbols, so name its parts.
                let components = scope.components(symbol, separator)?;
                open.clear();
                open.resize(components.len() - 1, Level::Opaque);
                open.push(Level::SpelledOut(index));
                Step::Explicit(components, symbol.namespace.is_some())
            };
            encoder.add(&symbol.name, &symbol.kind, step)?;
        }
        let mut record = encoder.finish()?;
        record.rust_separator = separator == Some("::");
        Ok(record)
    }
}

/// How the scope of a symbol follows from that of the symbol before.
enum Step<'s> {
    Enter,
    /// Some levels further out, or the same scope for 0.
    Up(usize),
    /// The names of all enclosing scopes, and whether the first one is a namespace.
    Explicit(Vec<&'s str>, bool),
}

/// Writes the columns of a record, one symbol after the other.
struct Encoder<'s, I, K> {
    record: Record,
    intern: I,
    kind: K,
    tracker: LineTracker,
    /// Start and end of all symbols.
    lines: &'s [(u32, u32)],
    open: Vec<&'s str>,
    previous: Option<&'s str>,
}

impl<'s, I: FnMut(&str) -> Result<u32>, K: FnMut(&str) -> Result<u8>> Encoder<'s, I, K> {
    fn new(lines: &'s [(u32, u32)], intern: I, kind: K) -> Self {
        Self {
            record: Record {
                tags: Vec::with_capacity(lines.len()),
                ids: Vec::with_capacity(lines.len()),
                gaps: Vec::with_capacity(lines.len()),
                lengths: Vec::with_capacity(lines.len()),
                ..Record::default()
            },
            intern,
            kind,
            tracker: LineTracker::default(),
            lines,
            open: Vec::new(),
            previous: None,
        }
    }

    fn add(&mut self, name: &'s str, kind: &str, step: Step<'s>) -> Result<()> {
        let mut lines = LineWriter {
            lines: self.lines,
            record: &mut self.record,
        };
        let scope = match step {
            Step::Enter => {
                self.open.extend(self.previous);
                self.tracker.enter(false, &mut lines)?;
                ScopeStep::Enter
            }
            Step::Up(up) => {
                self.open.truncate(self.open.len() - up);
                if up > 0 {
                    self.tracker.leave(up, &mut lines)?;
                }
                match up {
                    0 => ScopeStep::Same,
                    1 => ScopeStep::Up1,
                    2 => ScopeStep::Up2,
                    _ => {
                        put_varint(&mut self.record.extras, up as u64);
                        ScopeStep::UpMany
                    }
                }
            }
            Step::Explicit(names, has_namespace) => {
                if !self.open.is_empty() {
                    self.tracker.leave(self.open.len(), &mut lines)?;
                }
                for _ in &names {
                    self.tracker.enter(true, &mut lines)?;
                }
                let plain = names.len() - usize::from(has_namespace);
                put_varint(
                    &mut self.record.extras,
                    (plain as u64) << 1 | u64::from(has_namespace),
                );
                for name in &names {
                    self.record.ids.push((self.intern)(name)?);
                }
                self.open = names;
                ScopeStep::Explicit
            }
        };
        let source = if self.previous == Some(name) {
            NameSource::Previous
        } else if self.open.last() == Some(&name) {
            NameSource::Enclosing
        } else {
            self.record.ids.push((self.intern)(name)?);
            NameSource::Id
        };
        self.previous = Some(name);
        let index = self.record.tags.len();
        self.record.tags.push(Tag {
            kind: (self.kind)(kind)?,
            scope,
            name: source,
        });
        self.tracker.symbol(
            index,
            &mut LineWriter {
                lines: self.lines,
                record: &mut self.record,
            },
        )?;
        Ok(())
    }

    fn finish(mut self) -> Result<Record> {
        self.tracker.finish(&mut LineWriter {
            lines: self.lines,
            record: &mut self.record,
        })?;
        Ok(self.record)
    }
}

/// An open scope while encoding.
#[derive(Clone, Copy)]
enum Level {
    /// The scope inside this symbol.
    Symbol(usize),
    /// The same scope as this symbol's, which was spelled out.
    SpelledOut(usize),
    /// An outer part of a spelled-out scope.
    Opaque,
}

impl Level {
    /// Whether `inner` belongs directly into this level.
    fn encloses(self, symbols: &[Symbol], inner: &Symbol, scope: &Scope<'_>) -> bool {
        let outer = match self {
            Self::Symbol(index) => &symbols[index],
            Self::SpelledOut(index) => {
                let other = &symbols[index];
                return inner.kind != NAMESPACE_KIND
                    && other.namespace == inner.namespace
                    && other.parent == inner.parent
                    && Some(other.qualified_name.len() - other.name.len())
                        == scope
                            .text
                            .map(|_| inner.qualified_name.len() - inner.name.len())
                    && scope
                        .text
                        .is_some_and(|text| other.qualified_name.starts_with(text));
            }
            Self::Opaque => return false,
        };
        let outer_is_namespace = outer.kind == NAMESPACE_KIND;
        if inner.kind == NAMESPACE_KIND {
            // Only a hint to keep the levels below open; the name itself is complete.
            return outer_is_namespace
                && inner
                    .name
                    .strip_prefix(&outer.name)
                    .is_some_and(|rest| rest.starts_with('.'));
        }
        scope.text == Some(&outer.qualified_name)
            && if outer_is_namespace {
                inner.namespace.as_ref() == Some(&outer.name) && inner.parent.is_none()
            } else {
                inner.namespace == outer.namespace && inner.parent.as_ref() == Some(&outer.name)
            }
    }
}

struct Scope<'a> {
    /// The qualified name without the symbol's own name, if anything is left.
    text: Option<&'a str>,
}

impl<'a> Scope<'a> {
    fn of(symbol: &'a Symbol, separator: &mut Option<&'static str>) -> Result<Self> {
        let invalid = || {
            format!(
                "the qualified name of {} '{}' does not match its scope: '{}'",
                symbol.kind, symbol.name, symbol.qualified_name
            )
        };
        ensure!(!symbol.name.is_empty(), "a symbol has an empty name");
        if symbol.qualified_name == symbol.name {
            ensure!(
                symbol.namespace.is_none() && symbol.parent.is_none(),
                invalid()
            );
            return Ok(Self { text: None });
        }
        ensure!(symbol.kind != NAMESPACE_KIND, invalid());
        let Some(rest) = symbol.qualified_name.strip_suffix(&symbol.name) else {
            bail!(invalid());
        };
        let (text, found) = match (rest.strip_suffix("::"), rest.strip_suffix('.')) {
            (Some(text), _) => (text, "::"),
            (_, Some(text)) => (text, "."),
            _ => bail!(invalid()),
        };
        ensure!(
            *separator.get_or_insert(found) == found && !text.is_empty(),
            invalid()
        );
        Ok(Self { text: Some(text) })
    }

    /// Splits the scope into namespace, everything between, and parent.
    fn components(&self, symbol: &'a Symbol, separator: Option<&str>) -> Result<Vec<&'a str>> {
        let separator = separator.unwrap_or(".");
        let mut components = Vec::new();
        let mut rest = self.text;
        if let Some(namespace) = symbol.namespace.as_deref() {
            components.push(namespace);
            rest = rest.and_then(|text| {
                text.strip_prefix(namespace)
                    .and_then(|text| text.strip_prefix(separator))
            });
        }
        if let Some(parent) = symbol.parent.as_deref() {
            let outer = rest
                .and_then(|text| text.strip_suffix(parent))
                .and_then(|text| text.strip_suffix(separator));
            components.extend(outer);
            components.push(parent);
        }
        ensure!(
            self.text == Some(components.join(separator).as_str()),
            "the scope of '{}' is neither its namespace nor its parent",
            symbol.qualified_name
        );
        Ok(components)
    }
}

/// Writes the line columns in the order `LineTracker` asks for them.
struct LineWriter<'a> {
    lines: &'a [(u32, u32)],
    record: &'a mut Record,
}

impl LineColumns for LineWriter<'_> {
    fn gap(&mut self, symbol: usize, base: i64) -> Decoded<i64> {
        let start = self.lines[symbol].0.into();
        put_varint(&mut self.record.gaps, zigzag(start - base));
        Ok(start)
    }

    fn length(&mut self, symbol: usize, start: i64) -> Decoded<i64> {
        let end = i64::from(self.lines[symbol].1).max(start);
        put_varint(&mut self.record.lengths, (end - start) as u64);
        Ok(end)
    }

    fn close(&mut self, symbol: usize, start: i64, base: i64) -> Decoded<Option<i64>> {
        let end = i64::from(self.lines[symbol].1).max(start);
        if end == start {
            self.record.closes.push(0);
            return Ok(None);
        }
        put_varint(&mut self.record.closes, zigzag(end - base) + 1);
        Ok(Some(end))
    }
}
