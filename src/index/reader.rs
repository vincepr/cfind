//! Opens an index and hands out its chunks. Opening reads only the header; chunks are read when a
//! caller needs them, from as many threads as it likes.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use super::format::{
    BlobHead, BlobVisitor, ChunkInfo, CorruptIndex, Cursor, Decoded, FILES_PER_CHUNK,
    FORMAT_VERSION, Header, LineReader, LineTracker, MAGIC, NAMES_PER_CHUNK, PREAMBLE_LENGTH,
    Section, StoredRepository, StringChunk, SymbolColumns, decompress,
};
use crate::Symbol;

/// Starts an index written by cfind 0.3 or older, which was an SQLite database.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// A header is a few hundred bytes per repository; this only bounds damaged files.
const MAX_HEADER_LENGTH: usize = 256 << 20;

pub struct Index {
    file: File,
    pub(crate) header: Header,
    /// First file of every entry in `header.runs`.
    run_starts: Vec<u32>,
}

/// Which blob every file uses, and by which files every blob is used.
pub(crate) struct FileBlobs {
    pub blob_of_file: Vec<u32>,
    heads: Vec<BlobHead>,
    first_file: Vec<u32>,
    /// (blob, file) for every file after a blob's first, sorted.
    others: Vec<(u32, u32)>,
}

impl FileBlobs {
    pub(crate) fn head(&self, blob: usize) -> Decoded<BlobHead> {
        self.heads
            .get(blob)
            .copied()
            .ok_or(CorruptIndex("unknown symbol list"))
    }

    /// The first file using `blob`.
    pub(crate) fn first_file(&self, blob: usize) -> Option<u32> {
        self.first_file.get(blob).copied()
    }

    /// The further files of all blobs from `first` on, sorted by blob.
    pub(crate) fn other_files(&self, first: usize) -> &[(u32, u32)] {
        let start = self
            .others
            .partition_point(|(blob, _)| (*blob as usize) < first);
        &self.others[start..]
    }
}

/// One symbol of a decoded blob. `scope` points into `DecodedBlob::scopes`.
pub(crate) struct DecodedSymbol {
    pub kind: u8,
    pub name: u32,
    pub scope: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DecodedScope {
    pub name: u32,
    pub namespace: bool,
    pub parent: Option<u32>,
}

/// A whole blob with its lines, for printed rows and for rebuilding.
#[derive(Default)]
pub(crate) struct DecodedBlob {
    pub symbols: Vec<DecodedSymbol>,
    pub scopes: Vec<DecodedScope>,
    pub lines: Vec<(u32, u32)>,
    pub rust_separator: bool,
}

impl DecodedBlob {
    pub(crate) fn separator(&self) -> &'static str {
        if self.rust_separator { "::" } else { "." }
    }

    fn starts_with_namespace(&self, mut scope: Option<u32>) -> bool {
        while let Some(outer) = scope.map(|scope| self.scopes[scope as usize]) {
            if outer.namespace {
                return true;
            }
            scope = outer.parent;
        }
        false
    }

    /// Names that precede a symbol's own in its qualified name, outermost first. A namespace's
    /// name contains whatever encloses it, so nothing comes before it.
    pub(crate) fn chain(&self, mut scope: Option<u32>) -> Vec<u32> {
        let mut chain = Vec::new();
        while let Some(DecodedScope {
            name,
            namespace,
            parent,
        }) = scope.map(|scope| self.scopes[scope as usize])
        {
            chain.push(name);
            scope = parent.filter(|_| !namespace);
        }
        chain.reverse();
        chain
    }
}

struct BlobDecoder<'a, 'l> {
    blob: DecodedBlob,
    scope: Option<u32>,
    lines: LineTracker,
    columns: &'a mut LineReader<'l>,
}

impl BlobVisitor for BlobDecoder<'_, '_> {
    fn enter(&mut self, name: u32, namespace: bool, explicit: bool) -> Decoded<()> {
        self.blob.scopes.push(DecodedScope {
            name,
            namespace,
            parent: self.scope,
        });
        self.scope = Some(self.blob.scopes.len() as u32 - 1);
        self.lines.enter(explicit, self.columns)
    }

