//! Writes an index. The builder is given the list of all files first, then the symbols of each in
//! any order from any number of threads. Files are reduced to compact records at once, so memory
//! grows with the index and not with the sources.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::Path,
    sync::{
        PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use super::{
    format::{
        BlobHead, CorruptIndex, FILES_PER_CHUNK, Header, NAMES_PER_CHUNK, SYMBOLS_PER_CHUNK,
        StoredRepository, StringChunk, Tag, put_block, put_varint,
    },
    interner::{FrozenStrings, Interner},
    names::SortedNames,
    output::{self, Chunk, Sections},
    reader::Index,
    record::Record,
    update::Previous,
};
use crate::{Symbol, language::Outline};

/// Stands for a file without symbols so far, or one that no earlier index knows.
pub(super) const NONE: u32 = u32::MAX;

/// What an index records about itself besides its contents.
#[derive(Debug, Clone, Default)]
pub struct IndexMetadata {
    pub root: String,
    pub languages: String,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
}

/// Identifies file contents. Any 64-bit value works that changes whenever the contents do, such as
/// the start of a Git blob id.
pub type ContentStamp = u64;

/// Any stamp for contents.
#[cfg(test)]
pub(crate) fn content_stamp(contents: &[u8]) -> ContentStamp {
    hash(contents)
}

pub(super) fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Two sets of files with equal stamps have equal sums of this.
pub(super) fn file_digest(root: &str, path: &str, stamp: ContentStamp) -> u64 {
    hash((root, path, stamp))
}

/// A file to index.
#[derive(Debug)]
pub struct SourceEntry<'p> {
    /// Position in the list of repositories.
    pub repository: u32,
    /// For the caller to recognize the file by.
    pub number: u32,
    /// Relative to the repository, separated by `/`.
    pub path: &'p str,
    pub stamp: ContentStamp,
}

pub(super) struct FileEntry<'p> {
    pub path: &'p str,
    /// Updated if the file turns out to have changed since it was listed.
    stamp: AtomicU64,
    pub repository: u32,
    number: u32,
    /// The same file in the previous index, or `NONE`.
    pub previous: AtomicU32,
    /// Number of its symbol list, or `NONE`. Those of the previous index come first.
    blob: AtomicU32,
}

impl FileEntry<'_> {
    pub(super) fn stamp(&self) -> ContentStamp {
        self.stamp.load(Ordering::Relaxed)
    }

    pub(super) fn blob(&self) -> u32 {
        self.blob.load(Ordering::Relaxed)
    }
}

pub struct IndexBuilder<'p> {
    previous: Option<Previous>,
    repositories: Vec<StoredRepository>,
    files: Vec<FileEntry<'p>>,
    kinds: RwLock<Vec<String>>,
    names: Interner,
    /// Outputs of `Record::to_bytes`.
    records: Interner,
    /// Number of the first new blob.
    first_blob: u32,
}

impl<'p> IndexBuilder<'p> {
    /// Starts an index of these files. Symbols of files that `previous` holds with an equal stamp
    /// are carried over. A damaged previous index is ignored.
    pub fn new(
        repositories: Vec<StoredRepository>,
        files: impl IntoIterator<Item = SourceEntry<'p>>,
        previous: Option<Index>,
    ) -> Self {
        let mut files = files
            .into_iter()
            .map(|file| FileEntry {
                path: file.path,
                stamp: AtomicU64::new(file.stamp),
                repository: file.repository,
                number: file.number,
                previous: AtomicU32::new(NONE),
                blob: AtomicU32::new(NONE),
            })
            .collect::<Vec<_>>();
        sort_files(&mut files, &repositories);
        let previous = previous
            .filter(|index| !index.has_drifted())
            .and_then(|index| Previous::load(index, &repositories, &files).ok());
        if let Some(previous) = &previous {
            files.par_iter().for_each(|file| {
                if let Some(blob) =
                    previous.blob(file.previous.load(Ordering::Relaxed), file.stamp())
                {
                    file.blob.store(blob, Ordering::Relaxed);
                }
            });
        } else {
            for file in &files {
                file.previous.store(NONE, Ordering::Relaxed);
            }
        }
        Self {
            first_blob: previous.as_ref().map_or(0, Previous::blob_count),
            previous,
            repositories,
            files,
            kinds: RwLock::default(),
            names: Interner::new(),
            records: Interner::new(),
        }
    }

