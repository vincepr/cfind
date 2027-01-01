//! Turns an index into that of a changed set of files. Chunks that stay the same are copied as they
//! are, so an update costs little more than what changed.

use std::{
    cmp::Ordering,
    collections::HashMap,
    ops::Range,
    sync::{OnceLock, atomic},
};

use anyhow::{Context, Result};
use rayon::prelude::*;

use super::{
    arena::Arena,
    builder::{
        ContentStamp, FileEntry, NONE, NewContent, TOO_MANY_KINDS, Tags, Usage, compare_files,
        encode_blobs, encode_paths, renumber,
    },
    format::{
        BlobHead, BlobVisitor, CorruptIndex, Cursor, Decoded, FILES_PER_CHUNK, Header, LineReader,
        LineTracker, NAMES_PER_CHUNK, Section, StoredRepository, StringChunk, SymbolColumns,
    },
    interner::FrozenStrings,
    output::{Chunk, Sections},
    reader::{FileBlobs, Index},
    record::Record,
};

/// The index being replaced.
pub(super) struct Previous {
    pub index: Index,
    blobs: FileBlobs,
    stamps: Vec<ContentStamp>,
    /// Records by symbol chunk, split up on first use. `None` if the chunk is damaged.
    records: Vec<OnceLock<Option<Arena>>>,
}

/// A symbol chunk of the new index.
enum Piece {
    Kept(usize),
    /// Positions in the new order of blobs.
    Encoded(Range<usize>),
}

