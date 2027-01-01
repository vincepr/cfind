//! On-disk layout of the index, shared by the builder and the reader.
//!
//! ```text
//! magic (8) | format version (u32) | header length (u32) | header | chunks ...
//! ```
//!
//! The header and every chunk are separate zstd frames with a content checksum, so any damaged
//! byte surfaces as `CorruptIndex` instead of a wrong answer. Chunks are independent: they are
//! compressed, decompressed, and searched in parallel. The header lists them section by section:
//!
//! - `Names`: the symbol names, front-coded. Names that enclose other symbols come first, then all
//!   others; both groups are sorted and without duplicates. Updates append names after them, in no
//!   particular order; those may enclose symbols, too, and may repeat a name of the second group.
//! - `Paths`: repository-relative file paths, front-coded, files in result order.
//! - `Blobs`: the symbol list (blob) each file uses and its length; files with equal symbols share
//!   one.
//! - `Symbols`: kind, scope, and name of each blob's symbols.
//! - `Lines`: line numbers of the same blobs, needed only for printed rows.
//! - `Stamps`: content stamp per file, needed only to rebuild incrementally.
//!
//! Scopes are not stored. Symbols are listed in source order, and each one states how its scope
//! follows from the previous symbol: the same, inside it, or some levels further out. Namespace,
//! parent, and qualified name are derived from that.

use std::{cell::RefCell, error::Error, fmt};

use anyhow::{Context, Result};
use zstd::bulk::Decompressor;

pub(crate) const MAGIC: [u8; 8] = *b"\x89cfindix";
/// Bump whenever stored data or parser semantics change, so that old indexes are rebuilt.
pub(crate) const FORMAT_VERSION: u32 = 15;
pub(crate) const PREAMBLE_LENGTH: usize = 16;

pub(crate) const NAMES_PER_CHUNK: usize = 16 * 1024;
pub(crate) const FILES_PER_CHUNK: usize = 4 * 1024;
pub(crate) const SYMBOLS_PER_CHUNK: usize = 16 * 1024;
/// Strings between two front-coding restarts.
const RESTART: usize = 16;
/// No writer output comes near this; larger claims are damage, not data.
const MAX_CHUNK_LENGTH: usize = 1 << 30;

pub(crate) const NAMESPACE_KIND: &str = "namespace";

/// The index file cannot be used and has to be rebuilt.
#[derive(Debug)]
pub struct CorruptIndex(pub(crate) &'static str);

impl fmt::Display for CorruptIndex {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "the index is damaged: {}", self.0)
    }
}

impl Error for CorruptIndex {}

pub(crate) type Decoded<T> = std::result::Result<T, CorruptIndex>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Names,
    Paths,
    Blobs,
    Symbols,
    Lines,
    Stamps,
}