    fn leave(&mut self, levels: usize) -> Decoded<()> {
        for _ in 0..levels {
            self.scope = self
                .scope
                .and_then(|scope| self.blob.scopes[scope as usize].parent);
        }
        self.lines.leave(levels, self.columns)
    }

    fn symbol(&mut self, kind: u8, name: u32) -> Decoded<()> {
        let index = self.blob.symbols.len();
        self.blob.symbols.push(DecodedSymbol {
            kind,
            name,
            scope: self.scope,
        });
        self.lines.symbol(index, self.columns)
    }
}

impl Index {
    /// Fails with `CorruptIndex` if the file is not a complete index of the current format.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .with_context(|| format!("could not open index at {}", path.display()))?;
        let length = file
            .metadata()
            .with_context(|| format!("could not inspect index at {}", path.display()))?
            .len();
        Self::read_header(file, length)
            .with_context(|| format!("could not read index at {}", path.display()))
    }

    fn read_header(file: File, length: u64) -> Decoded<Self> {
        let mut preamble = [0; PREAMBLE_LENGTH];
        read_at(&file, &mut preamble, 0).map_err(|_| UNREADABLE)?;
        if preamble[..8] != MAGIC {
            return Err(CorruptIndex("not a cfind index"));
        }
        if preamble[8..12] != FORMAT_VERSION.to_le_bytes() {
            return Err(CorruptIndex("written by another cfind version"));
        }
        let header_length =
            u32::from_le_bytes([preamble[12], preamble[13], preamble[14], preamble[15]]);
        let body = PREAMBLE_LENGTH as u64 + u64::from(header_length);
        if body > length {
            return Err(CorruptIndex("the file is truncated"));
        }
        let mut compressed = vec![0; header_length as usize];
        read_at(&file, &mut compressed, PREAMBLE_LENGTH as u64).map_err(|_| UNREADABLE)?;
        let raw_length = zstd::zstd_safe::get_frame_content_size(&compressed)
            .ok()
            .flatten()
            .and_then(|length| usize::try_from(length).ok())
            .filter(|length| *length <= MAX_HEADER_LENGTH)
            .ok_or(CorruptIndex("unreadable header"))?;
        let header = Header::decode(&decompress(&compressed, raw_length)?, body)?;
        if header.file_length(body) != length {
            return Err(CorruptIndex("the file is truncated"));
        }
        let run_starts = header
            .runs
            .iter()
            .scan(0, |next, (_, files)| {
                let start = *next;
                *next += files;
                Some(start)
            })
            .collect();
        Ok(Self {
            file,
            header,
            run_starts,
        })
    }

    pub fn repositories(&self) -> &[StoredRepository] {
        &self.header.repositories
    }

    pub fn file_count(&self) -> usize {
        self.header.files
    }

    pub fn symbol_count(&self) -> u64 {
        self.header.symbols
    }

    /// Distinct symbol kinds, sorted.
    pub fn kinds(&self) -> Vec<&str> {
        let mut used = vec![false; self.header.kinds.len()];
        for (tag, count) in &self.header.tags {
            used[usize::from(tag.kind)] |= *count > 0;
        }
        let kinds = self.header.kinds.iter().zip(used);
        let mut kinds = kinds
            .filter_map(|(kind, used)| used.then_some(kind.as_str()))
            .collect::<Vec<_>>();
        kinds.sort_unstable();
        kinds
    }

    /// Whether updates changed so much that it is time to build the index from scratch: names that
    /// are not used any more take up space, and new ones are not stored as compactly.
    pub(super) fn has_drifted(&self) -> bool {
        self.header.drift > self.header.blobs as u64 / 4 + 1024
    }

    pub(crate) fn repository_of(&self, file: u32) -> u32 {
        self.run_of(file).0
    }

    /// Repository of a file, and the first file after it that could be in another one.
    pub(crate) fn run_of(&self, file: u32) -> (u32, u32) {
        let run = self
            .run_starts
            .partition_point(|start| *start <= file)
            .saturating_sub(1);
        let (repository, files) = self.header.runs[run];
        (repository, self.run_starts[run] + files)
    }

    pub(crate) fn chunks(&self, section: Section) -> &[ChunkInfo] {
        &self.header.sections[section as usize]
    }

    /// Reads a chunk as it is in the file.
    pub(super) fn read_compressed(&self, info: ChunkInfo, buffer: &mut [u8]) -> io::Result<()> {
        read_at(&self.file, buffer, info.offset)
    }

    pub(crate) fn read_chunk(&self, section: Section, chunk: usize) -> Decoded<Vec<u8>> {
        let info = self
            .chunks(section)
            .get(chunk)
            .ok_or(CorruptIndex("chunk number out of range"))?;
        let mut compressed = vec![0; info.compressed];
        self.read_compressed(*info, &mut compressed)
            .map_err(|_| UNREADABLE)?;
        decompress(&compressed, info.raw)
    }

    pub(crate) fn name_chunk(&self, chunk: usize) -> Decoded<StringChunk> {
        let count = (self.header.names - chunk * NAMES_PER_CHUNK).min(NAMES_PER_CHUNK);
        StringChunk::decode(self.read_chunk(Section::Names, chunk)?, count)
    }

    pub(super) fn files_in_chunk(&self, chunk: usize) -> usize {
        let before = chunk * FILES_PER_CHUNK;
        self.header
            .files
            .saturating_sub(before)
            .min(FILES_PER_CHUNK)
    }

    pub(crate) fn path_chunk(&self, chunk: usize) -> Decoded<StringChunk> {
        let count = self.files_in_chunk(chunk);
        StringChunk::decode(self.read_chunk(Section::Paths, chunk)?, count)
    }

    pub(crate) fn names(&self) -> Decoded<Names> {
        (0..self.chunks(Section::Names).len())
            .into_par_iter()
            .map(|chunk| self.name_chunk(chunk))
            .collect::<Decoded<Vec<_>>>()
            .map(Names)
    }

    pub(crate) fn file_blobs(&self) -> Decoded<FileBlobs> {
        let raw = self.read_chunk(Section::Blobs, 0)?;
        let mut input = Cursor::new(&raw);
        let mut blobs = FileBlobs {
            blob_of_file: Vec::with_capacity(self.header.files),
            first_file: Vec::with_capacity(self.header.blobs),
            heads: Vec::with_capacity(self.header.blobs),
            others: Vec::new(),
        };
        for file in 0..self.header.files as u32 {
            let next = blobs.first_file.len();
            // 0 introduces the next blob and its head, anything else points back to an earlier one.
            let blob = match input.index()? {
                0 => {
                    blobs.first_file.push(file);
                    blobs.heads.push(BlobHead(input.index()? as u32));
                    next
                }
                back => {
                    let blob = next
                        .checked_sub(back)
                        .ok_or(CorruptIndex("unknown symbol list"))?;
                    blobs.others.push((blob as u32, file));
                    blob
                }
            };
            blobs.blob_of_file.push(blob as u32);
        }
        if blobs.first_file.len() != self.header.blobs || !input.is_empty() {
            return Err(CorruptIndex("wrong number of symbol lists"));
        }
        blobs.others.sort_unstable();
        Ok(blobs)
    }

    /// Blob numbers stored in a symbol or line chunk.
    pub(crate) fn blobs_in_chunk(&self, chunk: usize) -> std::ops::Range<usize> {
        let first = &self.header.first_blobs;
        let end = first
            .get(chunk + 1)
            .map_or(self.header.blobs, |next| *next as usize);
        first[chunk] as usize..end
    }

    pub(crate) fn chunk_of_blob(&self, blob: u32) -> usize {
        self.header
            .first_blobs
            .partition_point(|first| *first <= blob)
            .saturating_sub(1)
    }

    /// Calls `visit` with the blobs of one chunk that `wanted` accepts.
    pub(crate) fn decode_blobs<E: From<CorruptIndex>>(
        &self,
        blobs: &FileBlobs,
        chunk: usize,
        mut wanted: impl FnMut(usize) -> bool,
        mut visit: impl FnMut(usize, DecodedBlob) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let symbols = self.read_chunk(Section::Symbols, chunk)?;
        let lines = self.read_chunk(Section::Lines, chunk)?;
        let mut columns = SymbolColumns::new(&symbols, &self.header)?;
        let mut line_columns = LineReader::new(&lines)?;
        for blob in self.blobs_in_chunk(chunk) {
            let head = blobs.head(blob)?;
            line_columns.lines.clear();
            let mut decoder = BlobDecoder {
                blob: DecodedBlob {
                    rust_separator: head.rust_separator(),
                    ..DecodedBlob::default()
                },
                scope: None,
                lines: LineTracker::default(),
                columns: &mut line_columns,
            };
            columns.walk(head.symbols(), &mut decoder)?;
            decoder.lines.finish(decoder.columns)?;
            let mut decoded = decoder.blob;
            if wanted(blob) {
                decoded.lines = std::mem::take(&mut line_columns.lines);
                visit(blob, decoded)?;
            }
        }
        Ok(())
    }

    /// Paths of the given files, which must be sorted.
    pub(crate) fn paths(&self, files: &[u32]) -> Decoded<Vec<String>> {
        let chunks = files
            .chunk_by(|left, right| {
                *left as usize / FILES_PER_CHUNK == *right as usize / FILES_PER_CHUNK
            })
            .collect::<Vec<_>>();
        let paths = chunks
            .into_par_iter()
            .map(|files| {
                let chunk = self.path_chunk(files[0] as usize / FILES_PER_CHUNK)?;
                files
                    .iter()
                    .map(|file| {
                        let mut path = Vec::new();
                        chunk.get(*file as usize % FILES_PER_CHUNK, &mut path)?;
                        into_text(path)
                    })
                    .collect::<Decoded<Vec<_>>>()
            })
            .collect::<Decoded<Vec<_>>>()?;
        Ok(paths.into_iter().flatten().collect())
    }

    /// Every file with its symbols, in index order: for tests and tools, not for searching.
    /// Columns are not stored and come back as 0.
    pub fn for_each_file(
        &self,
        mut visit: impl FnMut(&StoredRepository, &str, &[Symbol]),
    ) -> Result<()> {
        let names = self.names()?;
        let blobs = self.file_blobs()?;
        let paths = self.paths(&(0..self.header.files as u32).collect::<Vec<_>>())?;
        // Blobs come in the order files first use them. Only those used again have to be kept.
        let mut shared = HashMap::new();
        for (blob, _) in &blobs.others {
            shared.insert(*blob, Vec::new());
        }
        let mut next_file = 0;
        let mut emit = |blob: Option<(u32, Vec<Symbol>)>,
                        shared: &mut HashMap<u32, Vec<Symbol>>| {
            while let Some(&wanted) = blobs.blob_of_file.get(next_file) {
                let current = blob.as_ref().filter(|(blob, _)| *blob == wanted);
                let Some(symbols) = current
                    .map(|(_, symbols)| symbols)
                    .or_else(|| shared.get(&wanted))
                else {
                    break;
                };
                let repository = self.repository_of(next_file as u32) as usize;
                let repository = &self.header.repositories[repository];
                visit(repository, &paths[next_file], symbols);
                next_file += 1;
                if current.is_some() {
                    break;
                }
            }
            if let Some((blob, symbols)) = blob
                && let Some(kept) = shared.get_mut(&blob)
            {
                *kept = symbols;
            }
        };
        for chunk in 0..self.header.first_blobs.len() {
            self.decode_blobs(
                &blobs,
                chunk,
                |_| true,
                |blob, decoded| {
                    let symbols = self.materialize(&names, &decoded)?;
                    emit(Some((blob as u32, symbols)), &mut shared);
                    Ok::<_, CorruptIndex>(())
                },
            )?;
        }
        emit(None, &mut shared);
        Ok(())
    }

    fn materialize(&self, names: &Names, blob: &DecodedBlob) -> Decoded<Vec<Symbol>> {
        (0..blob.symbols.len())
            .map(|index| self.symbol(names, blob, index))
            .collect()
    }

    pub(crate) fn symbol(
        &self,
        names: &Names,
        blob: &DecodedBlob,
        index: usize,
    ) -> Decoded<Symbol> {
        let symbol = blob
            .symbols
            .get(index)
            .ok_or(CorruptIndex("symbol number out of range"))?;
        let name = names.text(symbol.name)?;
        let (start_line, end_line) = blob.lines[index];
        let is_namespace = Some(symbol.kind) == self.header.namespace_kind();
        // A namespace's name is already complete, whatever encloses it.
        let scope = symbol.scope.filter(|_| !is_namespace);
        let chain = blob.chain(scope);
        let mut components = chain
            .iter()
            .map(|name| names.text(*name))
            .collect::<Decoded<Vec<_>>>()?;
        let in_type = scope.is_some_and(|scope| !blob.scopes[scope as usize].namespace);
        let parent = components.last().filter(|_| in_type).cloned();
        let in_namespace = blob.starts_with_namespace(scope);
        let namespace = components.first().filter(|_| in_namespace).cloned();
        components.push(name.clone());
        Ok(Symbol {
            qualified_name: components.join(blob.separator()),
            name,
            kind: self.header.kinds[usize::from(symbol.kind)].clone(),
            namespace,
            start_line: start_line as usize,
            end_line: end_line as usize,
            parent,
        })
    }
}