    /// Files whose symbols are still missing, by their position. Those that get none until the end
    /// are left out of the index.
    pub fn missing(&self) -> impl ParallelIterator<Item = usize> {
        (0..self.files.len())
            .into_par_iter()
            .filter(|file| self.files[*file].blob() == NONE)
    }

    /// `repository` and `number` of the `SourceEntry`.
    pub fn source(&self, file: usize) -> (u32, u32) {
        let file = &self.files[file];
        (file.repository, file.number)
    }

    /// Sets the symbols of a file to those found in contents with this stamp. `separator` stands
    /// between the parts of a qualified name.
    pub fn add_outline(
        &self,
        file: usize,
        stamp: ContentStamp,
        outline: &Outline<'_>,
        separator: &str,
    ) -> Result<()> {
        let record = Record::from_outline(
            outline,
            separator,
            |name| self.names.intern(name.as_bytes()),
            |kind| self.kind(kind),
        );
        self.add(file, stamp, record)
    }

    /// Like `add_outline`, for tests and tools that have no outline. Symbols must be in source
    /// order, and their qualified names made up of namespace, enclosing symbols, and name. Columns
    /// are not stored.
    pub fn add_symbols(&self, file: usize, stamp: ContentStamp, symbols: &[Symbol]) -> Result<()> {
        let record = Record::from_symbols(
            symbols,
            |name| self.names.intern(name.as_bytes()),
            |kind| self.kind(kind),
        );
        self.add(file, stamp, record)
    }

    fn add(&self, file: usize, stamp: ContentStamp, record: Result<Record>) -> Result<()> {
        let file = &self.files[file];
        let blob = record
            .and_then(|record| self.records.intern(&record.to_bytes()?))
            .with_context(|| format!("could not store the symbols of {}", file.path))?;
        file.stamp.store(stamp, Ordering::Relaxed);
        let blob = blob
            .checked_add(self.first_blob)
            .filter(|blob| *blob != NONE)
            .context("too many files for one index")?;
        file.blob.store(blob, Ordering::Relaxed);
        Ok(())
    }

    /// Gives a file the symbols already set for another one with the same contents.
    pub fn add_copy(&self, file: usize, original: usize) {
        let (file, original) = (&self.files[file], &self.files[original]);
        file.stamp.store(original.stamp(), Ordering::Relaxed);
        file.blob.store(original.blob(), Ordering::Relaxed);
    }

    fn kind(&self, kind: &str) -> Result<u8> {
        let find = |kinds: &[String]| kinds.iter().position(|known| known == kind);
        let known = find(&self.kinds.read().unwrap_or_else(PoisonError::into_inner));
        let index = match known {
            Some(index) => index,
            None => {
                let mut kinds = self.kinds.write().unwrap_or_else(PoisonError::into_inner);
                find(&kinds).unwrap_or_else(|| {
                    kinds.push(kind.to_owned());
                    kinds.len() - 1
                })
            }
        };
        u8::try_from(index).context(TOO_MANY_KINDS)
    }

    /// Ends the list of files, which can be dropped before the index is written.
    pub fn complete(self) -> Result<CompleteIndex> {
        let records = NewRecords {
            first: self.first_blob,
            records: self.records.freeze(),
        };
        let mut files = self.files;
        files.retain(|file| file.blob() != NONE);
        let order = BlobOrder::new(&files, |blob| match &self.previous {
            Some(previous) if blob < self.first_blob => previous.head(blob),
            _ => Record::head_of(records.get(blob)),
        })?;
        let digest = files
            .par_iter()
            .map(|file| {
                let root = &self.repositories[file.repository as usize].root;
                file_digest(root, file.path, file.stamp())
            })
            .reduce(|| 0, u64::wrapping_add);
        let paths = match &self.previous {
            Some(previous) => previous.path_chunks(&files)?,
            None => files
                .par_chunks(FILES_PER_CHUNK)
                .map(encode_paths)
                .collect::<Result<Vec<_>>>()?,
        };
        let content = NewContent {
            header: Header {
                digest,
                symbols: order.symbols,
                files: files.len(),
                blobs: order.blobs.len(),
                runs: files
                    .chunk_by(|left, right| left.repository == right.repository)
                    .map(|run| (run[0].repository, run.len() as u32))
                    .collect(),
                repositories: self.repositories,
                ..Header::default()
            },
            paths,
            order,
            records,
            kinds: self
                .kinds
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
            names: self.names.freeze(),
        };
        Ok(CompleteIndex {
            previous: self.previous,
            content,
        })
    }
}