#[cfg(test)]
impl Section {
    pub(crate) const ALL: [Self; 6] = [
        Self::Names,
        Self::Paths,
        Self::Blobs,
        Self::Symbols,
        Self::Lines,
        Self::Stamps,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkInfo {
    pub offset: u64,
    pub compressed: usize,
    pub raw: usize,
}

/// A repository as recorded in the index.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoredRepository {
    pub root: String,
    pub remote: Option<String>,
    pub revision: String,
    pub branch: Option<String>,
    pub origin_branch: Option<String>,
    pub current_branch: Option<String>,
    pub last_fetch_at: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Header {
    pub root: String,
    pub languages: String,
    pub created_at: u64,
    /// Symbols over all files, counting shared blobs once per file.
    pub symbols: u64,
    pub names: usize,
    /// How many of the first names enclose other symbols.
    pub scope_names: usize,
    /// End of the sorted names. The rest was appended by updates.
    pub sorted_names: usize,
    pub files: usize,
    pub blobs: usize,
    /// Blobs added and dropped by updates since the index was last built from scratch.
    pub drift: u64,
    /// Sum of `file_digest` over all files.
    pub digest: u64,
    pub kinds: Vec<String>,
    /// Every tag and how many symbols of all blobs have it.
    pub tags: Vec<(Tag, u64)>,
    pub repositories: Vec<StoredRepository>,
    /// Consecutive files of one repository: (repository, number of files).
    pub runs: Vec<(u32, u32)>,
    /// First blob of every symbol chunk.
    pub first_blobs: Vec<u32>,
    pub sections: [Vec<ChunkInfo>; 6],
}

impl Header {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_string(&mut out, &self.root);
        put_string(&mut out, &self.languages);
        for value in [
            self.created_at,
            self.symbols,
            self.names as u64,
            self.scope_names as u64,
            self.sorted_names as u64,
            self.files as u64,
            self.blobs as u64,
            self.drift,
            self.digest,
        ] {
            put_varint(&mut out, value);
        }
        put_varint(&mut out, self.kinds.len() as u64);
        for kind in &self.kinds {
            put_string(&mut out, kind);
        }
        put_varint(&mut out, self.tags.len() as u64);
        for (tag, count) in &self.tags {
            out.extend([tag.kind, tag.scope as u8, tag.name as u8]);
            put_varint(&mut out, *count);
        }
        put_varint(&mut out, self.repositories.len() as u64);
        for repository in &self.repositories {
            put_string(&mut out, &repository.root);
            put_string(&mut out, &repository.revision);
            for value in [
                &repository.remote,
                &repository.branch,
                &repository.origin_branch,
                &repository.current_branch,
            ] {
                match value {
                    Some(value) => {
                        out.push(1);
                        put_string(&mut out, value);
                    }
                    None => out.push(0),
                }
            }
            match repository.last_fetch_at {
                Some(value) => {
                    out.push(1);
                    put_varint(&mut out, value);
                }
                None => out.push(0),
            }
        }
        put_varint(&mut out, self.runs.len() as u64);
        for &(repository, files) in &self.runs {
            put_varint(&mut out, repository.into());
            put_varint(&mut out, files.into());
        }
        put_varint(&mut out, self.first_blobs.len() as u64);
        for &blob in &self.first_blobs {
            put_varint(&mut out, blob.into());
        }
        for section in &self.sections {
            put_varint(&mut out, section.len() as u64);
            for chunk in section {
                put_varint(&mut out, chunk.compressed as u64);
                put_varint(&mut out, chunk.raw as u64);
            }
        }
        out
    }

    /// `body` is the offset of the first chunk.
    pub(crate) fn decode(bytes: &[u8], body: u64) -> Decoded<Self> {
        let mut input = Cursor::new(bytes);
        let mut header = Self {
            root: input.string()?,
            languages: input.string()?,
            created_at: input.varint()?,
            symbols: input.varint()?,
            names: input.index()?,
            scope_names: input.index()?,
            sorted_names: input.index()?,
            files: input.index()?,
            blobs: input.index()?,
            drift: input.varint()?,
            digest: input.varint()?,
            ..Self::default()
        };
        // Lists grow one decoded element at a time, so a wrong count ends in an error at the end
        // of the input rather than in a large allocation.
        for _ in 0..input.varint()? {
            header.kinds.push(input.string()?);
        }
        for _ in 0..input.varint()? {
            let (kind, scope, name) = (input.byte()?, input.byte()?, input.byte()?);
            if usize::from(kind) >= header.kinds.len() {
                return Err(CorruptIndex("unknown symbol kind"));
            }
            let tag = Tag {
                kind,
                scope: ScopeStep::decode(scope)?,
                name: NameSource::decode(name)?,
            };
            header.tags.push((tag, input.varint()?));
        }
        for _ in 0..input.varint()? {
            header.repositories.push(StoredRepository {
                root: input.string()?,
                revision: input.string()?,
                remote: input.optional(Cursor::string)?,
                branch: input.optional(Cursor::string)?,
                origin_branch: input.optional(Cursor::string)?,
                current_branch: input.optional(Cursor::string)?,
                last_fetch_at: input.optional(Cursor::varint)?,
            });
        }
        let mut files = 0;
        for _ in 0..input.varint()? {
            let (repository, count) = (input.index()?, input.index()?);
            if repository >= header.repositories.len() {
                return Err(CorruptIndex("unknown repository"));
            }
            files += count;
            header.runs.push((repository as u32, count as u32));
        }
        for _ in 0..input.varint()? {
            header.first_blobs.push(input.index()? as u32);
        }
        let mut offset = body;
        for section in &mut header.sections {
            for _ in 0..input.varint()? {
                let (compressed, raw) = (input.index()?, input.index()?);
                if compressed > MAX_CHUNK_LENGTH || raw > MAX_CHUNK_LENGTH {
                    return Err(CorruptIndex("implausible chunk size"));
                }
                section.push(ChunkInfo {
                    offset,
                    compressed,
                    raw,
                });
                offset += compressed as u64;
            }
        }
        let chunks = |section: Section| header.sections[section as usize].len();
        let consistent = files == header.files
            && header.scope_names <= header.sorted_names
            && header.sorted_names <= header.names
            && header.blobs <= header.files
            && header.names.div_ceil(NAMES_PER_CHUNK) == chunks(Section::Names)
            && header.files.div_ceil(FILES_PER_CHUNK) == chunks(Section::Paths)
            && header.first_blobs.len() == chunks(Section::Symbols)
            && header.first_blobs.len() == chunks(Section::Lines)
            && header.first_blobs.is_sorted()
            && header.first_blobs.first().is_none_or(|first| *first == 0)
            && header
                .first_blobs
                .last()
                .map_or(header.blobs == 0, |last| (*last as usize) < header.blobs)
            && chunks(Section::Blobs) == 1
            && chunks(Section::Stamps) == 1;
        if !consistent {
            return Err(CorruptIndex("inconsistent header"));
        }
        Ok(header)
    }

    /// End of the last chunk, which is the length of an intact file.
    pub(crate) fn file_length(&self, body: u64) -> u64 {
        body + self
            .sections
            .iter()
            .flatten()
            .map(|chunk| chunk.compressed as u64)
            .sum::<u64>()
    }

    pub(crate) fn namespace_kind(&self) -> Option<u8> {
        self.kinds
            .iter()
            .position(|kind| kind == NAMESPACE_KIND)
            .map(|index| index as u8)
    }
}

/// How a symbol's scope follows from the symbol before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScopeStep {
    Same,
    /// Inside the previous symbol.
    Enter,
    Up1,
    Up2,
    /// Level count in the extras column.
    UpMany,
    /// Spelled out: extras hold `components << 1 | has namespace`, ids hold the names.
    Explicit,
}