/// All distinct names, front-coded in memory.
pub(crate) struct Names(pub Vec<StringChunk>);

impl Names {
    /// Replaces `out` with the name.
    pub(crate) fn get(&self, id: u32, out: &mut Vec<u8>) -> Decoded<()> {
        self.0
            .get(id as usize / NAMES_PER_CHUNK)
            .ok_or(CorruptIndex("name number out of range"))?
            .get(id as usize % NAMES_PER_CHUNK, out)
    }

    pub(crate) fn text(&self, id: u32) -> Decoded<String> {
        let mut name = Vec::new();
        self.get(id, &mut name)?;
        into_text(name)
    }
}

fn into_text(bytes: Vec<u8>) -> Decoded<String> {
    String::from_utf8(bytes).map_err(|_| CorruptIndex("text is not UTF-8"))
}

/// Fails for anything that an index must not replace: what is neither an index, nor the database of
/// an older version, nor what is left of one after a crash.
pub(super) fn ensure_replaceable(path: &Path) -> Result<()> {
    let start = || -> io::Result<Option<Vec<u8>>> {
        if !fs::metadata(path)?.is_file() {
            return Ok(None);
        }
        let mut start = Vec::new();
        let file = File::open(path)?;
        file.take(SQLITE_MAGIC.len() as u64)
            .read_to_end(&mut start)?;
        Ok(Some(start))
    };
    let is_replaceable = match start() {
        Ok(Some(start)) => {
            let begins_with = |magic: &[u8]| start.iter().zip(magic).all(|(a, b)| a == b);
            begins_with(&MAGIC) || begins_with(SQLITE_MAGIC) || start.iter().all(|byte| *byte == 0)
        }
        Ok(None) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not read index at {}", path.display()));
        }
    };
    ensure!(
        is_replaceable,
        "{} is not a cfind index and will not be replaced; remove it or set CFIND_INDEX to another path",
        path.display()
    );
    Ok(())
}

const UNREADABLE: CorruptIndex = CorruptIndex("the file cannot be read");

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buffer, offset)
}

#[cfg(windows)]
fn read_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buffer.is_empty() {
        let read = match file.seek_read(buffer, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        buffer = &mut buffer[read..];
        offset += read as u64;
    }
    Ok(())
}