/// An index that only has to be written.
pub struct CompleteIndex {
    previous: Option<Previous>,
    content: NewContent,
}

impl CompleteIndex {
    /// Writes the index to `path`, which the caller moves into place. Returns the symbol count.
    /// Fails with `CorruptIndex` if the previous index turns out to be damaged; then it takes
    /// another build without it.
    pub fn write(self, path: &Path, metadata: &IndexMetadata) -> Result<u64> {
        let (mut header, sections) = match &self.previous {
            Some(previous) => previous.update(self.content)?,
            None => self.content.into_sections()?,
        };
        header.root.clone_from(&metadata.root);
        header.languages.clone_from(&metadata.languages);
        header.created_at = metadata.created_at;
        let symbols = header.symbols;
        let previous = self.previous.as_ref().map(|previous| &previous.index);
        output::write(path, header, sections, previous)?;
        Ok(symbols)
    }
}

pub(super) const TOO_MANY_KINDS: &str = "more than 256 symbol kinds";
/// Records added to the builder, by blob number.
pub(super) struct NewRecords {
    first: u32,
    records: FrozenStrings,
}

impl NewRecords {
    pub(super) fn get(&self, blob: u32) -> &[u8] {
        self.records.get(blob - self.first)
    }
}

/// Everything the builder collected.
pub(super) struct NewContent {
    /// Complete except for the metadata, names, kinds, tags, and sections.
    pub header: Header,
    /// The `Paths` section.
    pub paths: Vec<Chunk>,
    pub order: BlobOrder,
    pub records: NewRecords,
    pub kinds: Vec<String>,
    pub names: FrozenStrings,
}