impl ScopeStep {
    pub(crate) fn decode(value: u8) -> Decoded<Self> {
        [
            Self::Same,
            Self::Enter,
            Self::Up1,
            Self::Up2,
            Self::UpMany,
            Self::Explicit,
        ]
        .get(usize::from(value))
        .copied()
        .ok_or(CorruptIndex("unknown scope step"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NameSource {
    Id,
    /// Same name as the previous symbol, such as an overload.
    Previous,
    /// Same name as the innermost scope, such as a constructor.
    Enclosing,
}

impl NameSource {
    pub(crate) fn decode(value: u8) -> Decoded<Self> {
        [Self::Id, Self::Previous, Self::Enclosing]
            .get(usize::from(value))
            .copied()
            .ok_or(CorruptIndex("unknown name source"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Tag {
    pub kind: u8,
    pub scope: ScopeStep,
    pub name: NameSource,
}

impl Tag {
    /// Combinations of scope step and name source.
    pub(crate) const SHAPES: usize = 18;

    /// A small number of its own for every tag.
    pub(crate) fn slot(self) -> usize {
        usize::from(self.kind) * Self::SHAPES + self.scope as usize * 3 + self.name as usize
    }

    pub(crate) fn from_slot(slot: usize) -> Decoded<Self> {
        let shape = (slot % Self::SHAPES) as u8;
        Ok(Self {
            kind: u8::try_from(slot / Self::SHAPES)
                .map_err(|_| CorruptIndex("unknown symbol tag"))?,
            scope: ScopeStep::decode(shape / 3)?,
            name: NameSource::decode(shape % 3)?,
        })
    }
}

/// Number of symbols of a blob, and whether it separates scopes with `::` rather than `.`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlobHead(pub u32);

impl BlobHead {
    pub(crate) fn symbols(self) -> usize {
        (self.0 >> 1) as usize
    }

    pub(crate) fn rust_separator(self) -> bool {
        self.0 & 1 == 1
    }
}

/// Columns of one symbol chunk, consumed blob by blob through `walk`.
pub(crate) struct SymbolColumns<'a> {
    tags: &'a [(Tag, u64)],
    namespace_kind: Option<u8>,
    tag_column: Cursor<'a>,
    extras: Cursor<'a>,
    ids: Vec<u32>,
    next_id: usize,
    scopes: Vec<u32>,
}

/// Receives one blob's symbols in source order. Scope levels behave like a stack.
pub(crate) trait BlobVisitor {
    /// Opens a level: the previous symbol, or a spelled-out name when `explicit`.
    fn enter(&mut self, name: u32, namespace: bool, explicit: bool) -> Decoded<()>;
    fn leave(&mut self, levels: usize) -> Decoded<()>;
    fn symbol(&mut self, kind: u8, name: u32) -> Decoded<()>;
}

/// Visitor for blobs that only have to be stepped over.
pub(crate) struct Skip;

impl BlobVisitor for Skip {
    fn enter(&mut self, _: u32, _: bool, _: bool) -> Decoded<()> {
        Ok(())
    }
    fn leave(&mut self, _: usize) -> Decoded<()> {
        Ok(())
    }
    fn symbol(&mut self, _: u8, _: u32) -> Decoded<()> {
        Ok(())
    }
}

/// Bytes per stored name id.
pub(crate) const ID_BYTES: usize = 4;

impl<'a> SymbolColumns<'a> {
    pub(crate) fn new(raw: &'a [u8], header: &'a Header) -> Decoded<Self> {
        let mut input = Cursor::new(raw);
        let tag_column = input.block()?;
        let extras = input.block()?;
        // Ids are stored as byte planes, which compress better than whole integers.
        let planes = input.rest();
        let count = planes.len() / ID_BYTES;
        if count * ID_BYTES != planes.len() {
            return Err(CorruptIndex("uneven id column"));
        }
        let (low, high) = planes.split_at(2 * count);
        let (first, second) = low.split_at(count);
        let (third, fourth) = high.split_at(count);
        let ids = first
            .iter()
            .zip(second)
            .zip(third.iter().zip(fourth))
            .map(|((first, second), (third, fourth))| {
                u32::from_le_bytes([*first, *second, *third, *fourth])
            })
            .collect();
        Ok(Self {
            tags: &header.tags,
            namespace_kind: header.namespace_kind(),
            tag_column: Cursor::new(tag_column),
            extras: Cursor::new(extras),
            ids,
            next_id: 0,
            scopes: Vec::new(),
        })
    }

    /// Positions in the tag, extras, and id columns, for `since`.
    pub(crate) fn positions(&self) -> [usize; 3] {
        [
            self.tag_column.position(),
            self.extras.position(),
            self.next_id,
        ]
    }

    /// What was consumed since `start`: encoded tags, extras, and the name ids.
    pub(crate) fn since(
        &self,
        [tags, extras, ids]: [usize; 3],
    ) -> (&'a [u8], &'a [u8], impl Iterator<Item = u32>) {
        (
            self.tag_column.since(tags),
            self.extras.since(extras),
            self.ids[ids..self.next_id].iter().copied(),
        )
    }

    #[inline]
    fn id(&mut self) -> Decoded<u32> {
        let id = *self
            .ids
            .get(self.next_id)
            .ok_or(CorruptIndex("id column ends early"))?;
        self.next_id += 1;
        Ok(id)
    }

    #[inline]
    pub(crate) fn walk(&mut self, symbols: usize, visitor: &mut impl BlobVisitor) -> Decoded<()> {
        self.scopes.clear();
        let mut previous: Option<(u8, u32)> = None;
        for _ in 0..symbols {
            let (tag, _) = *self
                .tags
                .get(self.tag_column.index()?)
                .ok_or(CorruptIndex("unknown symbol tag"))?;
            let up = match tag.scope {
                ScopeStep::Same => 0,
                ScopeStep::Enter => {
                    let (kind, name) = previous.ok_or(CorruptIndex("scope without a symbol"))?;
                    self.scopes.push(name);
                    visitor.enter(name, Some(kind) == self.namespace_kind, false)?;
                    0
                }
                ScopeStep::Up1 => 1,
                ScopeStep::Up2 => 2,
                ScopeStep::UpMany => self.extras.index()?,
                ScopeStep::Explicit => self.scopes.len(),
            };
            if up > 0 {
                let depth = self
                    .scopes
                    .len()
                    .checked_sub(up)
                    .ok_or(CorruptIndex("scope below the file"))?;
                self.scopes.truncate(depth);
                visitor.leave(up)?;
            }
            if tag.scope == ScopeStep::Explicit {
                let shape = self.extras.index()?;
                let namespace = shape & 1;
                for component in 0..(shape >> 1) + namespace {
                    let name = self.id()?;
                    self.scopes.push(name);
                    visitor.enter(name, component < namespace, true)?;
                }
            }
            let name = match tag.name {
                NameSource::Id => self.id()?,
                NameSource::Previous => {
                    previous
                        .ok_or(CorruptIndex("name without a predecessor"))?
                        .1
                }
                NameSource::Enclosing => *self
                    .scopes
                    .last()
                    .ok_or(CorruptIndex("name without a scope"))?,
            };
            visitor.symbol(tag.kind, name)?;
            previous = Some((tag.kind, name));
        }
        Ok(())
    }
}

/// Line numbers of one blob. Encoder and decoder see the same `BlobVisitor` events, so both sides
/// know which of the three columns holds the next value:
///
/// - gaps: start line, relative to the last line that ended or the enclosing symbol's start;
/// - lengths: lines after the first, for symbols that enclose nothing;
/// - closes: end line of an enclosing symbol, relative to what it encloses. 0 means it ends on its
///   own first line, as a file-scoped namespace does.
#[derive(Default)]
pub(crate) struct LineTracker {
    last_end: i64,
    /// Start and position of the latest symbol while it is unknown whether it encloses others.
    pending: Option<(i64, usize)>,
    /// Start and position of the open levels; `None` for spelled-out scopes.
    open: Vec<Option<(i64, usize)>>,
}

pub(crate) trait LineColumns {
    fn gap(&mut self, symbol: usize, base: i64) -> Decoded<i64>;
    fn length(&mut self, symbol: usize, start: i64) -> Decoded<i64>;
    /// Returns the end line, or `None` if the symbol ends on its first line.
    fn close(&mut self, symbol: usize, start: i64, base: i64) -> Decoded<Option<i64>>;
}

impl LineTracker {
    fn settle(&mut self, columns: &mut impl LineColumns) -> Decoded<()> {
        if let Some((start, symbol)) = self.pending.take() {
            self.last_end = columns.length(symbol, start)?;
        }
        Ok(())
    }

    pub(crate) fn enter(&mut self, explicit: bool, columns: &mut impl LineColumns) -> Decoded<()> {
        if explicit {
            self.settle(columns)?;
            self.open.push(None);
        } else {
            let (start, symbol) = self
                .pending
                .take()
                .ok_or(CorruptIndex("scope without a symbol"))?;
            self.last_end = start;
            self.open.push(Some((start, symbol)));
        }
        Ok(())
    }

    pub(crate) fn leave(&mut self, levels: usize, columns: &mut impl LineColumns) -> Decoded<()> {
        self.settle(columns)?;
        for _ in 0..levels {
            if let Some(Some((start, symbol))) = self.open.pop()
                && let Some(end) = columns.close(symbol, start, self.last_end)?
            {
                self.last_end = end;
            }
        }
        Ok(())
    }

    pub(crate) fn symbol(&mut self, symbol: usize, columns: &mut impl LineColumns) -> Decoded<()> {
        self.settle(columns)?;
        self.pending = Some((columns.gap(symbol, self.last_end)?, symbol));
        Ok(())
    }

    pub(crate) fn finish(&mut self, columns: &mut impl LineColumns) -> Decoded<()> {
        self.leave(self.open.len(), columns)
    }
}

/// Lines of the symbols decoded so far, read from a line chunk.
pub(crate) struct LineReader<'a> {
    gaps: Cursor<'a>,
    lengths: Cursor<'a>,
    closes: Cursor<'a>,
    pub lines: Vec<(u32, u32)>,
}

impl<'a> LineReader<'a> {
    pub(crate) fn positions(&self) -> [usize; 3] {
        [
            self.gaps.position(),
            self.lengths.position(),
            self.closes.position(),
        ]
    }

    /// The three columns as consumed since `start`.
    pub(crate) fn since(&self, [gaps, lengths, closes]: [usize; 3]) -> [&'a [u8]; 3] {
        [
            self.gaps.since(gaps),
            self.lengths.since(lengths),
            self.closes.since(closes),
        ]
    }

    pub(crate) fn new(raw: &'a [u8]) -> Decoded<Self> {
        let mut input = Cursor::new(raw);
        Ok(Self {
            gaps: Cursor::new(input.block()?),
            lengths: Cursor::new(input.block()?),
            closes: Cursor::new(input.rest()),
            lines: Vec::new(),
        })
    }

    fn set_end(&mut self, symbol: usize, end: i64) -> Decoded<i64> {
        let line = line_number(end)?;
        self.lines
            .get_mut(symbol)
            .ok_or(CorruptIndex("line without a symbol"))?
            .1 = line;
        Ok(end)
    }
}

fn line_number(line: i64) -> Decoded<u32> {
    u32::try_from(line).map_err(|_| CorruptIndex("line number out of range"))
}

impl LineColumns for LineReader<'_> {
    fn gap(&mut self, _: usize, base: i64) -> Decoded<i64> {
        let start = base.wrapping_add(unzigzag(self.gaps.varint()?));
        let line = line_number(start)?;
        self.lines.push((line, line));
        Ok(start)
    }

    fn length(&mut self, symbol: usize, start: i64) -> Decoded<i64> {
        let length = self.lengths.varint()? as i64;
        self.set_end(symbol, start.wrapping_add(length))
    }

    fn close(&mut self, symbol: usize, _: i64, base: i64) -> Decoded<Option<i64>> {
        match self.closes.varint()? {
            0 => Ok(None),
            code => self
                .set_end(symbol, base.wrapping_add(unzigzag(code - 1)))
                .map(Some),
        }
    }
}

/// Front-coded strings of one chunk, kept compact and decoded on the fly.
pub(crate) struct StringChunk {
    raw: Vec<u8>,
    count: usize,
    /// Text offset of every restart.
    restarts: Vec<u32>,
}

/// Length byte announcing a four-byte length in the text column.
const LONG: u8 = u8::MAX;

impl StringChunk {
    pub(crate) fn encode<'s>(strings: impl ExactSizeIterator<Item = &'s [u8]>) -> Vec<u8> {
        let count = strings.len();
        let mut shared_column = Vec::with_capacity(count);
        let mut lengths = Vec::with_capacity(count);
        let mut text = Vec::new();
        let mut previous: &[u8] = &[];
        for (index, string) in strings.enumerate() {
            let shared = if index % RESTART == 0 {
                0
            } else {
                previous
                    .iter()
                    .zip(string)
                    .take(usize::from(u8::MAX))
                    .take_while(|(left, right)| left == right)
                    .count()
            };
            let suffix = &string[shared..];
            shared_column.push(shared as u8);
            if suffix.len() < usize::from(LONG) {
                lengths.push(suffix.len() as u8);
            } else {
                lengths.push(LONG);
                text.extend((suffix.len() as u32).to_le_bytes());
            }
            text.extend_from_slice(suffix);
            previous = string;
        }
        shared_column.append(&mut lengths);
        shared_column.append(&mut text);
        shared_column
    }

    pub(crate) fn decode(raw: Vec<u8>, count: usize) -> Decoded<Self> {
        let text = raw
            .len()
            .checked_sub(2 * count)
            .ok_or(CorruptIndex("string chunk ends early"))?;
        let mut chunk = Self {
            restarts: Vec::with_capacity(count.div_ceil(RESTART)),
            raw,
            count,
        };
        let mut offset = 0;
        for index in 0..count {
            if index % RESTART == 0 {
                chunk.restarts.push(offset as u32);
            }
            let (start, length) = chunk.suffix(index, offset)?;
            offset = start + length;
        }
        if offset != text {
            return Err(CorruptIndex("string lengths do not add up"));
        }
        Ok(chunk)
    }

    /// Start and length of a suffix whose entry begins at `offset` in the text column.
    #[inline]
    fn suffix(&self, index: usize, offset: usize) -> Decoded<(usize, usize)> {
        match self.raw[self.count + index] {
            LONG => {
                let bytes = self
                    .raw
                    .get(2 * self.count + offset..)
                    .and_then(|text| text.first_chunk::<4>())
                    .ok_or(CorruptIndex("string chunk ends early"))?;
                Ok((offset + 4, u32::from_le_bytes(*bytes) as usize))
            }
            length => Ok((offset, usize::from(length))),
        }
    }

    /// Calls `visit` with the strings from `first` up to `end`: position, how many leading bytes
    /// equal those of the string before, and the string. `first` must be a restart.
    fn scan(
        &self,
        first: usize,
        end: usize,
        current: &mut Vec<u8>,
        mut visit: impl FnMut(usize, usize, &[u8]) -> Decoded<()>,
    ) -> Decoded<()> {
        /// Short suffixes are copied as a block of this size, which takes two instructions.
        const BLOCK: usize = 16;
        let mut offset = self.restarts[first / RESTART] as usize;
        let text = &self.raw[2 * self.count..];
        // `current` may be longer than the string it holds.
        let mut current_length = 0;
        for index in first..end {
            let (start, length) = self.suffix(index, offset)?;
            let shared = usize::from(self.raw[index]);
            if shared > current_length {
                return Err(CorruptIndex("string shares more than its predecessor"));
            }
            current_length = shared + length;
            if current.len() < current_length + BLOCK {
                if length > text.len() {
                    return Err(CorruptIndex("string chunk ends early"));
                }
                current.resize(current_length + BLOCK, 0);
            }
            match text.get(start..start + BLOCK) {
                Some(block) if length <= BLOCK => {
                    current[shared..shared + BLOCK].copy_from_slice(block);
                }
                _ => {
                    let suffix = text
                        .get(start..start + length)
                        .ok_or(CorruptIndex("string chunk ends early"))?;
                    current[shared..current_length].copy_from_slice(suffix);
                }
            }
            offset = start + length;
            visit(index, shared, &current[..current_length])?;
        }
        current.truncate(current_length);
        Ok(())
    }

    pub(crate) fn for_each(
        &self,
        visit: impl FnMut(usize, usize, &[u8]) -> Decoded<()>,
    ) -> Decoded<()> {
        if self.count == 0 {
            return Ok(());
        }
        self.scan(0, self.count, &mut Vec::new(), visit)
    }

    /// Writes string `index` to `out`, replacing its content.
    pub(crate) fn get(&self, index: usize, out: &mut Vec<u8>) -> Decoded<()> {
        if index >= self.count {
            return Err(CorruptIndex("string number out of range"));
        }
        self.scan(index - index % RESTART, index + 1, out, |_, _, _| Ok(()))
    }
}

pub(crate) struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

const ENDS_EARLY: CorruptIndex = CorruptIndex("data ends early");

impl<'a> Cursor<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn rest(self) -> &'a [u8] {
        &self.bytes[self.position..]
    }

    pub(crate) fn position(&self) -> usize {
        self.position
    }

    /// Everything consumed since `start`.
    pub(crate) fn since(&self, start: usize) -> &'a [u8] {
        &self.bytes[start..self.position]
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.position == self.bytes.len()
    }

    #[inline]
    pub(crate) fn byte(&mut self) -> Decoded<u8> {
        let byte = *self.bytes.get(self.position).ok_or(ENDS_EARLY)?;
        self.position += 1;
        Ok(byte)
    }

    #[inline]
    pub(crate) fn varint(&mut self) -> Decoded<u64> {
        let first = self.byte()?;
        if first < 0x80 {
            return Ok(first.into());
        }
        let mut value = u64::from(first & 0x7f);
        for shift in (7..64).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(CorruptIndex("number too long"))
    }

    /// A count or position. All of them are below `u32::MAX`, which keeps sums from overflowing.
    #[inline]
    pub(crate) fn index(&mut self) -> Decoded<usize> {
        u32::try_from(self.varint()?)
            .map(|value| value as usize)
            .map_err(|_| CorruptIndex("number out of range"))
    }

    pub(crate) fn take(&mut self, length: usize) -> Decoded<&'a [u8]> {
        let bytes = self.bytes[self.position..]
            .get(..length)
            .ok_or(ENDS_EARLY)?;
        self.position += length;
        Ok(bytes)
    }

    /// Bytes preceded by their length, as written by `put_block`.
    pub(crate) fn block(&mut self) -> Decoded<&'a [u8]> {
        let length = self.index()?;
        self.take(length)
    }