impl Previous {
    /// Also notes for every file which one it is in the index.
    pub(super) fn load(
        index: Index,
        repositories: &[StoredRepository],
        files: &[FileEntry<'_>],
    ) -> Decoded<Self> {
        let (matched, blobs) = rayon::join(
            || match_files(&index, repositories, files),
            || {
                let blobs = index.file_blobs()?;
                let stamps = decode_stamps(&index.read_chunk(Section::Stamps, 0)?, &blobs)?;
                Ok((blobs, stamps))
            },
        );
        matched?;
        let (blobs, stamps) = blobs?;
        Ok(Self {
            records: (0..index.header.first_blobs.len())
                .map(|_| OnceLock::new())
                .collect(),
            blobs,
            stamps,
            index,
        })
    }

    pub(super) fn blob_count(&self) -> u32 {
        self.index.header.blobs as u32
    }

    pub(super) fn head(&self, blob: u32) -> Decoded<BlobHead> {
        self.blobs.head(blob as usize)
    }

    /// The symbols of a file if it still has this stamp.
    pub(super) fn blob(&self, file: u32, stamp: ContentStamp) -> Option<u32> {
        let file = file as usize;
        (*self.stamps.get(file)? == stamp).then(|| self.blobs.blob_of_file[file])
    }

    /// Lays out the new index.
    pub(super) fn update(&self, new: NewContent) -> Result<(Header, Sections)> {
        let old = &self.index.header;
        let NewContent {
            mut header,
            paths,
            order,
            records,
            kinds,
            names,
        } = new;
        let new_blobs = order
            .blobs
            .iter()
            .copied()
            .filter(|blob| *blob >= self.blob_count())
            .collect::<Vec<_>>();
        let dropped = self.dropped(&order.blobs);

        header.kinds = old.kinds.clone();
        let mut kind_numbers = Vec::new();
        for kind in kinds {
            let known = header.kinds.iter().position(|other| *other == kind);
            let number = known.unwrap_or(header.kinds.len());
            if known.is_none() {
                header.kinds.push(kind);
            }
            kind_numbers.push(u8::try_from(number).context(TOO_MANY_KINDS)?);
        }

        let usage = Usage::collect(&new_blobs, &records, &kind_numbers, names.limit())?;
        let mut tags = old.tags.clone();
        for &blob in &dropped {
            for tag in self.record(blob)?.tags {
                if let Some((_, count)) = tags.iter_mut().find(|(other, _)| *other == tag) {
                    *count = count.saturating_sub(1);
                }
            }
        }
        let tags = Tags::new(tags, &usage.tags)?;

        let (name_numbers, name_chunks, name_count) = self.add_names(&names, &usage)?;
        header.names = name_count;
        (header.scope_names, header.sorted_names) = (old.scope_names, old.sorted_names);
        header.drift = old.drift + (new_blobs.len() + dropped.len()) as u64;

        let pieces = self.pieces(&order.blobs, |blobs| order.ranges(blobs));
        let chunks = pieces
            .par_iter()
            .map(|piece| match piece {
                Piece::Kept(chunk) => Ok((
                    Chunk::Kept(self.index.chunks(Section::Symbols)[*chunk]),
                    Chunk::Kept(self.index.chunks(Section::Lines)[*chunk]),
                )),
                Piece::Encoded(blobs) => {
                    let records = order.blobs[blobs.clone()].iter().map(|&blob| {
                        if blob < self.blob_count() {
                            return self.record(blob);
                        }
                        let mut record = Record::from_bytes(records.get(blob))?;
                        renumber(&mut record, &name_numbers, &kind_numbers);
                        Ok(record)
                    });
                    encode_blobs(records, &tags)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        header.tags = tags.list;
        let mut next = 0;
        for piece in &pieces {
            header.first_blobs.push(next as u32);
            next += match piece {
                Piece::Kept(chunk) => self.index.blobs_in_chunk(*chunk).len(),
                Piece::Encoded(blobs) => blobs.len(),
            };
        }
        let (symbols, lines) = chunks.into_iter().unzip();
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

    /// Blobs of the old index that no file uses any more.
    fn dropped(&self, blobs: &[u32]) -> Vec<u32> {
        let mut used = vec![false; self.index.header.blobs];
        for &blob in blobs {
            if let Some(used) = used.get_mut(blob as usize) {
                *used = true;
            }
        }
        (0..self.blob_count())
            .filter(|blob| !used[*blob as usize])
            .collect()
    }

    /// Keeps every old chunk whose blobs still follow each other.
    fn pieces(
        &self,
        blobs: &[u32],
        split: impl Fn(Range<usize>) -> Vec<Range<usize>>,
    ) -> Vec<Piece> {
        let mut pieces = Vec::new();
        let (mut loose, mut position) = (0, 0);
        while position < blobs.len() {
            let blob = blobs[position];
            if blob < self.blob_count() {
                let chunk = self.index.chunk_of_blob(blob);
                let old = self.index.blobs_in_chunk(chunk);
                let same = blob as usize == old.start
                    && blobs[position..]
                        .get(..old.len())
                        .is_some_and(|new| new.iter().map(|blob| *blob as usize).eq(old.clone()));
                if same {
                    pieces.extend(split(loose..position).into_iter().map(Piece::Encoded));
                    pieces.push(Piece::Kept(chunk));
                    position += old.len();
                    loose = position;
                    continue;
                }
            }
            position += 1;
        }
        pieces.extend(split(loose..position).into_iter().map(Piece::Encoded));
        pieces
    }

    /// The `Paths` section for these files.
    pub(super) fn path_chunks(&self, files: &[FileEntry<'_>]) -> Result<Vec<Chunk>> {
        let old = self.index.chunks(Section::Paths);
        files
            .par_chunks(FILES_PER_CHUNK)
            .enumerate()
            .map(|(number, files)| {
                let first = number * FILES_PER_CHUNK;
                let same = self.index.files_in_chunk(number) == files.len()
                    && files.iter().enumerate().all(|(position, file)| {
                        file.previous.load(atomic::Ordering::Relaxed) as usize == first + position
                    });
                match old.get(number) {
                    Some(info) if same => Ok(Chunk::Kept(*info)),
                    _ => encode_paths(files),
                }
            })
            .collect()
    }

    /// Finds the builder's names in the index and appends those that are not there. Returns their
    /// numbers, the `Names` section, and how many names it holds.
    fn add_names(
        &self,
        names: &FrozenStrings,
        usage: &Usage,
    ) -> Result<(Vec<u32>, Vec<Chunk>, usize)> {
        let old = &self.index.header;
        let finder = NameFinder::new(&self.index)?;
        let wanted = names.iter().collect::<Vec<_>>();
        let found = wanted
            .par_iter()
            .map(|(name, number)| {
                let found = finder.find(name, usage.is_scope(*number))?;
                Ok((*name, *number, found))
            })
            .collect::<Decoded<Vec<_>>>()?;
        let mut numbers = vec![NONE; names.limit()];
        let mut added = Vec::new();
        for (name, number, found) in found {
            match found {
                Some(known) => numbers[number as usize] = known,
                None => added.push((name, number)),
            }
        }
        added.par_sort_unstable();
        for (position, (_, number)) in added.iter().enumerate() {
            numbers[*number as usize] = (old.names + position) as u32;
        }
        let mut chunks = self
            .index
            .chunks(Section::Names)
            .iter()
            .copied()
            .map(Chunk::Kept)
            .collect::<Vec<_>>();
        if !added.is_empty() {
            // Only the last chunk can have room.
            let mut last = Vec::new();
            let partial = old.names % NAMES_PER_CHUNK;
            if partial > 0 {
                chunks.pop();
                let chunk = self.index.name_chunk(old.names / NAMES_PER_CHUNK)?;
                chunk.for_each(|_, _, name| {
                    last.push(name.to_vec());
                    Ok(())
                })?;
            }
            let mut all = last.iter().map(Vec::as_slice).collect::<Vec<_>>();
            all.extend(added.iter().map(|(name, _)| *name));
            chunks.extend(
                all.par_chunks(NAMES_PER_CHUNK)
                    .map(|names| Chunk::new(StringChunk::encode(names.iter().copied())))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
        Ok((numbers, chunks, old.names + added.len()))
    }

    /// A blob's record with the numbers of the index.
    fn record(&self, blob: u32) -> Decoded<Record> {
        let chunk = self.index.chunk_of_blob(blob);
        let records = self.records[chunk]
            .get_or_init(|| self.split_chunk(chunk).ok())
            .as_ref()
            .ok_or(CorruptIndex("symbols cannot be carried over"))?;
        Record::from_bytes(records.get(blob as usize - self.index.blobs_in_chunk(chunk).start))
    }

    fn split_chunk(&self, chunk: usize) -> Decoded<Arena> {
        let symbols = self.index.read_chunk(Section::Symbols, chunk)?;
        let lines = self.index.read_chunk(Section::Lines, chunk)?;
        let mut columns = SymbolColumns::new(&symbols, &self.index.header)?;
        let mut line_columns = LineReader::new(&lines)?;
        let mut records = Arena::default();
        for blob in self.index.blobs_in_chunk(chunk) {
            let head = self.blobs.head(blob)?;
            let (start, line_start) = (columns.positions(), line_columns.positions());
            line_columns.lines.clear();
            let mut walker = LineWalker {
                tracker: LineTracker::default(),
                symbols: 0,
                columns: &mut line_columns,
            };
            columns.walk(head.symbols(), &mut walker)?;
            walker.tracker.finish(walker.columns)?;
            let (tags, extras, ids) = columns.since(start);
            let mut tags = Cursor::new(tags);
            let [gaps, lengths, closes] = line_columns.since(line_start);
            let record = Record {
                rust_separator: head.rust_separator(),
                // The walk above already looked every tag up.
                tags: (0..head.symbols())
                    .map(|_| Ok(self.index.header.tags[tags.index()?].0))
                    .collect::<Decoded<_>>()?,
                ids: ids.collect(),
                extras: extras.to_vec(),
                gaps: gaps.to_vec(),
                lengths: lengths.to_vec(),
                closes: closes.to_vec(),
            };
            record
                .to_bytes()
                .and_then(|bytes| records.push(&bytes))
                .map_err(|_| CorruptIndex("too many symbols"))?;
        }
        Ok(records)
    }
}

/// Walks both sorted lists side by side.
fn match_files(
    index: &Index,
    repositories: &[StoredRepository],
    files: &[FileEntry<'_>],
) -> Decoded<()> {
    let location = |file: &FileEntry<'_>, other: (&str, &str)| {
        let root = &repositories[file.repository as usize].root;
        compare_files((root, file.path), other)
    };
    (0..index.chunks(Section::Paths).len())
        .into_par_iter()
        .try_for_each(|chunk| {
            let mut next = None;
            index.path_chunk(chunk)?.for_each(|position, _, path| {
                let file = (chunk * FILES_PER_CHUNK + position) as u32;
                let root = &index.header.repositories[index.repository_of(file) as usize].root;
                let Ok(path) = std::str::from_utf8(path) else {
                    return Err(CorruptIndex("text is not UTF-8"));
                };
                let old = (root.as_str(), path);
                let next = next.get_or_insert_with(|| {
                    files.partition_point(|file| location(file, old) == Ordering::Less)
                });
                while let Some(candidate) = files.get(*next) {
                    match location(candidate, old) {
                        Ordering::Less => *next += 1,
                        Ordering::Equal => {
                            candidate.previous.store(file, atomic::Ordering::Relaxed);
                            *next += 1;
                            break;
                        }
                        Ordering::Greater => break,
                    }
                }
                Ok(())
            })
        })
}

/// Looks names up in an index, reading only the chunks it has to.
struct NameFinder<'i> {
    index: &'i Index,
    chunks: Vec<OnceLock<Option<StringChunk>>>,
    appended: HashMap<Vec<u8>, u32>,
}

impl<'i> NameFinder<'i> {
    fn new(index: &'i Index) -> Decoded<Self> {
        let header = &index.header;
        let mut finder = Self {
            index,
            chunks: (0..index.chunks(Section::Names).len())
                .map(|_| OnceLock::new())
                .collect(),
            appended: HashMap::new(),
        };
        if header.sorted_names < header.names {
            for chunk in header.sorted_names / NAMES_PER_CHUNK..finder.chunks.len() {
                let mut appended = Vec::new();
                finder.chunk(chunk)?.for_each(|position, _, name| {
                    let number = chunk * NAMES_PER_CHUNK + position;
                    if number >= header.sorted_names {
                        appended.push((name.to_vec(), number as u32));
                    }
                    Ok(())
                })?;
                finder.appended.extend(appended);
            }
        }
        Ok(finder)
    }

    fn chunk(&self, chunk: usize) -> Decoded<&StringChunk> {
        self.chunks[chunk]
            .get_or_init(|| self.index.name_chunk(chunk).ok())
            .as_ref()
            .ok_or(CorruptIndex("unreadable names"))
    }

    /// Number of the name. Only some can enclose symbols.
    fn find(&self, name: &[u8], is_scope: bool) -> Decoded<Option<u32>> {
        let header = &self.index.header;
        if let Some(number) = self.appended.get(name) {
            return Ok(Some(*number));
        }
        match self.find_sorted(name, 0..header.scope_names)? {
            None if !is_scope => self.find_sorted(name, header.scope_names..header.sorted_names),
            found => Ok(found),
        }
    }

    fn find_sorted(&self, name: &[u8], mut range: Range<usize>) -> Decoded<Option<u32>> {
        let mut other = Vec::new();
        while !range.is_empty() {
            let middle = range.start + range.len() / 2;
            self.chunk(middle / NAMES_PER_CHUNK)?
                .get(middle % NAMES_PER_CHUNK, &mut other)?;
            match other.as_slice().cmp(name) {
                Ordering::Less => range.start = middle + 1,
                Ordering::Greater => range.end = middle,
                Ordering::Equal => return Ok(Some(middle as u32)),
            }
        }
        Ok(None)
    }
}

/// Finds where each blob's line columns end.
struct LineWalker<'a, 'l> {
    tracker: LineTracker,
    symbols: usize,
    columns: &'a mut LineReader<'l>,
}

impl BlobVisitor for LineWalker<'_, '_> {
    fn enter(&mut self, _: u32, _: bool, explicit: bool) -> Decoded<()> {
        self.tracker.enter(explicit, self.columns)
    }

    fn leave(&mut self, levels: usize) -> Decoded<()> {
        self.tracker.leave(levels, self.columns)
    }

    fn symbol(&mut self, _: u8, _: u32) -> Decoded<()> {
        self.tracker.symbol(self.symbols, self.columns)?;
        self.symbols += 1;
        Ok(())
    }
}

/// Layout: one flag per file, then eight bytes for every file with flag 0. Flag 1 repeats the
/// stamp of the first file with the same symbols.
fn decode_stamps(raw: &[u8], blobs: &FileBlobs) -> Decoded<Vec<ContentStamp>> {
    let files = &blobs.blob_of_file;
    let mut input = Cursor::new(raw);
    let flags = input.take(files.len())?;
    let mut stamps = Vec::with_capacity(files.len());
    for (flag, blob) in flags.iter().zip(files) {
        let stamp = if *flag == 0 {
            let bytes = input.take(8)?.first_chunk::<8>();
            u64::from_le_bytes(*bytes.ok_or(CorruptIndex("stamps end early"))?)
        } else {
            blobs
                .first_file(*blob as usize)
                .and_then(|file| stamps.get(file as usize).copied())
                .ok_or(CorruptIndex("stamp without a predecessor"))?
        };
        stamps.push(stamp);
    }
    Ok(stamps)
}