impl NewContent {
    /// Lays out an index that is built from scratch.
    fn into_sections(self) -> Result<(Header, Sections)> {
        let Self {
            mut header,
            paths,
            order,
            records,
            kinds,
            names,
        } = self;
        let mut sorted_kinds = kinds.clone();
        sorted_kinds.sort_unstable();
        let kind_numbers = kinds
            .iter()
            .map(|kind| sorted_kinds.partition_point(|other| other < kind) as u8)
            .collect::<Vec<_>>();
        let usage = Usage::collect(&order.blobs, &records, &kind_numbers, names.limit())?;
        let tags = Tags::new(Vec::new(), &usage.tags)?;

        let sorted = SortedNames::new(&names, |name| usage.is_scope(name));
        (header.names, header.sorted_names) = (sorted.len(), sorted.len());
        header.scope_names = sorted.first;
        let name_chunks = sorted.chunks(NAMES_PER_CHUNK, |names| {
            Chunk::new(StringChunk::encode(names.into_iter()))
        })?;
        let name_numbers = sorted.positions();
        // The next step needs the memory.
        drop(sorted);
        drop(names);

        let ranges = order.ranges(0..order.blobs.len());
        let (symbols, lines) = ranges
            .par_iter()
            .map(|range| {
                encode_blobs(
                    order.blobs[range.clone()].iter().map(|blob| {
                        let mut record = Record::from_bytes(records.get(*blob))?;
                        renumber(&mut record, &name_numbers, &kind_numbers);
                        Ok(record)
                    }),
                    &tags,
                )
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        header.kinds = sorted_kinds;
        header.tags = tags.list;
        header.first_blobs = ranges.iter().map(|range| range.start as u32).collect();
        let sections = [
            name_chunks,
            paths,
            vec![Chunk::new(order.references)?],
            symbols,
            lines,
            vec![Chunk::new(order.stamps)?],
        ];
        Ok((header, sections))
    }
}

/// Replaces the builder's numbers by those of the index.
pub(super) fn renumber(record: &mut Record, names: &[u32], kinds: &[u8]) {
    for id in &mut record.ids {
        *id = names[*id as usize];
    }
    for tag in &mut record.tags {
        tag.kind = kinds[usize::from(tag.kind)];
    }
}

pub(super) fn encode_paths(files: &[FileEntry<'_>]) -> Result<Chunk> {
    Chunk::new(StringChunk::encode(
        files.iter().map(|file| file.path.as_bytes()),
    ))
}

/// Sorts by absolute path, component by component. Search breaks ties in this order.
fn sort_files(files: &mut [FileEntry<'_>], repositories: &[StoredRepository]) {
    let mut ranked = (0..repositories.len()).collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        compare_paths(&repositories[*left].root, &repositories[*right].root)
    });
    // Files of nested repositories interleave with those of the outer one.
    let nested = ranked.windows(2).any(|pair| {
        let [outer, inner] = [pair[0], pair[1]].map(|index| Path::new(&repositories[index].root));
        inner.starts_with(outer)
    });
    let mut rank = vec![0; repositories.len()];
    for (position, repository) in ranked.iter().enumerate() {
        rank[*repository] = position;
    }
    files.par_sort_unstable_by(|left, right| {
        let (a, b) = (left.repository as usize, right.repository as usize);
        if a == b {
            compare_paths(left.path, right.path)
        } else if nested {
            compare_files(
                (&repositories[a].root, left.path),
                (&repositories[b].root, right.path),
            )
        } else {
            rank[a].cmp(&rank[b])
        }
    });
}

/// Order of files given by repository root and path.
pub(super) fn compare_files(left: (&str, &str), right: (&str, &str)) -> std::cmp::Ordering {
    if left.0 == right.0 {
        return compare_paths(left.1, right.1);
    }
    let bytes = |(root, path): (&str, &str)| {
        // The root of a file system ends in a separator already.
        let root = root.strip_suffix('/').unwrap_or(root).to_owned();
        root + "/" + path
    };
    compare_paths(&bytes(left), &bytes(right)).then_with(|| compare_paths(left.0, right.0))
}

/// Same order as comparing the paths component by component, without splitting them: the separator
/// sorts before every other character.
fn compare_paths(left: &str, right: &str) -> std::cmp::Ordering {
    let rank = |byte: u8| {
        if byte == b'/' || byte == std::path::MAIN_SEPARATOR as u8 {
            0
        } else {
            byte
        }
    };
    left.bytes().map(rank).cmp(right.bytes().map(rank))
}

/// Blobs in the order files first use them, so that searching reads both front to back.
pub(super) struct BlobOrder {
    pub blobs: Vec<u32>,
    pub heads: Vec<BlobHead>,
    /// The `Blobs` section: for every file 0 and the head of the next blob, or how many blobs to go
    /// back.
    pub references: Vec<u8>,
    /// The `Stamps` section.
    pub stamps: Vec<u8>,
    symbols: u64,
}

impl BlobOrder {
    fn new(
        files: &[FileEntry<'_>],
        head: impl Fn(u32) -> std::result::Result<BlobHead, CorruptIndex>,
    ) -> Result<Self> {
        let mut order = Self {
            blobs: Vec::new(),
            heads: Vec::new(),
            references: Vec::with_capacity(files.len() * 2),
            stamps: Vec::with_capacity(files.len() * 9),
            symbols: 0,
        };
        let limit = files.iter().map(|file| file.blob() as usize + 1).max();
        // Position by blob number, and the stamp of the first file with that blob.
        let mut positions = vec![NONE; limit.unwrap_or_default()];
        let mut first_stamps = Vec::new();
        order.stamps.resize(files.len(), 0);
        for (index, file) in files.iter().enumerate() {
            let (blob, stamp) = (file.blob(), file.stamp());
            let next = order.blobs.len();
            let position = positions[blob as usize];
            let is_same = if position == NONE {
                let head = head(blob)?;
                positions[blob as usize] = next as u32;
                first_stamps.push(stamp);
                order.blobs.push(blob);
                order.heads.push(head);
                order.references.push(0);
                put_varint(&mut order.references, head.0.into());
                order.symbols += head.symbols() as u64;
                false
            } else {
                let position = position as usize;
                put_varint(&mut order.references, (next - position) as u64);
                order.symbols += order.heads[position].symbols() as u64;
                first_stamps[position] == stamp
            };
            // Identical files usually have identical stamps, too.
            if is_same {
                order.stamps[index] = 1;
            } else {
                order.stamps.extend(stamp.to_le_bytes());
            }
        }
        ensure!(order.symbols < 1 << 60, "too many symbols");
        Ok(order)
    }

    /// Splits some of the blobs into chunks.
    pub(super) fn ranges(&self, blobs: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
        let mut ranges = Vec::new();
        let (mut first, mut symbols) = (blobs.start, 0);
        for blob in blobs.clone() {
            if symbols >= SYMBOLS_PER_CHUNK {
                ranges.push(first..blob);
                (first, symbols) = (blob, 0);
            }
            // Counting the blob itself keeps chunks small even without symbols.
            symbols += self.heads[blob].symbols() + 1;
        }
        match ranges.last_mut() {
            // Updates would leave ever more small chunks behind.
            Some(last) if symbols < SYMBOLS_PER_CHUNK / 4 => last.end = blobs.end,
            _ if first < blobs.end => ranges.push(first..blobs.end),
            _ => {}
        }
        ranges
    }
}

/// The tags of an index by number, and the numbers by slot.
pub(super) struct Tags {
    pub list: Vec<(Tag, u64)>,
    numbers: Vec<u32>,
}

impl Tags {
    /// Adds tags to the list, most frequent first, so that nearly all numbers fit one byte.
    pub(super) fn new(list: Vec<(Tag, u64)>, added: &[u64]) -> Result<Self> {
        let limit = list
            .iter()
            .map(|(tag, _)| tag.slot() + 1)
            .max()
            .unwrap_or_default()
            .max(added.len());
        let mut tags = Self {
            list,
            numbers: vec![NONE; limit],
        };
        for (number, (tag, _)) in tags.list.iter().enumerate() {
            tags.numbers[tag.slot()] = number as u32;
        }
        let mut slots = (0..added.len())
            .filter(|slot| added[*slot] > 0)
            .collect::<Vec<_>>();
        slots.sort_by_key(|slot| (std::cmp::Reverse(added[*slot]), *slot));
        for slot in slots {
            match tags.numbers[slot] {
                NONE => {
                    tags.numbers[slot] = tags.list.len() as u32;
                    tags.list.push((Tag::from_slot(slot)?, added[slot]));
                }
                number => tags.list[number as usize].1 += added[slot],
            }
        }
        Ok(tags)
    }
}

/// What a pass over records finds out before they can be written.
pub(super) struct Usage {
    /// Symbols by tag slot, with the kinds of the index.
    pub tags: Vec<u64>,
    /// By builder name number: whether the name encloses other symbols.
    scope_names: Vec<AtomicBool>,
}

impl Usage {
    pub(super) fn collect(
        blobs: &[u32],
        records: &NewRecords,
        kinds: &[u8],
        names: usize,
    ) -> Result<Self> {
        let scope_names = (0..names)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>();
        let slots = 256 * Tag::SHAPES;
        let tags = blobs
            .par_chunks(4096)
            .map(|blobs| {
                let mut counts = vec![0_u64; slots];
                for blob in blobs {
                    let record = Record::from_bytes(records.get(*blob))?;
                    record.for_each_scope_name(|name| {
                        scope_names[name as usize].store(true, Ordering::Relaxed);
                    })?;
                    for tag in record.tags {
                        let kind = kinds[usize::from(tag.kind)];
                        counts[Tag { kind, ..tag }.slot()] += 1;
                    }
                }
                Ok(counts)
            })
            .try_reduce(
                || vec![0; slots],
                |mut left, right| {
                    for (left, right) in left.iter_mut().zip(right) {
                        *left += right;
                    }
                    Ok::<_, CorruptIndex>(left)
                },
            )?;
        Ok(Self { tags, scope_names })
    }

    pub(super) fn is_scope(&self, name: u32) -> bool {
        self.scope_names[name as usize].load(Ordering::Relaxed)
    }
}

/// One chunk each for the `Symbols` and `Lines` sections. The records have the numbers of the
/// index already.
pub(super) fn encode_blobs(
    records: impl Iterator<Item = std::result::Result<Record, CorruptIndex>>,
    tags: &Tags,
) -> Result<(Chunk, Chunk)> {
    let (mut tag_column, mut extras, mut ids) = (vec![], vec![], vec![]);
    let (mut gaps, mut lengths, mut closes) = (vec![], vec![], vec![]);
    for record in records {
        let record = record?;
        for tag in &record.tags {
            put_varint(&mut tag_column, tags.numbers[tag.slot()].into());
        }
        ids.extend(record.ids);
        extras.extend(record.extras);
        gaps.extend(record.gaps);
        lengths.extend(record.lengths);
        closes.extend(record.closes);
    }
    let mut symbols = Vec::with_capacity(tag_column.len() + extras.len() + 4 * ids.len() + 16);
    for column in [&tag_column, &extras] {
        put_block(&mut symbols, column);
    }
    for shift in [0, 8, 16, 24] {
        symbols.extend(ids.iter().map(|id| (id >> shift) as u8));
    }
    let mut lines = Vec::with_capacity(gaps.len() + lengths.len() + closes.len() + 16);
    put_block(&mut lines, &gaps);
    put_block(&mut lines, &lengths);
    lines.extend(closes);
    Ok((Chunk::new(symbols)?, Chunk::new(lines)?))
}