    fn string(&mut self) -> Decoded<String> {
        String::from_utf8(self.block()?.to_vec()).map_err(|_| CorruptIndex("text is not UTF-8"))
    }

    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Decoded<T>) -> Decoded<Option<T>> {
        match self.byte()? {
            0 => Ok(None),
            _ => read(self).map(Some),
        }
    }
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn put_block(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_block(out, value.as_bytes());
}

pub(crate) fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

pub(crate) fn unzigzag(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

pub(crate) fn compress(raw: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(level).context("could not start zstd")?;
    compressor
        .set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
        .context("could not enable zstd checksums")?;
    compressor.compress(raw).context("could not compress index")
}

/// Decompresses one frame and verifies its checksum and exact length.
pub(crate) fn decompress(compressed: &[u8], length: usize) -> Decoded<Vec<u8>> {
    thread_local! {
        // Setting up a context takes longer than decompressing a small chunk.
        static DECOMPRESSOR: RefCell<Option<Decompressor<'static>>> =
            RefCell::new(Decompressor::new().ok());
    }
    let raw = DECOMPRESSOR
        .with_borrow_mut(|decompressor| decompressor.as_mut()?.decompress(compressed, length).ok())
        .ok_or(CorruptIndex("a chunk does not decompress"))?;
    if raw.len() != length {
        return Err(CorruptIndex("a chunk has the wrong length"));
    }
    Ok(raw)
}
